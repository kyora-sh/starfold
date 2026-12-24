//! X11 screen capture: MIT-SHM GetImage into a persistent BGRX frame, driven by XDamage.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::ReplyError;
use x11rb::protocol::damage::{self, ConnectionExt as _};
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConnectionExt as _, EventMask, ImageFormat,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

pub static DAMAGE_EVENTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub struct ShmBuf {
    pub ptr: *mut u8,
    pub len: usize,
    shmid: i32,
    /// Attached to someone else's segment (never removed by us).
    foreign: bool,
}

unsafe impl Send for ShmBuf {}

impl ShmBuf {
    fn new(len: usize) -> Result<Self, String> {
        unsafe {
            let shmid = libc::shmget(libc::IPC_PRIVATE, len, libc::IPC_CREAT | 0o600);
            if shmid < 0 {
                return Err("shmget failed".into());
            }
            let ptr = libc::shmat(shmid, std::ptr::null(), 0);
            if ptr as isize == -1 {
                return Err("shmat failed".into());
            }
            Ok(ShmBuf {
                ptr: ptr as *mut u8,
                len,
                shmid,
                foreign: false,
            })
        }
    }

    fn attach_readonly(shmid: i32, len: usize) -> Option<Self> {
        unsafe {
            let ptr = libc::shmat(shmid, std::ptr::null(), libc::SHM_RDONLY);
            if ptr as isize == -1 {
                return None;
            }
            Some(ShmBuf {
                ptr: ptr as *mut u8,
                len,
                shmid,
                foreign: true,
            })
        }
    }
    pub fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for ShmBuf {
    fn drop(&mut self) {
        unsafe {
            libc::shmdt(self.ptr as *const _);
            if !self.foreign {
                libc::shmctl(self.shmid, libc::IPC_RMID, std::ptr::null_mut());
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Band {
    pub y0: u32,
    pub y1: u32,
}

pub struct Capturer {
    pub conn: RustConnection,
    root: u32,
    pub width: u32,
    pub height: u32,
    resize_pending: bool,
    pub stride: usize,
    seg: u32,
    buf: ShmBuf,
    /// Byte offset of pixel data inside `buf` (non-zero for an Xvfb XWD framebuffer).
    offset: usize,
    /// Reading Xvfb's framebuffer in place: no GetImage needed.
    pub direct: bool,
    /// Kept for the connection's lifetime; raw-rectangle events need no further requests.
    _damage: u32,
    /// The X server reports what changes.
    reports: bool,
    pub damaged: bool,
    /// When the first damage since the last take arrived.
    pub damaged_at: Option<std::time::Instant>,
    /// Rows touched since the last take (raw damage rectangles, no server round trip).
    acc: Option<(u32, u32)>,
    /// Macroblocks (16x16) touched since the last take, row-major.
    mb_dirty: Vec<u8>,
    pub mb_cols: usize,
    /// Areas (x0, y0, x1, y1) changed since the video thread last took them, for `/wait`.
    pub changes: Vec<(u32, u32, u32, u32)>,
}

impl Capturer {
    pub fn new(display: Option<&str>) -> Result<Self, String> {
        let (conn, screen_num) =
            crate::x11::connect(display).map_err(|e| format!("X connect: {e}"))?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        // Subscribe before querying geometry so a resize during initialization is not lost.
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
        )
        .map_err(|e| e.to_string())?
        .check()
        .map_err(|e| e.to_string())?;
        let geometry = conn
            .get_geometry(root)
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        let width = u32::from(geometry.width);
        let height = u32::from(geometry.height);
        if screen.root_depth != 24 && screen.root_depth != 32 {
            return Err(format!("unsupported root depth {}", screen.root_depth));
        }
        conn.extension_information(shm::X11_EXTENSION_NAME)
            .map_err(|e| e.to_string())?
            .ok_or("no MIT-SHM")?;
        conn.shm_query_version()
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        conn.damage_query_version(1, 1)
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        conn.xfixes_query_version(5, 0)
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        let mut stride = width as usize * 4;
        let seg = conn.generate_id().map_err(|e| e.to_string())?;
        let wanted = direct_fb_wanted(
            std::env::var("STARFOLD_DIRECT_FB").ok().as_deref(),
            crate::compat::is_set("STARFOLD_NO_DIRECT_FB"),
        );
        let found = match wanted {
            Ok(()) => find_xvfb_framebuffer(&conn, root, screen_num, width, height)
                .map_err(|why| log::warn!("direct framebuffer not used: {why}; using GetImage")),
            Err(why) => {
                log::info!("{why}; using GetImage");
                Err(())
            }
        };
        let (buf, offset, direct) = match found {
            Ok((buf, offset, fb_stride)) => {
                log::info!(
                    "capturing directly from the Xvfb framebuffer (shmid {})",
                    buf.shmid
                );
                stride = fb_stride;
                (buf, offset, true)
            }
            Err(()) => {
                let buf = ShmBuf::new(stride * height as usize)?;
                conn.shm_attach(seg, buf.shmid as u32, false)
                    .map_err(|e| e.to_string())?
                    .check()
                    .map_err(|e| {
                        format!("the X server refused MIT-SHM Attach ({e}). {SHM_CAUSES}")
                    })?;
                // Mark for removal now; it stays alive while attached.
                unsafe { libc::shmctl(buf.shmid, libc::IPC_RMID, std::ptr::null_mut()) };
                check_server_writes(&conn, root, seg, &buf, width)?;
                log::info!("capturing via MIT-SHM GetImage");
                (buf, 0, false)
            }
        };
        let damage = conn.generate_id().map_err(|e| e.to_string())?;
        let reports = watch_damage(&conn, damage, root)?;
        Ok(Capturer {
            conn,
            root,
            width,
            height,
            resize_pending: false,
            stride,
            seg,
            buf,
            offset,
            direct,
            _damage: damage,
            reports,
            damaged: true,
            damaged_at: None,
            acc: None,
            mb_dirty: vec![0; (width as usize).div_ceil(16) * (height as usize).div_ceil(16)],
            mb_cols: (width as usize).div_ceil(16),
            changes: Vec::new(),
        })
    }

    /// Whether every change to a screenshot's pixels shows up in `changes`. Not when the
    /// framebuffer is read in place: Xvfb draws a cursor nobody hides into it without damage.
    /// GetImage leaves that cursor out.
    pub fn tracks_changes(&self) -> bool {
        self.reports && !self.direct
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.conn.stream().as_fd()
    }

    /// Drain queued X events; returns true if damage was reported.
    pub fn pump(&mut self) -> Result<(), String> {
        self.pump_until(None)
    }

    /// Like `pump`, but what is still queued at `until` waits for the next one.
    fn pump_until(&mut self, until: Option<std::time::Instant>) -> Result<(), String> {
        while until.is_none_or(|t| std::time::Instant::now() < t) {
            let Some(ev) = self.conn.poll_for_event().map_err(|e| e.to_string())? else {
                break;
            };
            if let Event::ConfigureNotify(e) = &ev {
                if e.window == self.root
                    && (u32::from(e.width), u32::from(e.height)) != (self.width, self.height)
                {
                    self.resize_pending = true;
                }
            }
            if let Event::DamageNotify(e) = ev {
                DAMAGE_EVENTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if crate::compat::is_set("STARFOLD_DEBUG_DAMAGE") {
                    log::info!(
                        "dmg {:?} x{} y{} {}x{}",
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_micros()
                            % 1_000_000,
                        e.area.x,
                        e.area.y,
                        e.area.width,
                        e.area.height
                    );
                }
                let top = (e.area.y as i32).clamp(0, self.height as i32) as u32;
                let bot =
                    (e.area.y as i32 + e.area.height as i32).clamp(0, self.height as i32) as u32;
                if bot > top {
                    let left = (e.area.x as i32).clamp(0, self.width as i32) as u32;
                    let right =
                        (e.area.x as i32 + e.area.width as i32).clamp(0, self.width as i32) as u32;
                    if right <= left {
                        continue;
                    }
                    let (x0, x1) = (left as usize / 16, (right as usize).div_ceil(16));
                    for row in (top as usize / 16)..(bot as usize).div_ceil(16) {
                        self.mb_dirty[row * self.mb_cols + x0..row * self.mb_cols + x1].fill(1);
                    }
                    self.changes.push((left, top, right, bot));
                    self.acc = Some(match self.acc {
                        Some((a, b)) => (a.min(top), b.max(bot)),
                        None => (top, bot),
                    });
                    self.damaged = true;
                    self.damaged_at.get_or_insert_with(std::time::Instant::now);
                }
            }
        }
        Ok(())
    }

    /// Take accumulated damage as a row band. Raw-rectangle reporting delivers the
    /// areas in the events themselves, so this never waits on the X server.
    pub fn take_damage(&mut self) -> Result<Option<Band>, String> {
        self.damaged = false;
        self.damaged_at = None;
        let Some((y0, y1)) = self.acc.take() else {
            return Ok(None);
        };
        // Align to even rows for 4:2:0.
        Ok(Some(Band {
            y0: y0 & !1,
            y1: ((y1 + 1) & !1).min(self.height),
        }))
    }

    /// Take the dirty-macroblock map accumulated with the current damage.
    pub fn take_mb_map(&mut self) -> Vec<u8> {
        let n = self.mb_dirty.len();
        std::mem::replace(&mut self.mb_dirty, vec![0; n])
    }

    /// Grabs what was reported since the damage was last taken, as far as it is read by `until`:
    /// its rows and macroblocks. None if that is nothing, or if the screen has another size now.
    pub fn grab_late(
        &mut self,
        until: std::time::Instant,
    ) -> Result<Option<(Band, Vec<u8>)>, String> {
        self.pump_until(Some(until))?;
        if self.resize_pending || !self.damaged {
            return Ok(None);
        }
        let map = self.take_mb_map();
        let Some(band) = self.take_damage()? else {
            return Ok(None);
        };
        self.grab(band)?;
        Ok(Some((band, map)))
    }

    pub fn full(&self) -> Band {
        Band {
            y0: 0,
            y1: self.height,
        }
    }

    /// Convert rows [y0, y1) of the current frame into `dst`.
    pub fn convert(&self, dst: &mut crate::convert::I420, y0: usize, y1: usize, threads: usize) {
        crate::convert::convert_band(self.pixels(), self.stride, dst, y0, y1, threads);
    }

    /// The current frame as packed BGRX (`width * 4` bytes per row), for screenshots,
    /// with the damage for exactly these pixels taken into `changes`. Nothing draws while
    /// the server is grabbed (a few ms for the copy), so a repaint can't land in the
    /// pixels without its damage, or after them with it. With `known` (the caller has the
    /// screen up to the changes taken so far), None if nothing changed since.
    pub fn snapshot(&mut self, known: bool) -> Result<Option<Vec<u8>>, String> {
        self.conn.grab_server().map_err(|e| e.to_string())?;
        let shot = self.snapshot_grabbed(known);
        // Release the server even if the copy failed.
        self.conn.ungrab_server().map_err(|e| e.to_string())?;
        self.conn.flush().map_err(|e| e.to_string())?;
        shot
    }

    fn snapshot_grabbed(&mut self, known: bool) -> Result<Option<Vec<u8>>, String> {
        // Damage for everything drawn before the grab arrives ahead of this reply.
        self.conn
            .get_input_focus()
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        self.pump()?;
        if known && self.changes.is_empty() && !self.resize_pending && self.tracks_changes() {
            return Ok(None);
        }
        self.grab(self.full())?;
        let (row, h) = (self.width as usize * 4, self.height as usize);
        let mut out = Vec::with_capacity(row * h);
        for line in self.pixels().chunks_exact(self.stride).take(h) {
            out.extend_from_slice(&line[..row]);
        }
        Ok(Some(out))
    }

    /// The current frame as BGRX pixels and their stride (debug marker probe).
    pub fn bgrx(&self) -> Option<(&[u8], usize)> {
        Some((self.pixels(), self.stride))
    }

    /// Whether a root configure event changed the capture dimensions.
    pub fn needs_rebuild(&self) -> bool {
        self.resize_pending
    }

    /// A resize can race a GetImage request before its configure event is processed, and the
    /// screen may have its old size back by now: then only the events tell.
    pub fn geometry_changed(&mut self) -> bool {
        let differs = self
            .conn
            .get_geometry(self.root)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|g| {
                (u32::from(g.width), u32::from(g.height)) != (self.width, self.height)
            });
        differs || (self.pump().is_ok() && self.resize_pending)
    }

    /// Current frame pixels (BGRX, `stride` bytes per row).
    fn pixels(&self) -> &[u8] {
        &self.buf.as_slice()[self.offset..self.offset + self.stride * self.height as usize]
    }

    /// Grab a full-width band into the shm frame at its natural offset.
    pub fn grab(&self, band: Band) -> Result<(), String> {
        let h = band.y1 - band.y0;
        if h == 0 || self.direct {
            return Ok(());
        }
        let off = band.y0 as usize * self.stride;
        self.conn
            .shm_get_image(
                self.root,
                0,
                band.y0 as i16,
                self.width as u16,
                h as u16,
                !0,
                ImageFormat::Z_PIXMAP.into(),
                self.seg,
                off as u32,
            )
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// Asks for damage events on `root`; false if the X server refused.
fn watch_damage(conn: &RustConnection, damage: u32, root: u32) -> Result<bool, String> {
    let created = conn
        .damage_create(damage, root, damage::ReportLevel::RAW_RECTANGLES)
        .map_err(|e| e.to_string())?
        .check();
    match created {
        Ok(()) => Ok(true),
        Err(ReplyError::X11Error(e)) => {
            log::warn!("the X server refused XDamage on the screen ({e:?}): changes go unseen");
            Ok(false)
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Why MIT-SHM may not reach starfold's own segment, for the start-up error.
const SHM_CAUSES: &str = "MIT-SHM needs the X server to attach starfold's own 0600 segment, which \
    it cannot over a TCP connection (use DISPLAY=:N), from another IPC namespace, or as \
    another user";

const DIRECT_FB_OFF: &str =
    "direct framebuffer off (set STARFOLD_DIRECT_FB=1 to read Xvfb's framebuffer directly)";

/// Xvfb's framebuffer is read in place only on request; `STARFOLD_NO_DIRECT_FB` wins.
fn direct_fb_wanted(direct: Option<&str>, no_direct: bool) -> Result<(), String> {
    if no_direct {
        return Err("direct framebuffer off (STARFOLD_NO_DIRECT_FB is set)".into());
    }
    match direct {
        Some("1") => Ok(()),
        _ => Err(DIRECT_FB_OFF.into()),
    }
}

/// The server must write into the segment starfold made: from another IPC namespace the
/// same id can name a different segment, and GetImage would land there.
fn check_server_writes(
    conn: &RustConnection,
    root: u32,
    seg: u32,
    buf: &ShmBuf,
    width: u32,
) -> Result<(), String> {
    let row = width as usize * 4;
    let mut seen = [Vec::new(), Vec::new()];
    for (i, fill) in [0xA5u8, 0x5A].into_iter().enumerate() {
        unsafe { std::ptr::write_bytes(buf.ptr, fill, row) };
        conn.shm_get_image(
            root,
            0,
            0,
            width as u16,
            1,
            !0,
            ImageFormat::Z_PIXMAP.into(),
            seg,
            0,
        )
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| format!("MIT-SHM GetImage failed ({e}). {SHM_CAUSES}"))?;
        seen[i] = buf.as_slice()[..row].to_vec();
    }
    if written_by_server(&seen[0], &seen[1]) {
        Ok(())
    } else {
        Err(format!(
            "the X server accepted MIT-SHM Attach but did not write into starfold's segment \
             (its id names another segment on the server's side). {SHM_CAUSES}"
        ))
    }
}

/// A row filled with 0xA5, then 0x5A, before each GetImage: left as filled both times,
/// the server wrote somewhere else.
fn written_by_server(after_a5: &[u8], after_5a: &[u8]) -> bool {
    !(after_a5.iter().all(|&b| b == 0xA5) && after_5a.iter().all(|&b| b == 0x5A))
}

/// Pid of the X server at the other end of the connection, from the socket's peer
/// credentials: the kernel records them at the server's `listen()`, so no lock file or
/// display name can point at another process.
fn x_server_pid(conn: &RustConnection) -> Result<u32, String> {
    let fd = conn.stream().as_fd().as_raw_fd();
    let mut addr: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of_val(&addr) as libc::socklen_t;
    if unsafe { libc::getsockname(fd, (&raw mut addr).cast(), &mut len) } != 0 {
        return Err(format!("getsockname: {}", std::io::Error::last_os_error()));
    }
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of_val(&cred) as libc::socklen_t;
    let peer = (i32::from(addr.ss_family) == libc::AF_UNIX
        && unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut cred).cast(),
                &mut len,
            )
        } == 0)
        .then_some(cred.pid);
    server_pid_from(i32::from(addr.ss_family), peer)
}

fn server_pid_from(family: i32, peer_pid: Option<i32>) -> Result<u32, String> {
    if family != libc::AF_UNIX {
        return Err("the connection is not a local socket".into());
    }
    match peer_pid {
        None => Err("no peer credentials on the socket".into()),
        Some(pid) if pid <= 0 => Err("the peer is outside this pid namespace".into()),
        Some(pid) => Ok(pid as u32),
    }
}

/// `/proc/self` names this process only when /proc belongs to our pid namespace.
fn proc_is_own(self_link: &str, own_pid: u32) -> Result<(), String> {
    if self_link.parse() == Ok(own_pid) {
        Ok(())
    } else {
        Err(format!(
            "/proc is another pid namespace's (/proc/self is {self_link:?}, this process is {own_pid})"
        ))
    }
}

/// Segments in `/proc/sysvipc/shm` created by `server_pid` and at least `min_size` bytes,
/// as (shmid, size). Without the server's pid there are none.
fn candidates(table: &str, server_pid: Option<u32>, min_size: usize) -> Vec<(i32, usize)> {
    let Some(pid) = server_pid else {
        return Vec::new();
    };
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            let shmid = f.get(1)?.parse().ok()?;
            let size = f.get(3)?.parse().ok()?;
            let cpid: u32 = f.get(4)?.parse().ok()?;
            (cpid == pid && size >= min_size).then_some((shmid, size))
        })
        .collect()
}

#[derive(Debug, PartialEq)]
struct Mapping<'a> {
    start: usize,
    dev: &'a str,
    inode: u64,
    path: &'a str,
}

fn next_field<'a>(s: &mut &'a str) -> Option<&'a str> {
    let t = s.trim_start();
    let end = t.find(char::is_whitespace).unwrap_or(t.len());
    *s = &t[end..];
    (end > 0).then(|| &t[..end])
}

/// One line of `/proc/<pid>/maps`.
fn parse_mapping(line: &str) -> Option<Mapping<'_>> {
    let mut rest = line;
    let range = next_field(&mut rest)?;
    next_field(&mut rest)?;
    next_field(&mut rest)?;
    let dev = next_field(&mut rest)?;
    let inode = next_field(&mut rest)?.parse().ok()?;
    let start = usize::from_str_radix(range.split('-').next()?, 16).ok()?;
    Some(Mapping {
        start,
        dev,
        inode,
        path: rest.trim(),
    })
}

/// What the kernel says about a segment we attached at `addr`.
struct Segment<'a> {
    cpid: i32,
    addr: usize,
    own_maps: &'a str,
    server_maps: Option<&'a str>,
}

/// A segment is the X server's only if it created it and maps it now: the same
/// dev:inode (the inode is the segment id) as our own mapping, so a segment left by an
/// earlier process with the same pid is refused.
fn check_segment(server_pid: u32, s: &Segment) -> Result<(), String> {
    if u32::try_from(s.cpid).ok() != Some(server_pid) {
        return Err(format!(
            "created by pid {}, not the X server ({server_pid})",
            s.cpid
        ));
    }
    let ours = s
        .own_maps
        .lines()
        .filter_map(parse_mapping)
        .find(|m| m.start == s.addr)
        .ok_or("our mapping of it is not in /proc/self/maps")?;
    let maps = s
        .server_maps
        .ok_or("the X server's maps are not readable")?;
    if maps
        .lines()
        .filter_map(parse_mapping)
        .any(|m| m.dev == ours.dev && m.inode == ours.inode)
    {
        Ok(())
    } else {
        Err("the X server does not map it".into())
    }
}

fn be32(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]])
}

/// The screen number in the window name Xvfb writes after the 100 fixed bytes of its
/// XWD header: "Xvfb <host>:<display>.<screen>", NUL-padded.
fn xwd_screen(name: &[u8]) -> Option<usize> {
    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    let name = std::str::from_utf8(&name[..end]).ok()?;
    let (_, place) = name.strip_prefix("Xvfb ")?.rsplit_once(':')?;
    let (display, screen) = place.split_once('.')?;
    display.parse::<u32>().ok()?;
    screen.parse().ok()
}

/// Where the pixels start in an Xvfb XWD segment of `size` bytes and its row stride, if
/// the header is screen `screen`'s and holds `width`x`height` 32-bit pixels inside the
/// segment. All arithmetic on header fields is checked: a header that overflows is refused.
fn xwd_layout(b: &[u8], screen: usize, width: u32, height: u32) -> Result<(usize, usize), String> {
    if b.len() < 100 {
        return Err("too small for an XWD header".into());
    }
    let header_size = be32(b, 0) as usize;
    let (w, h, bpp, bpl, ncolors) = (
        be32(b, 4),
        be32(b, 5),
        be32(b, 11),
        be32(b, 12) as usize,
        be32(b, 19) as usize,
    );
    if be32(b, 1) != 7 || bpp != 32 {
        return Err("not a 32-bit XWD image".into());
    }
    let name = b
        .get(100..header_size)
        .ok_or("the XWD header's size is out of range")?;
    if xwd_screen(name) != Some(screen) {
        return Err(format!(
            "its header names {:?}, not screen {screen}",
            String::from_utf8_lossy(name).trim_end_matches('\0')
        ));
    }
    let row = (w as usize).checked_mul(4).ok_or("width overflows")?;
    if w < width || h < height || bpl < row {
        return Err("smaller than the screen".into());
    }
    let offset = ncolors
        .checked_mul(12)
        .and_then(|c| c.checked_add(header_size))
        .ok_or("colour map overflows")?;
    let end = bpl
        .checked_mul(h as usize)
        .and_then(|p| p.checked_add(offset))
        .ok_or("image size overflows")?;
    if end > b.len() {
        return Err("the image runs past the segment".into());
    }
    Ok((offset, bpl))
}

/// Xvfb started with `-shmem` keeps each screen as an XWD image in a SysV segment.
/// Find screen `screen`'s of the X server we are connected to, check the header and
/// verify pixels against the server before trusting it. After a RandR resize the header
/// still describes the size Xvfb started with: the screen is the top-left
/// `width`x`height` of it, at the header's stride.
fn find_xvfb_framebuffer(
    conn: &RustConnection,
    root: u32,
    screen: usize,
    width: u32,
    height: u32,
) -> Result<(ShmBuf, usize, usize), String> {
    let pid = x_server_pid(conn)
        .map_err(|why| format!("the X server's pid is not known from the connection ({why})"))?;
    let self_link = std::fs::read_link("/proc/self")
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    proc_is_own(&self_link, std::process::id())?;
    let table = std::fs::read_to_string("/proc/sysvipc/shm")
        .map_err(|e| format!("/proc/sysvipc/shm: {e}"))?;
    let server_maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).ok();
    let mut refused = None;
    let min_size = width as usize * height as usize * 4;
    for (shmid, size) in candidates(&table, Some(pid), min_size) {
        let Some(buf) = ShmBuf::attach_readonly(shmid, size) else {
            continue;
        };
        // Checked after the attach, so the id cannot name another segment by now.
        let mut ds: libc::shmid_ds = unsafe { std::mem::zeroed() };
        if unsafe { libc::shmctl(shmid, libc::IPC_STAT, &mut ds) } != 0 || ds.shm_segsz != size {
            continue;
        }
        let own_maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
        let seg = Segment {
            cpid: ds.shm_cpid,
            addr: buf.ptr as usize,
            own_maps: &own_maps,
            server_maps: server_maps.as_deref(),
        };
        if let Err(why) = check_segment(pid, &seg) {
            refused = Some(format!("; shmid {shmid} refused: {why}"));
            continue;
        }
        let b = buf.as_slice();
        let (offset, bpl) = match xwd_layout(b, screen, width, height) {
            Ok(l) => l,
            Err(why) => {
                refused = Some(format!("; shmid {shmid} refused: {why}"));
                continue;
            }
        };
        // Compare a strip of real pixels with what the server reports. The screen may be
        // animating between the two reads, so retry and accept a near-total match.
        let (sy, sh) = (height / 2, 16u32.min(height / 2));
        let mut ok = false;
        for _ in 0..10 {
            let Ok(Ok(img)) = conn
                .get_image(
                    ImageFormat::Z_PIXMAP,
                    root,
                    0,
                    sy as i16,
                    width as u16,
                    sh as u16,
                    !0,
                )
                .map(|c| c.reply())
            else {
                break;
            };
            let (row, total) = (width as usize * 4, width as usize * sh as usize);
            let mut same = 0usize;
            for r in 0..sh as usize {
                let at = |base: usize, stride: usize, y: usize| {
                    let start = y.checked_mul(stride)?.checked_add(base)?;
                    start.checked_add(row).map(|end| start..end)
                };
                let (Some(fb), Some(im)) = (
                    at(offset, bpl, sy as usize + r).and_then(|s| b.get(s)),
                    at(0, row, r).and_then(|s| img.data.get(s)),
                ) else {
                    break;
                };
                same += fb
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(im.as_chunks::<4>().0)
                    .filter(|(a, c)| a[..3] == c[..3])
                    .count();
            }
            if same * 100 >= total * 98 {
                ok = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        if ok {
            return Ok((buf, offset, bpl));
        }
    }
    Err(format!(
        "no segment of the X server (pid {pid}) holds its screen (start Xvfb with -shmem){}",
        refused.unwrap_or_default()
    ))
}

#[cfg(test)]
#[path = "../tests/xvfb/mod.rs"]
mod xvfb;

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::protocol::xproto::{CreateGCAux, Rectangle};
    use x11rb::protocol::xtest::ConnectionExt as _;

    const TABLE: &str = "       key      shmid perms                  size  cpid  lpid nattch   uid   gid  cuid  cgid      atime      dtime      ctime                   rss                  swap
         0          4   777               1232032  3190  3193      1  1000  1000  1000  1000 1795063211 1795063211 1795063211               1232896                     0
         0          5   777               1232032  3195  3198      1  1000  1000  1000  1000 1795063212 1795063212 1795063212               1232896                     0
";
    const SEG: &str = "7f3b2c600000-7f3b2c72d000 r--s 00000000 00:01 5                          /SYSV00000000 (deleted)";
    const OWN_MAPS: &str =
        "55d0c0a00000-55d0c0a21000 r--p 00000000 fd:01 1048602                    /usr/bin/starfold
7f3b2c600000-7f3b2c72d000 r--s 00000000 00:01 5                          /SYSV00000000 (deleted)
7ffd5a3e1000-7ffd5a402000 rw-p 00000000 00:00 0                          [stack]
";
    const SERVER_MAPS: &str =
        "5612aa000000-5612aa2b0000 r-xp 00000000 fd:01 1050113                    /usr/bin/Xvfb
7f9e10200000-7f9e1032d000 rw-s 00000000 00:01 5                          /SYSV00000000 (deleted)
";

    fn seg<'a>(cpid: i32, server_maps: Option<&'a str>) -> Segment<'a> {
        Segment {
            cpid,
            addr: 0x7f3b2c600000,
            own_maps: OWN_MAPS,
            server_maps,
        }
    }

    #[test]
    fn a_sysv_line_of_maps_parses() {
        assert_eq!(
            parse_mapping(SEG),
            Some(Mapping {
                start: 0x7f3b2c600000,
                dev: "00:01",
                inode: 5,
                path: "/SYSV00000000 (deleted)",
            })
        );
        assert_eq!(
            parse_mapping("7ffd5a3e1000-7ffd5a402000 rw-p 00000000 00:00 0 ").map(|m| m.path),
            Some("")
        );
        assert_eq!(parse_mapping(""), None);
    }

    #[test]
    fn without_the_server_pid_no_segment_is_a_candidate() {
        assert_eq!(candidates(TABLE, None, 640 * 480 * 4), vec![]);
        assert_eq!(
            candidates(TABLE, Some(3195), 640 * 480 * 4),
            vec![(5, 1232032)]
        );
        assert_eq!(candidates(TABLE, Some(3195), 1232033), vec![]);
    }

    #[test]
    fn only_a_local_socket_with_a_peer_pid_names_the_server() {
        assert_eq!(server_pid_from(libc::AF_UNIX, Some(3195)), Ok(3195));
        assert!(server_pid_from(libc::AF_INET, Some(3195)).is_err());
        assert!(server_pid_from(libc::AF_INET6, None).is_err());
        assert!(server_pid_from(libc::AF_UNIX, Some(0)).is_err());
        assert!(server_pid_from(libc::AF_UNIX, None).is_err());
    }

    #[test]
    fn a_segment_the_server_created_and_maps_is_accepted() {
        assert_eq!(check_segment(3195, &seg(3195, Some(SERVER_MAPS))), Ok(()));
    }

    #[test]
    fn a_segment_another_process_created_is_refused() {
        assert!(check_segment(3195, &seg(3190, Some(SERVER_MAPS))).is_err());
        assert!(check_segment(3195, &seg(0, Some(SERVER_MAPS))).is_err());
    }

    #[test]
    fn a_stale_segment_of_an_earlier_process_with_the_same_pid_is_refused() {
        let other = SERVER_MAPS.replace("00:01 5 ", "00:01 7 ");
        assert!(check_segment(3195, &seg(3195, Some(&other))).is_err());
        let none = "5612aa000000-5612aa2b0000 r-xp 00000000 fd:01 1050113 /usr/bin/Xvfb\n";
        assert!(check_segment(3195, &seg(3195, Some(none))).is_err());
    }

    #[test]
    fn the_same_inode_on_another_device_is_refused() {
        let other = SERVER_MAPS.replace("00:01 5 ", "00:02 5 ");
        assert!(check_segment(3195, &seg(3195, Some(&other))).is_err());
    }

    #[test]
    fn unreadable_server_maps_prove_nothing() {
        assert!(check_segment(3195, &seg(3195, None)).is_err());
    }

    #[test]
    fn our_own_mapping_must_be_found() {
        let s = Segment {
            addr: 0x7f3b2c700000,
            ..seg(3195, Some(SERVER_MAPS))
        };
        assert!(check_segment(3195, &s).is_err());
    }

    #[test]
    fn the_direct_path_is_off_unless_asked_and_no_direct_wins() {
        assert!(direct_fb_wanted(None, false).is_err());
        assert!(direct_fb_wanted(Some("0"), false).is_err());
        assert!(direct_fb_wanted(Some(""), false).is_err());
        assert_eq!(direct_fb_wanted(Some("1"), false), Ok(()));
        assert!(direct_fb_wanted(Some("1"), true).is_err());
        assert!(direct_fb_wanted(None, true).is_err());
    }

    #[test]
    fn a_row_left_as_filled_twice_was_not_written_by_the_server() {
        let (a5, x5a) = (vec![0xA5; 8], vec![0x5A; 8]);
        assert!(!written_by_server(&a5, &x5a));
        let screen = [0x10, 0x20, 0x30, 0, 0x10, 0x20, 0x30, 0];
        assert!(written_by_server(&screen, &screen));
        assert!(written_by_server(&a5, &a5), "a screen of exactly 0xA5A5A5");
        assert!(
            written_by_server(&x5a, &x5a),
            "a screen of exactly 0x5A5A5A"
        );
    }

    /// An XWD segment of `len` bytes as Xvfb writes it, with these header fields.
    fn xwd(
        name: &str,
        w: u32,
        h: u32,
        bpl: u32,
        ncolors: u32,
        header_size: u32,
        len: usize,
    ) -> Vec<u8> {
        let mut b = vec![0u8; len];
        let mut put = |i: usize, v: u32| b[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
        put(0, header_size);
        put(1, 7);
        put(4, w);
        put(5, h);
        put(11, 32);
        put(12, bpl);
        put(19, ncolors);
        b[100..100 + name.len()].copy_from_slice(name.as_bytes());
        b
    }

    const LEN: usize = 160 + 256 * 12 + 2560 * 480;

    #[test]
    fn the_screen_number_comes_from_the_name_xvfb_writes() {
        assert_eq!(xwd_screen(b"Xvfb sb-fcecb167cfed33d6:6.1\0\0\0"), Some(1));
        assert_eq!(xwd_screen(b"Xvfb host:17.0"), Some(0));
        assert_eq!(xwd_screen(b"Xvfb host:17"), None);
        assert_eq!(xwd_screen(b"Xephyr host:1.0"), None);
        assert_eq!(xwd_screen(b""), None);
    }

    #[test]
    fn a_header_is_taken_only_for_the_screen_it_names() {
        let s1 = xwd("Xvfb vm:6.1", 640, 480, 2560, 256, 160, LEN);
        assert_eq!(xwd_layout(&s1, 1, 640, 480), Ok((160 + 256 * 12, 2560)));
        assert!(xwd_layout(&s1, 0, 640, 480).is_err());
        let s0 = xwd("Xvfb vm:6.0", 640, 480, 2560, 256, 160, LEN);
        assert!(xwd_layout(&s0, 1, 640, 480).is_err());
        assert!(
            xwd_layout(&s1, 1, 800, 480).is_err(),
            "smaller than the screen"
        );
        let short = xwd("Xvfb vm:6.1", 640, 480, 2560, 256, 160, LEN - 1);
        assert!(
            xwd_layout(&short, 1, 640, 480).is_err(),
            "runs past the segment"
        );
    }

    #[test]
    fn a_hostile_header_is_refused_without_a_panic() {
        let m = u32::MAX;
        for (w, h, bpl, ncolors, hs) in [
            (m, 480, 2560, 256, 160),
            (640, m, 2560, 256, 160),
            (640, 480, m, 256, 160),
            (640, 480, 2560, m, 160),
            (640, 480, 2560, 256, m),
            (640, 480, 2560, 256, 20),
            (m, m, m, m, 160),
            (0x4000_0000, 480, 0, 256, 160),
        ] {
            let b = xwd("Xvfb vm:6.1", w, h, bpl, ncolors, hs, LEN);
            assert!(
                xwd_layout(&b, 1, 640, 480).is_err(),
                "w {w} h {h} bpl {bpl} ncolors {ncolors} header {hs}"
            );
        }
        assert!(xwd_layout(&[0; 99], 0, 1, 1).is_err());
    }

    #[test]
    fn proc_of_another_pid_namespace_is_refused() {
        assert_eq!(proc_is_own("4242", 4242), Ok(()));
        assert!(proc_is_own("1", 4242).is_err());
        assert!(proc_is_own("", 4242).is_err());
    }

    /// An Xvfb of its own, or None without one on PATH.
    struct Xvfb(std::process::Child, String);

    impl Xvfb {
        fn start(more: &[&str]) -> Option<Self> {
            use std::io::BufRead;
            if std::env::var_os("PATH")
                .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("Xvfb").is_file()))
            {
                xvfb::prepare();
            }
            let mut child = std::process::Command::new("Xvfb")
                .args(["-displayfd", "1", "-screen", "0", "64x64x24"])
                .args(more)
                .args(["-nolisten", "tcp", "-ac"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| match e.kind() {
                    std::io::ErrorKind::NotFound => eprintln!("skipped: Xvfb is not on PATH"),
                    _ => panic!("Xvfb: {e}"),
                })
                .ok()?;
            let mut line = String::new();
            std::io::BufReader::new(child.stdout.as_mut().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert!(!line.trim().is_empty(), "Xvfb did not start");
            Some(Xvfb(child, format!(":{}", line.trim())))
        }
    }

    impl Drop for Xvfb {
        fn drop(&mut self) {
            unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
            let _ = self.0.wait();
        }
    }

    #[test]
    fn refused_damage_is_noticed() {
        let Some(x) = Xvfb::start(&[]) else { return };
        let (conn, screen) = x11rb::connect(Some(&x.1)).unwrap();
        let root = conn.setup().roots[screen].root;
        conn.damage_query_version(1, 1).unwrap().reply().unwrap();
        let id = conn.generate_id().unwrap();
        assert_eq!(watch_damage(&conn, id, root), Ok(true));
        assert_eq!(watch_damage(&conn, id, root), Ok(false), "an id in use");
    }

    #[test]
    fn a_known_screen_is_skipped_only_while_changes_are_tracked() {
        let Some(x) = Xvfb::start(&[]) else { return };
        let mut cap = Capturer::new(Some(&x.1)).unwrap();
        assert!(cap.tracks_changes());
        cap.snapshot(false).unwrap().unwrap();
        cap.changes.clear();
        assert!(cap.snapshot(true).unwrap().is_none());

        // Painted by another client, and not pumped before the next snapshot asks.
        let (conn, screen) = x11rb::connect(Some(&x.1)).unwrap();
        let root = conn.setup().roots[screen].root;
        for rgb in [0xff0000u32, 0x00ff00, 0x0000ff, 0xffffff] {
            let colour = ChangeWindowAttributesAux::new().background_pixel(rgb);
            conn.change_window_attributes(root, &colour).unwrap();
            conn.clear_area(false, root, 0, 0, 0, 0).unwrap();
            conn.get_input_focus().unwrap().reply().unwrap();
            let shot = cap
                .snapshot(true)
                .unwrap()
                .expect("a change it was told of");
            assert_eq!(shot[..3], rgb.to_le_bytes()[..3]);
            cap.changes.clear();
            assert!(cap.snapshot(true).unwrap().is_none());
        }

        cap.reports = false;
        assert!(!cap.tracks_changes());
        assert!(cap.snapshot(true).unwrap().is_some());
        cap.reports = true;
        cap.direct = true;
        assert!(!cap.tracks_changes());
    }

    /// Waits for Xvfb to have drawn `want` at `x`, `y` of its framebuffer.
    fn drawn(fb: &ShmBuf, at: usize, want: [u8; 3], what: &str) {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while fb.as_slice()[at..at + 3] != want {
            assert!(std::time::Instant::now() < end, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// With a cursor Xvfb has drawn into its framebuffer, which nothing hides here, unlike
    /// when starfold serves: GetImage still returns the screen without it.
    #[test]
    fn getimage_leaves_out_a_pointer_xvfb_has_drawn() {
        let Some(x) = Xvfb::start(&["-shmem"]) else {
            return;
        };
        let (conn, screen) = x11rb::connect(Some(&x.1)).unwrap();
        let root = conn.setup().roots[screen].root;
        conn.xfixes_query_version(5, 0).unwrap().reply().unwrap();
        let (fb, offset, stride) = find_xvfb_framebuffer(&conn, root, screen, 64, 64).unwrap();
        // Xvfb leaves the segment behind; marked now, it goes with the last process.
        unsafe { libc::shmctl(fb.shmid, libc::IPC_RMID, std::ptr::null_mut()) };

        let white = ChangeWindowAttributesAux::new().background_pixel(0xffffff);
        conn.change_window_attributes(root, &white).unwrap();
        conn.clear_area(false, root, 0, 0, 0, 0).unwrap();
        let [shape, gc, cursor] = [(); 3].map(|_| conn.generate_id().unwrap());
        conn.create_pixmap(1, shape, root, 16, 16).unwrap();
        conn.create_gc(gc, shape, &CreateGCAux::new().foreground(1))
            .unwrap();
        let all = Rectangle {
            x: 0,
            y: 0,
            width: 16,
            height: 16,
        };
        conn.poly_fill_rectangle(shape, gc, &[all]).unwrap();
        conn.create_cursor(cursor, shape, shape, 0, 0, 0, 0, 0, 0, 8, 8)
            .unwrap();
        conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().cursor(cursor))
            .unwrap()
            .check()
            .unwrap();

        let mut cap = Capturer::new(Some(&x.1)).unwrap();
        assert!(!cap.direct);
        cap.snapshot(false).unwrap().unwrap();
        cap.changes.clear();
        for (x, y) in [(20i16, 20i16), (44, 44), (20, 44)] {
            conn.xtest_fake_input(6, 0, x11rb::CURRENT_TIME, root, x, y, 0)
                .unwrap()
                .check()
                .unwrap();
            let seen = conn.xfixes_get_cursor_image().unwrap().reply().unwrap();
            assert_eq!((seen.x, seen.y, seen.width, seen.height), (x, y, 16, 16));
            assert!(seen.cursor_image.iter().all(|p| *p == 0xff00_0000));
            let at = offset + y as usize * stride + x as usize * 4;
            drawn(&fb, at, [0; 3], "Xvfb draws the cursor");
            assert!(cap.snapshot(true).unwrap().is_none(), "no damage from it");
            drawn(&fb, at, [0; 3], "Xvfb draws the cursor again");
            let shot = cap.snapshot(false).unwrap().unwrap();
            cap.changes.clear();
            assert!(
                shot.as_chunks::<4>().0.iter().all(|p| p[..3] == [255; 3]),
                "the pointer at {x},{y} is in the picture"
            );
            drawn(&fb, at, [0; 3], "Xvfb draws the cursor again");
        }
        conn.xfixes_hide_cursor(root).unwrap().check().unwrap();
        let at = offset + 44 * stride + 20 * 4;
        drawn(&fb, at, [255; 3], "a hidden cursor leaves the framebuffer");
    }
}
