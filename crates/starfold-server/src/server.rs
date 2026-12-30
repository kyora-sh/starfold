//! HTTP + WebSocket front end. Serves the embedded web client and the media/input socket.

use crate::frame::{self, FrameError};
use crate::hub::{Client, Hub, Out, Phase, Proto};
use crate::input::InputEvent;
use crate::input_order::Inbox;
use crate::negotiate::ClientMsg;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use bytes::Bytes;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

#[derive(Clone)]
pub struct AppState {
    pub hub: Arc<Hub>,
    pub audio: bool,
    pub epoch: Instant,
    pub files: Arc<crate::files::Files>,
    pub mic: Option<std::sync::mpsc::Sender<crate::mic::MicMsg>>,
    /// Clients may resize the desktop to their window (--enable-resize).
    pub resize: bool,
    /// Viewers only watch: input, clipboard writes and the microphone are refused (--read-only).
    pub read_only: bool,
    pub recorder: Arc<crate::record::Recorder>,
    /// The web client's page, with its title filled in (`index_html`).
    pub index: Page,
    /// The page's icon and its content type (--favicon).
    pub favicon: Bytes,
    pub favicon_type: &'static str,
    /// The host's encoders, probed at startup.
    pub encoders: Arc<crate::encoder::caps::Registry>,
    /// Every WebSocket message is binary with a kind byte (--framed, see frame.rs).
    pub framed: bool,
    /// Video and audio on a TCP connection of their own (--listen-media-tcp, see media.rs).
    pub media_tcp: Option<Arc<crate::media::Tcp>>,
    /// Video and audio on QUIC (--listen-quic, see quic.rs).
    pub media_quic: Option<Arc<crate::quic::Quic>>,
}

/// The directory --listen-unix made and the socket in it, with what shutdown needs to
/// remove exactly those: both directories as opened, and each entry's device and inode.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct SocketFile {
    parent: std::os::fd::OwnedFd,
    name: std::ffi::CString,
    dir: std::os::fd::OwnedFd,
    dir_id: (libc::dev_t, libc::ino_t),
    socket_id: Option<(libc::dev_t, libc::ino_t)>,
    /// The listening socket (a duplicate descriptor), shut down before the name goes.
    listener: Option<std::os::fd::OwnedFd>,
}

/// The socket's name in the --listen-unix directory.
#[cfg(target_os = "linux")]
const SOCKET: &std::ffi::CStr = c"s";

/// Where clients connect for --listen-unix `dir`.
#[cfg(target_os = "linux")]
pub fn unix_socket_path(dir: &Path) -> std::path::PathBuf {
    dir.join(SOCKET.to_str().unwrap())
}

#[cfg(target_os = "linux")]
fn cvt(r: libc::c_int) -> std::io::Result<libc::c_int> {
    if r < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn cname(s: &std::ffi::OsStr) -> std::io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(s.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "a NUL in the path"))
}

/// Opens `name` in `dir` (or a path, with `dir` None), refusing a symlink.
#[cfg(target_os = "linux")]
pub(crate) fn open_at(
    dir: Option<&std::os::fd::OwnedFd>,
    name: &std::ffi::CStr,
    flags: libc::c_int,
) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let at = dir.map_or(libc::AT_FDCWD, |d| d.as_raw_fd());
    let fd = cvt(unsafe {
        libc::openat(
            at,
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    })?;
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

#[cfg(target_os = "linux")]
fn fstat(fd: &std::os::fd::OwnedFd) -> std::io::Result<libc::stat> {
    use std::os::fd::AsRawFd;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    cvt(unsafe { libc::fstat(fd.as_raw_fd(), &mut st) })?;
    Ok(st)
}

/// `name` in `dir`, not following a symlink.
#[cfg(target_os = "linux")]
pub(crate) fn stat_at(
    dir: &std::os::fd::OwnedFd,
    name: &std::ffi::CStr,
) -> std::io::Result<libc::stat> {
    use std::os::fd::AsRawFd;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    cvt(unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })?;
    Ok(st)
}

#[cfg(target_os = "linux")]
fn id(st: &libc::stat) -> (libc::dev_t, libc::ino_t) {
    (st.st_dev, st.st_ino)
}

#[cfg(target_os = "linux")]
fn is_socket(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFSOCK
}

#[cfg(target_os = "linux")]
fn unlink_at(
    dir: &std::os::fd::OwnedFd,
    name: &std::ffi::CStr,
    flags: libc::c_int,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    cvt(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) }).map(|_| ())
}

#[cfg(target_os = "linux")]
fn acl_left() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "the new directory kept an ACL",
    )
}

/// Removes the POSIX ACLs a new directory inherits from its parent's default ACL, and
/// checks none is left: its mode bits then say who reaches it and what is made in it.
#[cfg(target_os = "linux")]
fn clear_acl(dir: &std::os::fd::OwnedFd) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let absent = |e: std::io::Error| match e.raw_os_error() {
        Some(libc::ENODATA | libc::EOPNOTSUPP) => Ok(()),
        _ => Err(e),
    };
    for name in [c"system.posix_acl_default", c"system.posix_acl_access"] {
        if unsafe { libc::fremovexattr(dir.as_raw_fd(), name.as_ptr()) } < 0 {
            absent(std::io::Error::last_os_error())?;
        }
        let r = unsafe { libc::fgetxattr(dir.as_raw_fd(), name.as_ptr(), std::ptr::null_mut(), 0) };
        if r >= 0 {
            return Err(acl_left());
        }
        absent(std::io::Error::last_os_error())?;
    }
    Ok(())
}

/// The --listen-unix path's contract, checked on each directory of the walk as opened: no
/// other user can rename or replace entries in it. That is a directory owned by this user
/// or by root, writable by no one else unless it is sticky (as /tmp is), and with no ACL
/// entry that lets anyone else write to it. When every directory from / down to the parent
/// passes, nobody else can move the new directory, or any directory above it, aside or put
/// something in its place.
#[cfg(target_os = "linux")]
pub(crate) fn check_dir(
    dir: &std::os::fd::OwnedFd,
    shown: &Path,
    path: &Path,
    who: &str,
) -> std::io::Result<()> {
    let st = fstat(dir)?;
    let me = unsafe { libc::geteuid() };
    let mode = st.st_mode & 0o7777;
    let fs = filesystem_refusal(dir)?;
    let why = if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        "is not a directory".to_string()
    } else if let Some(fs) = fs {
        fs
    } else if st.st_uid != me && st.st_uid != 0 {
        format!("belongs to user {} (mode {mode:04o})", st.st_uid)
    } else if st.st_mode & 0o022 != 0 && st.st_mode & libc::S_ISVTX == 0 {
        format!("is writable by other users and not sticky (mode {mode:04o})")
    } else if acl_lets_others_write(dir)? {
        "has an ACL entry that lets other users add or remove entries".to_string()
    } else {
        return Ok(());
    };
    Err(untrusted(path, shown, &why, who))
}

/// Why the directory `dir` can't be on the --listen-unix path because of the filesystem it
/// is on, or None. procfs is refused: its links resolve differently for each process. A
/// FUSE-type filesystem (whose daemon reports owners and modes as it likes) is judged by its
/// mount ([`judge_fuse_mount`]): virtiofs, and a FUSE mount of root's or this user's, are
/// taken; any other, or one whose mount can't be found, is refused.
#[cfg(target_os = "linux")]
fn filesystem_refusal(dir: &std::os::fd::OwnedFd) -> std::io::Result<Option<String>> {
    use nix::sys::statfs::{FUSE_SUPER_MAGIC, PROC_SUPER_MAGIC};
    Ok(
        match nix::sys::statfs::fstatfs(dir)
            .map_err(std::io::Error::from)?
            .filesystem_type()
        {
            PROC_SUPER_MAGIC => {
                Some("is on procfs, whose links resolve differently for each process".into())
            }
            FUSE_SUPER_MAGIC => judge_fuse_mount(
                mount_id(dir),
                read_proc_self(Path::new("/proc"), "mountinfo", 16 << 20),
                unsafe { libc::geteuid() },
            )
            .err(),
            _ => None,
        },
    )
}

/// The id of the mount `fd` is on (statx `STATX_MNT_ID`, Linux 5.8 and later), or None.
#[cfg(target_os = "linux")]
fn mount_id(fd: &std::os::fd::OwnedFd) -> Option<u64> {
    use std::os::fd::AsRawFd;
    let mut stx: libc::statx = unsafe { std::mem::zeroed() };
    let r = unsafe {
        libc::statx(
            fd.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_MNT_ID,
            &mut stx,
        )
    };
    (r == 0 && stx.stx_mask & libc::STATX_MNT_ID != 0).then_some(stx.stx_mnt_id)
}

/// Whether a directory on a FUSE-type filesystem whose mount is `id` may be on the path, from
/// `mountinfo` (/proc/self/mountinfo as read) and this process's euid: `Ok` for virtiofs, and
/// for `fuse`, `fuseblk` or `fuse.*` when its `user_id=` option is 0 or `euid` (a FUSE mount
/// of root's is the administrator's, like a root-owned directory). `Err` says why not, as the
/// rest of "<directory> ...": no mount id, a mountinfo that can't be read, a mount that isn't
/// in it, another user's FUSE mount, or anything else; it quotes the mount's line.
#[cfg(target_os = "linux")]
pub fn judge_fuse_mount(
    id: Option<u64>,
    mountinfo: Result<Vec<u8>, String>,
    euid: u32,
) -> Result<(), String> {
    let id = id.ok_or("is on FUSE, and the kernel gives no mount id to look it up by (statx STATX_MNT_ID needs Linux 5.8 or later)")?;
    let info =
        mountinfo.map_err(|e| format!("is on FUSE, and its mount can't be looked up: {e}"))?;
    let key = id.to_string();
    let line = info
        .split(|b| *b == b'\n')
        .find(|l| l.split(|b| *b == b' ').next() == Some(key.as_bytes()))
        .ok_or_else(|| format!("is on FUSE, and its mount {id} isn't in /proc/self/mountinfo"))?;
    let quoted = quote_bytes(line);
    let after = std::str::from_utf8(line)
        .ok()
        .and_then(|l| l.split_once(" - "))
        .map(|(_, after)| after)
        .ok_or_else(|| format!("is on FUSE, and its mount reads {quoted}"))?;
    let mut fields = after.split(' ');
    let fstype = fields.next().unwrap_or("");
    let options = fields.nth(1).unwrap_or("");
    if fstype == "virtiofs" {
        return Ok(());
    }
    if fstype == "fuse" || fstype == "fuseblk" || fstype.starts_with("fuse.") {
        let owner = options
            .split(',')
            .find_map(|o| o.strip_prefix("user_id="))
            .and_then(|v| v.parse::<u32>().ok());
        return match owner {
            Some(u) if u == 0 || u == euid => Ok(()),
            Some(u) => Err(format!(
                "is on a FUSE mount of user {u}, whose daemon reports owners and modes as it \
                 likes (mount {quoted})"
            )),
            None => Err(format!(
                "is on a FUSE mount whose owner can't be read (mount {quoted})"
            )),
        };
    }
    Err(format!(
        "is on a FUSE-type filesystem that is neither virtiofs nor FUSE (mount {quoted})"
    ))
}

#[cfg(target_os = "linux")]
fn untrusted(path: &Path, shown: &Path, why: &str, who: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        format!(
            "{}: {} {why}; {who} needs every directory on the way to belong to you \
             or root and to let no other user rename entries in it (writable by no one else \
             unless sticky, as /tmp is)",
            path.display(),
            shown.display()
        ),
    )
}

/// Whether something listens on the unix socket at `path`: a nonblocking connect, so a
/// listener with a full backlog answers at once (`EAGAIN`, taken as listening) instead of
/// holding the start. `Ok` means it listens; `ECONNREFUSED` that nothing does.
#[cfg(target_os = "linux")]
fn probe(path: &Path) -> std::io::Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let sock = cvt(unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    })?;
    let sock = unsafe { std::os::fd::OwnedFd::from_raw_fd(sock) };
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= addr.sun_path.len() {
        return Err(std::io::Error::from_raw_os_error(libc::ENAMETOOLONG));
    }
    for (d, b) in addr.sun_path.iter_mut().zip(bytes) {
        *d = *b as libc::c_char;
    }
    let r = unsafe {
        libc::connect(
            sock.as_raw_fd(),
            (&raw const addr).cast(),
            std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        )
    };
    match r {
        0 => Ok(()),
        _ => match std::io::Error::last_os_error() {
            e if e.raw_os_error() == Some(libc::EAGAIN) => Ok(()),
            e => Err(e),
        },
    }
}

/// How many symlinks [`open_trusted_dir`] follows on one walk.
#[cfg(target_os = "linux")]
const MAX_SYMLINKS: usize = 40;

/// Opens the directory `dir` (relative to the working directory if it isn't absolute) for
/// `path`, given to `who` (named in a refusal), walking from / one component at a time with `O_NOFOLLOW`, so
/// nothing redirects the walk between the checks and the open: every directory on the way,
/// / and `dir` included, must pass [`check_dir`]. A symlink on the way is followed only if
/// it belongs to this user or root (it sits in a directory that passed, so no one else can
/// replace it), and its target is walked by the same rules.
#[cfg(target_os = "linux")]
pub fn open_trusted_dir(
    dir: &Path,
    path: &Path,
    who: &str,
) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::ffi::OsString;
    use std::path::{Component, PathBuf};
    let flags = libc::O_PATH | libc::O_DIRECTORY;
    let me = unsafe { libc::geteuid() };
    let push = |pending: &mut Vec<OsString>, p: &Path| {
        let start = pending.len();
        for c in p.components() {
            match c {
                Component::RootDir => pending.push("/".into()),
                Component::ParentDir => pending.push("..".into()),
                Component::Normal(n) => pending.push(n.to_os_string()),
                Component::CurDir | Component::Prefix(_) => {}
            }
        }
        pending[start..].reverse();
    };
    let mut pending = Vec::new();
    push(&mut pending, dir);
    if !dir.is_absolute() {
        push(&mut pending, &std::env::current_dir()?);
    }
    let root = || -> std::io::Result<std::os::fd::OwnedFd> {
        let fd = open_at(None, c"/", flags)?;
        check_dir(&fd, Path::new("/"), path, who)?;
        Ok(fd)
    };
    let mut fd = root()?;
    let mut shown = PathBuf::from("/");
    let mut links = 0;
    while let Some(c) = pending.pop() {
        if c == "/" {
            fd = root()?;
            shown = PathBuf::from("/");
            continue;
        }
        let name = cname(&c)?;
        let here = shown.join(&c);
        match open_at(Some(&fd), &name, flags) {
            Ok(next) => {
                check_dir(&next, &here, path, who)?;
                fd = next;
                shown = here;
            }
            Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
                let st = stat_at(&fd, &name)?;
                if st.st_mode & libc::S_IFMT != libc::S_IFLNK {
                    return Err(std::io::Error::new(
                        e.kind(),
                        format!("{}: {} is not a directory", path.display(), here.display()),
                    ));
                }
                if st.st_uid != me && st.st_uid != 0 {
                    return Err(untrusted(
                        path,
                        &here,
                        &format!("is a symlink that belongs to user {}", st.st_uid),
                        who,
                    ));
                }
                links += 1;
                if links > MAX_SYMLINKS {
                    return Err(untrusted(path, &here, "is one symlink too many", who));
                }
                let target =
                    nix::fcntl::readlinkat(&fd, name.as_c_str()).map_err(std::io::Error::from)?;
                push(&mut pending, Path::new(&target));
            }
            Err(e) => {
                return Err(std::io::Error::new(
                    e.kind(),
                    format!("{}: {}: {e}", path.display(), here.display()),
                ));
            }
        }
    }
    Ok(fd)
}

/// The directory's access ACL has a named user or group entry with write permission that
/// its mask doesn't take away. Read through /proc/self/fd, which names exactly the open
/// directory, since an `O_PATH` descriptor has no `fgetxattr`.
#[cfg(target_os = "linux")]
fn acl_lets_others_write(dir: &std::os::fd::OwnedFd) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    let name = c"system.posix_acl_access";
    let mut buf = vec![0u8; 4096];
    let at = cname(std::ffi::OsStr::new(&format!(
        "/proc/self/fd/{}",
        dir.as_raw_fd()
    )))?;
    let n = unsafe {
        libc::getxattr(
            at.as_ptr(),
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n < 0 {
        let e = std::io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(libc::ENODATA | libc::EOPNOTSUPP) => Ok(false),
            _ => Err(e),
        };
    }
    let entries: Vec<(u16, u16)> = buf[4.min(n as usize)..n as usize]
        .as_chunks::<8>()
        .0
        .iter()
        .map(|e| {
            (
                u16::from_le_bytes([e[0], e[1]]),
                u16::from_le_bytes([e[2], e[3]]),
            )
        })
        .collect();
    const USER: u16 = 0x02;
    const GROUP: u16 = 0x08;
    const MASK: u16 = 0x10;
    const WRITE: u16 = 0x02;
    let mask_writes = entries
        .iter()
        .find(|e| e.0 == MASK)
        .is_none_or(|e| e.1 & WRITE != 0);
    Ok(mask_writes
        && entries
            .iter()
            .any(|e| (e.0 == USER || e.0 == GROUP) && e.1 & WRITE != 0))
}

/// Serves --listen-unix: makes the directory `path` (its parent must exist, reached by
/// [`open_trusted_dir`]) for this user alone, or takes an existing one that is a directory
/// of this user's with mode 0700, locks it (`flock`, held while the directory stays open),
/// and binds a socket named `s` in it with permissions `mode`. An `s` already there is
/// replaced only if it is a socket of this user's that refuses a connection; anything
/// else in the way is an error naming it. Every step after the mkdir works on the
/// directory as opened. Group or other access in `mode` gives that class search
/// permission on the directory, once the socket has its mode.
///
/// The walk to the parent ([`open_trusted_dir`]) is what keeps another user from
/// substituting the path while it is bound; who may talk to the server is decided by the
/// peer check every connection passes ([`PeerChecked`]).
///
/// It changes the process's working directory and umask while it binds (see [`bind_in`]),
/// so it runs before any other thread exists: the binary calls it first thing.
#[cfg(target_os = "linux")]
pub fn bind_unix_std(
    path: &Path,
    mode: u32,
) -> std::io::Result<(std::os::unix::net::UnixListener, SocketFile)> {
    use std::io::{Error, ErrorKind};
    use std::os::fd::AsRawFd;
    let invalid = |m: String| Error::new(ErrorKind::InvalidInput, m);
    let name = path
        .file_name()
        .ok_or_else(|| invalid(format!("{} has no directory name", path.display())))?;
    let socket = unix_socket_path(path);
    let max = unsafe { std::mem::zeroed::<libc::sockaddr_un>() }
        .sun_path
        .len()
        - 1;
    if socket.as_os_str().len() > max {
        return Err(invalid(format!(
            "{} is too long for a unix socket: {} bytes, at most {max}",
            socket.display(),
            socket.as_os_str().len()
        )));
    }
    let parent_path = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = cname(name)?;
    let parent = open_trusted_dir(parent_path, path, "--listen-unix")?;
    let me = unsafe { libc::geteuid() };
    let fresh = unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } == 0;
    if !fresh {
        let e = Error::last_os_error();
        if e.raw_os_error() != Some(libc::EEXIST) {
            return Err(e);
        }
    }
    let describe = |st: &libc::stat| {
        let kind = match st.st_mode & libc::S_IFMT {
            libc::S_IFDIR => "a directory",
            libc::S_IFLNK => "a symlink",
            libc::S_IFSOCK => "a socket",
            libc::S_IFREG => "a file",
            _ => "something else",
        };
        format!(
            "{kind}, owner uid {}, mode {:04o}",
            st.st_uid,
            st.st_mode & 0o7777
        )
    };
    let in_the_way = |what: &Path, why: String| {
        Error::new(
            ErrorKind::AlreadyExists,
            format!(
                "{} is in the way ({why}): --listen-unix takes an existing directory only if \
                 it is a directory of this user's with mode 0700, and replaces a socket in it \
                 only if it is this user's and nothing listens on it",
                what.display()
            ),
        )
    };
    let moved = || {
        Error::new(
            ErrorKind::PermissionDenied,
            format!("{} changed while it was set up", path.display()),
        )
    };
    // Until the directory is open, what can't be set up takes back the empty directory just
    // made (an empty directory of ours under that name; a umask of 0777, say, makes one
    // even its owner can't open), so the next start isn't refused for it. A directory that
    // was there before is never removed here.
    let unmake = |e: Error| {
        let ours = fresh
            && stat_at(&parent, &name)
                .is_ok_and(|s| s.st_mode & libc::S_IFMT == libc::S_IFDIR && s.st_uid == me);
        if ours {
            let _ = unlink_at(&parent, &name, libc::AT_REMOVEDIR);
        }
        e
    };
    if !fresh {
        let there = stat_at(&parent, &name)?;
        if there.st_mode & libc::S_IFMT != libc::S_IFDIR
            || there.st_uid != me
            || !matches!(there.st_mode & 0o7777, 0o700 | 0o2700)
        {
            return Err(in_the_way(path, describe(&there)));
        }
    }
    let dir = open_at(Some(&parent), &name, libc::O_RDONLY | libc::O_DIRECTORY)
        .map_err(|e| match e.raw_os_error() {
            Some(libc::ELOOP | libc::ENOTDIR) if fresh => moved(),
            Some(libc::ELOOP | libc::ENOTDIR) => in_the_way(
                path,
                stat_at(&parent, &name)
                    .map_or_else(|e| format!("can't be read: {e}"), |st| describe(&st)),
            ),
            _ => e,
        })
        .map_err(unmake)?;
    let st = fstat(&dir).map_err(unmake)?;
    if let Some(why) = filesystem_refusal(&dir).map_err(unmake)? {
        return Err(unmake(untrusted(path, path, &why, "--listen-unix")));
    }
    let made = stat_at(&parent, &name).map_err(unmake)?;
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR || id(&st) != id(&made) {
        return Err(moved());
    }
    if !fresh && (st.st_uid != me || !matches!(st.st_mode & 0o7777, 0o700 | 0o2700)) {
        return Err(in_the_way(path, describe(&st)));
    }
    if st.st_uid != me {
        return Err(moved());
    }
    // Held for as long as the directory stays open, which is the server's life: a second
    // start on the same directory, live or racing, is turned away here and touches nothing.
    if unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } < 0 {
        let e = Error::last_os_error();
        return Err(match e.raw_os_error() {
            Some(libc::EWOULDBLOCK) => Error::new(
                ErrorKind::AlreadyExists,
                format!("{}: another server is using it", path.display()),
            ),
            _ => e,
        });
    }
    if !fresh {
        let socket_path = unix_socket_path(path);
        match stat_at(&dir, SOCKET) {
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {}
            Err(e) => return Err(e),
            Ok(s) if is_socket(&s) && s.st_uid == me => match probe(&socket_path) {
                Err(e) if e.raw_os_error() == Some(libc::ECONNREFUSED) => {
                    unlink_at(&dir, SOCKET, 0)?;
                }
                Ok(()) => {
                    return Err(in_the_way(
                        &socket_path,
                        "a socket something listens on".to_string(),
                    ));
                }
                Err(e) => {
                    return Err(in_the_way(
                        &socket_path,
                        format!("a socket that can't be probed: {e}"),
                    ));
                }
            },
            Ok(s) => return Err(in_the_way(&socket_path, describe(&s))),
        }
    }
    let mut file = SocketFile {
        parent,
        name,
        dir,
        dir_id: id(&st),
        socket_id: None,
        listener: None,
    };
    // Connecting takes write permission on the socket, so only a class that has it gets
    // search permission on the directory.
    let reach =
        (if mode & 0o020 != 0 { 0o010 } else { 0 }) | (if mode & 0o002 != 0 { 0o001 } else { 0 });
    // The directory's group is the one the socket gets (this process's), whatever a setgid
    // parent gave it, so the group that may connect is the group that may search.
    let egid = unsafe { libc::getegid() };
    if st.st_gid != egid {
        let set = cvt(unsafe { libc::fchown(file.dir.as_raw_fd(), libc::uid_t::MAX, egid) })
            .is_ok()
            && fstat(&file.dir).is_ok_and(|s| s.st_gid == egid);
        if !set {
            remove_unix(&file);
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                format!(
                    "{}: its group can't be this process's ({egid}), as the socket's will be",
                    path.display()
                ),
            ));
        }
    }
    let set_mode = |file: &SocketFile, m: u32| -> std::io::Result<()> {
        cvt(unsafe { libc::fchmod(file.dir.as_raw_fd(), m as libc::mode_t) })?;
        match fstat(&file.dir)?.st_mode as u32 & 0o7777 == m {
            true => Ok(()),
            false => Err(moved()),
        }
    };
    let bound = (|| {
        clear_acl(&file.dir)?;
        set_mode(&file, 0o700)?;
        #[cfg(test)]
        if let Some(race) = BEFORE_BIND.with(|h| h.take()) {
            race();
        }
        let bound = bind_in(&file.dir, mode, &mut file.socket_id)?;
        file.listener = Some(std::os::fd::OwnedFd::from(bound.try_clone()?));
        set_mode(&file, 0o700 | reach)?;
        Ok(bound)
    })();
    match bound {
        Ok(listener) => Ok((listener, file)),
        Err(e) => {
            remove_unix(&file);
            Err(e)
        }
    }
}

/// Binds and listens on `s` in `dir`, with permissions `mode`, without a path: with `dir`
/// as the working directory and the umask that gives `mode`, `bind("s")`. The socket's
/// identity goes on record (`socket_id`) right after the bind, so the cleanup finds it
/// whatever fails next; then the mode is read back and the socket listens. If that first
/// look at the socket fails (an EIO, say), there is no identity to record, so `s` is
/// unlinked by name in `dir` as held open: a directory this process made, mode 0700 at
/// that moment, where only this uid or root can have put another entry.
///
/// The umask is restored, and then the working directory (`fchdir` to the one held open
/// at the start), on every path. Both are the process's, so nothing else may run
/// meanwhile: no other thread exists. The return `fchdir` can fail (EACCES once search
/// permission on that directory is gone): that is an error of its own, whatever happened
/// before it, and the message names both; the binary then exits.
#[cfg(target_os = "linux")]
pub fn bind_in(
    dir: &std::os::fd::OwnedFd,
    mode: u32,
    socket_id: &mut Option<(libc::dev_t, libc::ino_t)>,
) -> std::io::Result<std::os::unix::net::UnixListener> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let saved = open_at(None, c".", libc::O_PATH | libc::O_DIRECTORY)?;
    let umask = unsafe { libc::umask((0o777 & !mode) as libc::mode_t) };
    let bound = (|| {
        cvt(unsafe { libc::fchdir(dir.as_raw_fd()) })?;
        let fd =
            cvt(unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) })?;
        let sock = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        addr.sun_path[0] = b's' as libc::c_char;
        let len = std::mem::size_of::<libc::sa_family_t>() + 2;
        #[cfg(test)]
        fail_at("bind")?;
        cvt(unsafe {
            libc::bind(
                fd,
                &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                len as libc::socklen_t,
            )
        })?;
        let st = match fail_at("stat").and_then(|()| stat_at(dir, SOCKET)) {
            Ok(st) => st,
            Err(e) => {
                return Err(match unlink_at(dir, SOCKET, 0) {
                    Ok(()) => e,
                    Err(u) => std::io::Error::new(
                        e.kind(),
                        format!("{e}; and the socket could not be removed: {u}"),
                    ),
                })
            }
        };
        if !is_socket(&st) {
            return Err(std::io::Error::other(
                "what was bound in the directory is no socket",
            ));
        }
        *socket_id = Some(id(&st));
        if st.st_mode as u32 & 0o777 != mode {
            return Err(std::io::Error::other(format!(
                "the socket came out mode {:o}, not {mode:o}",
                st.st_mode as u32 & 0o777
            )));
        }
        #[cfg(test)]
        fail_at("listen")?;
        cvt(unsafe { libc::listen(fd, 1024) })?;
        Ok(std::os::unix::net::UnixListener::from(sock))
    })();
    unsafe { libc::umask(umask) };
    let back = fail_at("return").and_then(|()| cvt(unsafe { libc::fchdir(saved.as_raw_fd()) }));
    match (bound, back) {
        (bound, Ok(_)) => bound,
        (bound, Err(e)) => Err(std::io::Error::new(
            e.kind(),
            format!(
                "could not return to the working directory it started in: {e}{}",
                bound
                    .err()
                    .map_or(String::new(), |b| format!("; before that: {b}"))
            ),
        )),
    }
}

/// The bound listener of [`bind_unix_std`], registered with tokio; on a failure the socket
/// and directory are removed.
#[cfg(target_os = "linux")]
pub fn register(
    listener: std::os::unix::net::UnixListener,
    file: &SocketFile,
) -> std::io::Result<tokio::net::UnixListener> {
    let r = (|| {
        listener.set_nonblocking(true)?;
        #[cfg(test)]
        if REGISTRATION_FAILS.with(|f| f.take()) {
            return Err(std::io::Error::other(
                "injected: the listener's registration failed",
            ));
        }
        tokio::net::UnixListener::from_std(listener)
    })();
    if r.is_err() {
        remove_unix(file);
    }
    r
}

#[cfg(target_os = "linux")]
static AT_EXIT: std::sync::OnceLock<SocketFile> = std::sync::OnceLock::new();

/// Keeps `file` for the rest of the process, and removes what it names when the process
/// exits through `exit` (a startup error after the bind as much as a shutdown). A crash
/// or a kill by signal leaves it; the next start on the path takes it back if it can
/// ([`bind_unix_std`]).
#[cfg(target_os = "linux")]
pub fn remove_at_exit(file: SocketFile) -> &'static SocketFile {
    extern "C" fn remove() {
        if let Some(file) = AT_EXIT.get() {
            remove_unix(file);
        }
    }
    let file = AT_EXIT.get_or_init(|| file);
    unsafe { libc::atexit(remove) };
    file
}

/// The full identity map, which the initial user namespace has (and a namespace root gave
/// the same map): every
/// uid is mapped, so a peer's SO_PEERCRED uid is exact and never stands for "unmapped".
#[cfg(target_os = "linux")]
const IDENTITY_UID_MAP: [&[u8]; 3] = [b"0", b"0", b"4294967295"];

/// How much of a uid_map a refusal quotes.
#[cfg(target_os = "linux")]
const QUOTED_MAP_BYTES: usize = 200;

/// Whether `map`, the contents of a uid_map, is exactly the full identity map: one line
/// of the three fields `0 0 4294967295`, as the kernel writes them (space padded, no
/// leading zeros, one newline at the end). Anything else is not: a partial or shifted map,
/// more lines, an empty map (a namespace with nothing mapped yet).
#[cfg(target_os = "linux")]
pub fn is_identity_uid_map(map: &[u8]) -> bool {
    let Some(line) = map.strip_suffix(b"\n") else {
        return false;
    };
    if line.contains(&b'\n') {
        return false;
    }
    line.split(|b| *b == b' ')
        .filter(|f| !f.is_empty())
        .eq(IDENTITY_UID_MAP)
}

/// What a refusal says a file held: the bytes, escaped, cut at [`QUOTED_MAP_BYTES`].
#[cfg(target_os = "linux")]
fn quote_bytes(map: &[u8]) -> String {
    let shown = &map[..map.len().min(QUOTED_MAP_BYTES)];
    let quoted: String = shown.escape_ascii().to_string();
    if shown.len() < map.len() {
        format!(
            "\"{quoted}\" (the first {} of {} bytes)",
            shown.len(),
            map.len()
        )
    } else {
        format!("\"{quoted}\"")
    }
}

/// Reads this process's uid_map from the procfs mounted at `proc`: the directory is opened
/// `O_NOFOLLOW` and must be procfs (`fstatfs`, PROC_SUPER_MAGIC); `self/uid_map` is opened
/// from it with `openat2` crossing no mount (`RESOLVE_NO_XDEV`, so nothing bind-mounted over
/// the file or a directory on the way is read) and following no magic link; the file opened
/// must be procfs too. Any failure is an error that says which step failed.
#[cfg(target_os = "linux")]
fn read_uid_map(proc: &Path) -> Result<Vec<u8>, String> {
    read_proc_self(proc, "uid_map", 64 * 1024)
}

/// Reads `self/<file>` of the procfs mounted at `proc`, at most `limit` bytes, the way
/// [`read_uid_map`] says: `proc` must be procfs, the file is opened with `openat2` crossing
/// no mount and following no magic link, and must be procfs too.
#[cfg(target_os = "linux")]
fn read_proc_self(proc: &Path, file: &str, limit: u64) -> Result<Vec<u8>, String> {
    use nix::fcntl::{open, openat2, OFlag, OpenHow, ResolveFlag};
    use nix::sys::stat::Mode;
    use nix::sys::statfs::{fstatfs, PROC_SUPER_MAGIC};
    use std::io::Read;
    let procfs = |fd: &std::os::fd::OwnedFd, what: &str| -> Result<(), String> {
        let t = fstatfs(fd)
            .map_err(|e| format!("{what}: fstatfs: {e}"))?
            .filesystem_type();
        if t == PROC_SUPER_MAGIC {
            Ok(())
        } else {
            Err(format!("{what} is not procfs (filesystem type {t:?})"))
        }
    };
    let root = open(
        proc,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("{}: {e}", proc.display()))?;
    procfs(&root, &proc.display().to_string())?;
    let rel = format!("self/{file}");
    let at = proc.join(&rel);
    let map = openat2(
        &root,
        rel.as_str(),
        OpenHow::new()
            .flags(OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC)
            .resolve(ResolveFlag::RESOLVE_NO_XDEV | ResolveFlag::RESOLVE_NO_MAGICLINKS),
    )
    .map_err(|e| format!("{}: openat2: {e}", at.display()))?;
    procfs(&map, &at.display().to_string())?;
    let mut read = Vec::new();
    std::fs::File::from(map)
        .take(limit)
        .read_to_end(&mut read)
        .map_err(|e| format!("{}: {e}", at.display()))?;
    Ok(read)
}

/// Whether the procfs at `proc` shows this process in a user namespace with the full
/// identity uid map, which the unix listener needs: there every uid is mapped, so the
/// kernel never reports a peer as the overflow uid, which could otherwise be this
/// process's own. `Err` says why not, quoting what uid_map held. A uid_map is written once,
/// so the answer can't change later.
#[cfg(target_os = "linux")]
pub fn uid_map_is_identity(proc: &Path) -> Result<(), String> {
    identity_uid_map(proc).map_err(|e| {
        format!(
            "--listen-unix: refusing: {e}; the unix listener runs only in a user namespace \
             whose uid map is the identity (\"0 0 4294967295\"), where every peer's uid is \
             exact"
        )
    })
}

/// Why the procfs at `proc` doesn't show the full identity uid map, if it doesn't: what
/// uid_map held, quoted, or why it couldn't be read.
#[cfg(target_os = "linux")]
pub fn identity_uid_map(proc: &Path) -> Result<(), String> {
    match read_uid_map(proc) {
        Ok(map) if is_identity_uid_map(&map) => Ok(()),
        Ok(map) => Err(format!(
            "{}/self/uid_map holds {}",
            proc.display(),
            quote_bytes(&map)
        )),
        Err(e) => Err(format!("cannot read this process's uid_map ({e})")),
    }
}

/// Whether a peer whose uid is `peer` may talk to a server running as `own`: the same
/// user only.
#[cfg(target_os = "linux")]
pub fn admits(peer: u32, own: u32) -> bool {
    peer == own
}

/// The unix listener with the check that keeps other users out: every accepted
/// connection's peer credentials (SO_PEERCRED, recorded by the kernel at the peer's
/// `connect`) are read before a byte is read or written, and a connection from any uid
/// but the server's own is closed there. Made only by [`unix_server`].
#[cfg(target_os = "linux")]
pub struct PeerChecked(tokio::net::UnixListener);

/// What the server serves for --listen-unix: the bound listener of [`bind_unix_std`],
/// registered with tokio ([`register`]) and behind the peer check ([`PeerChecked`]).
#[cfg(target_os = "linux")]
pub fn unix_server(
    listener: std::os::unix::net::UnixListener,
    file: &SocketFile,
) -> std::io::Result<PeerChecked> {
    register(listener, file).map(PeerChecked)
}

#[cfg(target_os = "linux")]
impl axum::serve::Listener for PeerChecked {
    type Io = tokio::net::UnixStream;
    type Addr = tokio::net::unix::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let own = unsafe { libc::geteuid() };
        loop {
            let (stream, addr) = axum::serve::Listener::accept(&mut self.0).await;
            match stream.peer_cred() {
                Ok(c) if admits(c.uid(), own) => return (stream, addr),
                Ok(c) => log::warn!(
                    "unix socket: refused a connection from uid {} (only uid {own} is let in)",
                    c.uid()
                ),
                Err(e) => log::warn!("unix socket: refused a connection without credentials: {e}"),
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

#[cfg(all(target_os = "linux", test))]
thread_local! {
    /// Runs on this thread just before `bind_unix` binds, once: what a race would do there.
    pub static BEFORE_BIND: std::cell::Cell<Option<Box<dyn FnOnce() + Send>>> = const { std::cell::Cell::new(None) };
    /// The next `bind_unix` on this thread fails to register its listener with tokio (as
    /// an exhausted epoll watch limit makes it), once.
    pub static REGISTRATION_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The steps of `bind_in` that fail next on this thread, each once: "bind", "stat" (the
    /// first look at the bound socket), "listen" or "return" (the `fchdir` back).
    pub static FAIL_AT: std::cell::Cell<Vec<&'static str>> = const { std::cell::Cell::new(Vec::new()) };
}

#[cfg(all(target_os = "linux", test))]
fn fail_at(step: &'static str) -> std::io::Result<()> {
    let mut steps = FAIL_AT.with(|f| f.take());
    let hit = steps
        .iter()
        .position(|s| *s == step)
        .map(|i| steps.remove(i));
    FAIL_AT.with(|f| f.set(steps));
    match hit {
        Some(_) => Err(std::io::Error::other(format!("injected: {step} failed"))),
        None => Ok(()),
    }
}

#[cfg(all(target_os = "linux", not(test)))]
fn fail_at(_step: &'static str) -> std::io::Result<()> {
    Ok(())
}

/// [`bind_unix_std`] and [`register`] for tests, which run on many threads: the bind runs
/// on a thread of its own that has unshared its working directory and umask
/// (`unshare(CLONE_FS)`), so it changes them for itself alone. The hooks set on the
/// calling thread go with it.
#[cfg(all(target_os = "linux", test))]
pub fn bind_unix(
    path: &Path,
    mode: u32,
) -> std::io::Result<(tokio::net::UnixListener, SocketFile)> {
    let path = path.to_path_buf();
    let race = BEFORE_BIND.with(|h| h.take());
    let fail = FAIL_AT.with(|f| f.take());
    let (l, file) = std::thread::spawn(move || {
        cvt(unsafe { libc::unshare(libc::CLONE_FS) })?;
        BEFORE_BIND.with(|h| h.set(race));
        FAIL_AT.with(|f| f.set(fail));
        bind_unix_std(&path, mode)
    })
    .join()
    .unwrap()?;
    let l = register(l, &file)?;
    Ok((l, file))
}

/// Removes what `bind_unix` made, each only if it is still the entry that was made (type,
/// device and inode: a freed socket's inode can come back as another file): the socket,
/// then the directory if nothing else is in it.
#[cfg(target_os = "linux")]
pub fn remove_unix(file: &SocketFile) {
    // No connection is taken from here on (a connect gets ECONNREFUSED), so the name is
    // never free while this socket still accepts.
    if let Some(l) = &file.listener {
        use std::os::fd::AsRawFd;
        unsafe { libc::shutdown(l.as_raw_fd(), libc::SHUT_RDWR) };
    }
    let at = |dir: &std::os::fd::OwnedFd, name: &std::ffi::CStr, kind, want| {
        stat_at(dir, name).is_ok_and(|st| st.st_mode & libc::S_IFMT == kind && id(&st) == want)
    };
    if let Some(socket) = file.socket_id {
        if at(&file.dir, SOCKET, libc::S_IFSOCK, socket) {
            let _ = unlink_at(&file.dir, SOCKET, 0);
        }
    }
    if at(&file.parent, &file.name, libc::S_IFDIR, file.dir_id) {
        let _ = unlink_at(&file.parent, &file.name, libc::AT_REMOVEDIR);
    }
}

macro_rules! embedded {
    ($dir:literal, $name:literal) => {
        Bytes::from_static(include_bytes!(concat!(env!("OUT_DIR"), $dir, $name)))
    };
}

/// The web client's page, plain and gzipped.
#[derive(Clone, Default)]
pub struct Page {
    plain: Bytes,
    gzip: Bytes,
}

/// The start of the hash of a script's content, which index.html names it with.
fn version(body: &[u8]) -> String {
    let hash = ring::digest::digest(&ring::digest::SHA256, body);
    crate::quic::hex(&hash.as_ref()[..8])
}

/// The web client's page, titled `title` (--title): the browser tab, and the name of
/// the app if a viewer installs it.
pub fn index_html(title: &str) -> Page {
    let mut escaped = String::with_capacity(title.len());
    for c in title.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            c => escaped.push(c),
        }
    }
    let client = format!("client.js?v={}", version(&embedded!("/web/", "client.js")));
    let worker = format!("worker.js?v={}", version(&embedded!("/web/", "worker.js")));
    let html = include_str!(concat!(env!("OUT_DIR"), "/web/index.html"))
        .replace("{{client.js}}", &client)
        .replace("{{worker.js}}", &worker)
        .replace("{{title}}", &escaped);
    let mut gzip = Vec::new();
    let mut zip = flate2::read::GzEncoder::new(html.as_bytes(), flate2::Compression::best());
    std::io::Read::read_to_end(&mut zip, &mut gzip).expect("compress the page");
    Page {
        plain: html.into(),
        gzip: gzip.into(),
    }
}

/// The page's icon (--favicon): that file's bytes and content type, or starfold's own icon.
pub fn favicon(path: Option<&str>) -> Result<(Bytes, &'static str), String> {
    let Some(path) = path else {
        return Ok((
            Bytes::from_static(include_bytes!(concat!(env!("OUT_DIR"), "/web/favicon.ico"))),
            "image/x-icon",
        ));
    };
    let ctype = match Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("ico") => "image/x-icon",
        Some("png") => "image/png",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        _ => {
            return Err(format!(
                "--favicon {path}: expected an .ico, .png, .gif, .webp or .svg file"
            ))
        }
    };
    let bytes = std::fs::read(path).map_err(|e| format!("--favicon {path}: {e}"))?;
    Ok((Bytes::from(bytes), ctype))
}

/// One of the page's files. Browsers keep it and ask on every load whether it changed: the ETag
/// is the hash of its type and content, so after an upgrade the old copy never matches. With
/// `gzip`, the file compressed, it goes out so to browsers that take it, under an ETag of its own.
fn page_file(
    headers: &HeaderMap,
    ctype: &'static str,
    plain: Bytes,
    gzip: Option<Bytes>,
) -> Response {
    let varies = gzip.is_some();
    let gzip = gzip.filter(|_| takes_gzip(headers));
    let coding = gzip
        .is_some()
        .then_some([(header::CONTENT_ENCODING, "gzip")]);
    let body = gzip.unwrap_or(plain);
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    hash.update(ctype.as_bytes());
    hash.update(&body);
    let etag = format!("\"{}\"", crate::quic::hex(hash.finish().as_ref()));
    let mut res = if crate::record::names_etag(headers, &etag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        (coding, [(header::CONTENT_TYPE, ctype)], body).into_response()
    };
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert(header::ETAG, HeaderValue::try_from(etag).unwrap());
    if varies {
        h.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    }
    res
}

/// Whether `Accept-Encoding` names gzip, and not to refuse it (`gzip;q=0`).
fn takes_gzip(headers: &HeaderMap) -> bool {
    let all = headers.get_all(header::ACCEPT_ENCODING);
    let mut codings = all
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','));
    codings.any(|c| {
        let (name, q) = c.split_once(';').unwrap_or((c, "q=1"));
        let q = q.trim().strip_prefix("q=").unwrap_or("0");
        name.trim().eq_ignore_ascii_case("gzip") && q.parse().is_ok_and(|q: f32| q > 0.0)
    })
}

async fn favicon_route(State(s): State<AppState>, headers: HeaderMap) -> Response {
    page_file(&headers, s.favicon_type, s.favicon, None)
}

async fn index(State(s): State<AppState>, headers: HeaderMap) -> Response {
    let Page { plain, gzip } = s.index;
    page_file(&headers, "text/html; charset=utf-8", plain, Some(gzip))
}

/// The font, which is compressed as it is.
async fn font(headers: HeaderMap) -> Response {
    let body = embedded!("/web/", "inter.woff2");
    page_file(&headers, "font/woff2", body, None)
}

/// One of the page's scripts. Under the name with the hash of this very content the browser keeps
/// it and never asks again. `private`, as a shared cache may ignore the query.
fn script(query: Option<&str>, headers: &HeaderMap, plain: Bytes, gzip: Bytes) -> Response {
    let named = format!("v={}", version(&plain));
    let named = query.is_some_and(|q| q.split('&').any(|p| p == named));
    let mut res = page_file(headers, "text/javascript", plain, Some(gzip));
    if named {
        let keep = HeaderValue::from_static("private, max-age=31536000, immutable");
        res.headers_mut().insert(header::CACHE_CONTROL, keep);
    }
    res
}

/// Scripts bundled from packages/web/src by build.rs.
macro_rules! bundled {
    ($name:literal) => {
        get(|RawQuery(query): RawQuery, headers: HeaderMap| async move {
            let (plain, gzip) = (embedded!("/web/", $name), embedded!("/gzip/", $name));
            script(query.as_deref(), &headers, plain, gzip)
        })
    };
}

/// dav1d-wasm (packages/web/dav1d), fetched only by workers that decode AV1 with it.
async fn dav1d_wasm(headers: HeaderMap) -> Response {
    let gzip = Some(embedded!("/gzip/", "dav1d.wasm"));
    let body = embedded!("/web/", "dav1d.wasm");
    page_file(&headers, "application/wasm", body, gzip)
}

pub fn router(state: AppState) -> Router {
    use crate::files;
    let file_routes = Router::new()
        .route("/files/list", get(files::list))
        .route("/files/download", get(files::download))
        .route("/files/upload", axum::routing::put(files::upload))
        .with_state(state.files.clone());
    use crate::record;
    let record_routes = Router::new()
        .route("/screenshot", get(record::screenshot))
        .route("/record", get(record::record))
        .route("/record/start", axum::routing::post(record::start))
        .route("/record/stop", axum::routing::post(record::stop))
        .with_state(state.recorder.clone());
    let wait_routes = Router::new()
        .route("/wait", get(crate::wait::wait))
        .with_state(state.hub.clone());
    // STARFOLD_TEST_HOOKS: POST /debug/renegotiate moves every protocol 2 viewer to a new
    // epoch (a codec switch, even to the same codec), and POST /debug/fail-h264 makes the
    // H.264 encoder fall back to the next one, for end-to-end tests.
    let debug_routes: Router = if crate::compat::is_set("STARFOLD_TEST_HOOKS") {
        Router::new()
            .route("/debug/renegotiate", axum::routing::post(renegotiate))
            .route("/debug/fail-h264", axum::routing::post(fail_h264))
            .with_state(state.hub.clone())
    } else {
        Router::new()
    };
    let read_only = state.read_only;
    Router::new()
        .route("/", get(index))
        .route("/index.html", get(index))
        .route("/client.js", bundled!("client.js"))
        .route("/worker.js", bundled!("worker.js"))
        .route("/dav1d.js", bundled!("dav1d.js"))
        .route("/dav1d.wasm", get(dav1d_wasm))
        .route("/audio.js", bundled!("audio.js"))
        .route("/mic.js", bundled!("mic.js"))
        .route("/favicon.ico", get(favicon_route))
        .route("/inter.woff2", get(font))
        .route("/healthz", get(|| async { "ok" }))
        .route("/stats", get(stats))
        .route("/ws", get(ws_handler))
        .route("/input", axum::routing::post(crate::actions::input))
        .with_state(state)
        .merge(file_routes)
        .merge(record_routes)
        .merge(wait_routes)
        .merge(debug_routes)
        // --read-only, for every route above (readonly.rs).
        .layer(axum::middleware::from_fn_with_state(
            read_only,
            crate::readonly::check,
        ))
}

async fn renegotiate(State(hub): State<Arc<Hub>>) -> Response {
    let mut n = 0;
    for c in hub.clients.lock().iter() {
        let mut r = c.route.lock();
        if r.proto == Proto::V2 && r.cohort.is_some() {
            r.detach();
            n += 1;
        }
    }
    hub.replan();
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "renegotiated": n }).to_string(),
    )
        .into_response()
}

async fn fail_h264(State(hub): State<Arc<Hub>>) -> axum::http::StatusCode {
    hub.fail_h264.store(true, Ordering::Release);
    hub.replan();
    axum::http::StatusCode::NO_CONTENT
}

/// A client's protocol and codec, for /stats.
fn route_stats(c: &Client) -> serde_json::Value {
    let r = c.route.lock();
    let protocol = match r.proto {
        Proto::Unknown => serde_json::Value::Null,
        Proto::Legacy => 1.into(),
        Proto::V2 => 2.into(),
    };
    let phase = match r.phase {
        Phase::Idle => "idle",
        Phase::Announced(_) => "announced",
        Phase::Ready => "ready",
        Phase::NoCodec => "no-codec",
    };
    serde_json::json!({
        "protocol": protocol,
        "cohort": r.cohort,
        "codec": r.choice.map(|c| c.cand.codec),
        "backend": r.choice.map(|c| c.cand.backend),
        "implementation": r.choice.and_then(|c| c.implementation),
        "epoch": r.epoch,
        "phase": phase,
        "media": c.media.lock().name(),
    })
}

async fn stats(State(s): State<AppState>) -> Response {
    let st = &s.hub.stats;
    let clients: Vec<_> = s
        .hub
        .clients
        .lock()
        .iter()
        .map(|c| {
            let (n, age) = c.backlog();
            serde_json::json!({"id": c.id, "video": c.video.load(Ordering::Relaxed), "inflight": n, "oldest_ms": age,
                "min_rtt_ms": c.min_rtt_ms.load(Ordering::Relaxed), "queue_ms": c.delay.lock().queue_ms as u64, "delivered_kbps": (c.delivered.lock().rate_bps / 1000.0) as u64,
                "stream": route_stats(c)})
        })
        .collect();
    let body = serde_json::json!({
        "captured": st.captured.load(Ordering::Relaxed),
        "encoded": st.encoded.load(Ordering::Relaxed),
        "bytes": st.bytes.load(Ordering::Relaxed),
        "encode_us_total": st.encode_us.load(Ordering::Relaxed),
        "grab_us_total": st.grab_us.load(Ordering::Relaxed),
        "convert_us_total": st.convert_us.load(Ordering::Relaxed),
        "flow_blocked": st.flow_blocked.load(Ordering::Relaxed),
        "paintovers": st.paintovers.load(Ordering::Relaxed),
        "keyframes": st.keyframes.load(Ordering::Relaxed),
        "refines": st.refines.load(Ordering::Relaxed),
        "paintover_frames": st.paintover_frames.load(Ordering::Relaxed),
        "paintover_bytes": st.paintover_bytes.load(Ordering::Relaxed),
        "target_kbps": s.hub.target_kbps.load(Ordering::Relaxed),
        "damage_events": crate::capture::DAMAGE_EVENTS.load(Ordering::Relaxed),
        "damage_wait_us_total": st.damage_wait_us.load(Ordering::Relaxed),
        "send_lat_us_total": st.send_lat_us.load(Ordering::Relaxed),
        "clients": clients,
        "cohorts": &*s.hub.cohorts.lock(),
        "encoder": crate::encoder::with_live(&s.hub.encoder.lock(), &crate::encoder::turned_off()),
        "encoders": &*s.encoders,
    });
    (
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

async fn ws_handler(ws: WebSocketUpgrade, State(s): State<AppState>) -> Response {
    if s.hub.sealed() {
        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let ws = ws.max_message_size(frame::MAX_MESSAGE);
    // Framed, a message up to the cap may come as one frame as well as in several.
    let ws = match s.framed {
        true => ws.max_frame_size(frame::MAX_MESSAGE),
        false => ws,
    };
    ws.on_upgrade(move |socket| handle_socket(socket, s))
}

/// A shutdown up to its exit: 1012 is queued for every viewer ([`Hub::begin_close`]) and
/// input from viewers and `POST /input` is ignored; then, once all of them are gone or
/// `sockets` has passed, upgrades are refused, the input thread is asked to release
/// what is held, and `release` is left for that before the caller exits. Neither the close
/// frames nor the release is confirmed.
pub async fn shut_down(hub: &Hub, sockets: Duration, release: Duration) {
    hub.begin_close();
    hub.wait_closed(tokio::time::Instant::now() + sockets).await;
    hub.seal();
    if let Some(tx) = hub.input.lock().as_ref() {
        let _ = tx.send(InputEvent::Shutdown);
    }
    tokio::time::sleep(release).await;
}

/// How long a socket the server closed waits for the peer's close frame; nothing it sends
/// meanwhile is handled.
const CLOSE_GRACE: Duration = Duration::from_secs(1);

/// Every page answers it with the time in it, which gives the round trip. One with 0 only asks for
/// an answer.
fn ping(us: u64) -> Out {
    Out::Text(format!("{{\"t\":\"ping\",\"s\":{us}}}"))
}

async fn handle_socket(socket: WebSocket, s: AppState) {
    use futures_util::{SinkExt, StreamExt};
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Out>();
    let (close_tx, mut close_rx) = oneshot::channel::<FrameError>();
    let (closed_tx, mut closed_rx) = oneshot::channel::<()>();
    let framed = s.framed;
    let client = s.hub.add_client(tx);
    let (datagram, mut datagrams) = mpsc::channel(64);
    *client.datagrams.lock() = Some(datagram);
    let mut inbox = Inbox::default();
    log::info!("client {} connected", client.id);
    #[cfg(target_os = "macos")]
    crate::mac::wake_display();
    s.hub.send_first_hello(&client);
    if let Some(c) = s.hub.cursor.lock().clone() {
        client.send(Out::Bin(c));
    }
    let viewer = Arc::downgrade(&client);
    let mut writer = tokio::spawn(async move {
        let dbg = crate::compat::is_set("STARFOLD_DEBUG_MARKER");
        let mut asked = None;
        let unanswered = |asked| {
            let due = viewer.upgrade().and_then(|c| c.answer_due());
            due.filter(|&(sent, _)| asked != Some(sent))
        };
        loop {
            let due = unanswered(asked);
            let m = tokio::select! {
                biased;
                Ok(e) = &mut close_rx => {
                    let _ = sink
                        .send(Message::Close(Some(CloseFrame {
                            code: e.close_code(),
                            reason: e.to_string().into(),
                        })))
                        .await;
                    break;
                }
                m = rx.recv() => match m {
                    Some(m) => m,
                    None => break,
                },
                _ = tokio::time::sleep_until(due.map_or_else(Instant::now, |d| d.1).into()),
                    if due.is_some() =>
                {
                    let Some((sent, _)) = unanswered(asked).filter(|d| d.1 <= Instant::now())
                    else {
                        continue;
                    };
                    asked = Some(sent);
                    crate::trace::emit(
                        || serde_json::json!({"e": "ask", "at": crate::trace::wall_ms()}),
                    );
                    ping(0)
                }
            };
            if let Out::Close(code, reason) = m {
                let _ = closed_tx.send(());
                let _ = sink
                    .send(Message::Close(Some(CloseFrame {
                        code,
                        reason: reason.into(),
                    })))
                    .await;
                break;
            }
            let t = Instant::now();
            let big = matches!(&m, Out::Bin(b) if b.len() > 2000);
            let msg = if framed {
                let f = match &m {
                    Out::Bin(b) => frame::encode_binary(b),
                    Out::Text(t) => frame::encode_text(t),
                    Out::Close(..) => continue,
                };
                match f {
                    Ok(f) => Message::Binary(f),
                    Err(e) => {
                        log::warn!("not sent: {e}");
                        continue;
                    }
                }
            } else {
                match m {
                    Out::Bin(b) => Message::Binary(b),
                    Out::Text(t) => Message::Text(t.into()),
                    Out::Close(..) => continue,
                }
            };
            if sink.send(msg).await.is_err() {
                break;
            }
            if dbg && big {
                log::info!(
                    "ws send took {} us (queued {})",
                    t.elapsed().as_micros(),
                    rx.len()
                );
            }
        }
    });
    let pinger = {
        let c = client.clone();
        let epoch = s.epoch;
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_millis(500));
            loop {
                iv.tick().await;
                c.send(ping(epoch.elapsed().as_micros() as u64));
            }
        })
    };
    let mut rtts: std::collections::VecDeque<u32> = Default::default();
    let mut refused = None;
    loop {
        let msg = tokio::select! {
            biased;
            sent = &mut closed_rx => {
                *client.media.lock() = crate::media::Slot::Closed;
                if sent.is_ok() {
                    let _ = tokio::time::timeout(CLOSE_GRACE, async {
                        while let Some(Ok(m)) = stream.next().await {
                            if matches!(m, Message::Close(_)) {
                                break;
                            }
                        }
                    })
                    .await;
                }
                break;
            }
            m = stream.next() => match m {
                Some(m) => m,
                None => break,
            },
            Some(d) = datagrams.recv() => {
                if !s.hub.closing() {
                    handle_datagram(&s, &client, &d, &mut rtts, &mut inbox);
                }
                continue;
            }
        };
        let msg = match msg {
            Ok(m) => m,
            Err(e) => {
                if framed {
                    refused = refused_by_websocket(e);
                }
                break;
            }
        };
        let msg = if framed {
            match unframe(msg) {
                Ok(m) => m,
                Err(e) => {
                    refused = Some(e);
                    break;
                }
            }
        } else {
            msg
        };
        *client.heard_at.lock() = Instant::now();
        if s.hub.closing() && !matches!(msg, Message::Close(_)) {
            continue;
        }
        if !handle_message(&s, &client, msg, &mut rtts, &mut inbox) {
            break;
        }
    }
    pinger.abort();
    *client.media.lock() = crate::media::Slot::Closed;
    if let Some(e) = refused {
        log::warn!("client {}: {e}; closing", client.id);
        let _ = close_tx.send(e);
        let _ = tokio::time::timeout(Duration::from_secs(1), &mut writer).await;
    }
    writer.abort();
    if let Some(tx) = s.hub.input.lock().as_ref() {
        let _ = tx.send(InputEvent::ReleaseAll);
    }
    if let Some(tx) = &s.mic {
        let _ = tx.send(crate::mic::MicMsg::Stop(client.id));
    }
    s.hub.remove_client(client.id);
    log::info!("client {} disconnected", client.id);
}

/// What a framed socket closes with for a message the WebSocket itself refused: one over
/// `frame::MAX_MESSAGE` however it was fragmented (1009), or a text message that isn't
/// UTF-8 (1007; a text message has no place there in any case). None: no close frame.
fn refused_by_websocket(e: axum::Error) -> Option<FrameError> {
    match e.into_inner().downcast_ref::<tungstenite::Error>()? {
        tungstenite::Error::Capacity(_) => Some(FrameError::Oversized),
        tungstenite::Error::Utf8(_) => Some(FrameError::BadUtf8),
        _ => None,
    }
}

/// A framed message (--framed) as the message plain WebSockets would have carried.
fn unframe(m: Message) -> Result<Message, FrameError> {
    match m {
        Message::Binary(b) => Ok(match frame::decode(b)? {
            frame::Payload::Binary(b) => Message::Binary(b),
            frame::Payload::Text(t) => Message::Text(t.into()),
        }),
        Message::Text(_) => Err(FrameError::Unframed),
        m => Ok(m),
    }
}

/// What a viewer sent in a QUIC datagram: copies of messages it also sends on /ws, one to a
/// line. Besides input, which has its order, only acknowledgements may come twice or late.
fn handle_datagram(
    s: &AppState,
    client: &Arc<Client>,
    d: &[u8],
    rtts: &mut std::collections::VecDeque<u32>,
    inbox: &mut Inbox,
) {
    for line in std::str::from_utf8(d).unwrap_or_default().split('\n') {
        if let Some(now) = inbox.take(line, false) {
            now.iter().for_each(|m| handle_text(s, client, m, rtts));
        } else if let Some(m @ ClientMsg::Ack { .. }) = ClientMsg::parse(line) {
            handle_json(s, client, m);
        }
    }
}

/// One message a viewer sent on /ws; false when it closes the socket.
fn handle_message(
    s: &AppState,
    client: &Arc<Client>,
    msg: Message,
    rtts: &mut std::collections::VecDeque<u32>,
    inbox: &mut Inbox,
) -> bool {
    match msg {
        Message::Text(t) => match inbox.take(t.as_str(), true) {
            Some(now) => now.iter().for_each(|m| handle_text(s, client, m, rtts)),
            None => handle_text(s, client, t.as_str(), rtts),
        },
        // --read-only decides binary messages in readonly.rs (all of them act).
        Message::Binary(b)
            if s.read_only
                && crate::readonly::binary(b.first().copied()) != crate::readonly::Kind::Watch => {}
        // 0x11: clipboard image (PNG) pasted on the client.
        Message::Binary(b) if b.first() == Some(&0x11) && b.len() > 1 => {
            if let Some(tx) = s.hub.input.lock().as_ref() {
                let _ = tx.send(InputEvent::Clipboard(crate::desktop::ClipContent::Image(
                    b[1..].to_vec(),
                )));
            }
        }
        // 0x12: microphone Opus packet, 0x13: microphone PCM (s16le mono 48 kHz).
        Message::Binary(b) if matches!(b.first(), Some(0x12 | 0x13)) && b.len() > 1 => {
            if let Some(tx) = &s.mic {
                let data = b.slice(1..);
                let _ = tx.send(if b[0] == 0x12 {
                    crate::mic::MicMsg::Opus(client.id, data)
                } else {
                    crate::mic::MicMsg::Pcm(client.id, data)
                });
            }
        }
        Message::Close(_) => return false,
        _ => {}
    }
    true
}

fn num<T: std::str::FromStr>(it: &mut std::str::Split<'_, char>) -> Option<T> {
    it.next()?.trim().parse().ok()
}

/// The display rate a client measured, if it is a sensible number.
fn set_hz(c: &Client, hz: Option<serde_json::Value>) {
    if let Some(hz) = hz.and_then(|v| v.as_f64()).filter(|h| *h >= 1.0) {
        c.hz.store(hz.round().min(1000.0) as u32, Ordering::Relaxed);
    }
}

/// Protocol 2's JSON messages; readonly.rs says which a read-only viewer may send (all
/// of them are about its own stream).
fn handle_json(s: &AppState, c: &Arc<Client>, m: ClientMsg) {
    if s.read_only && crate::readonly::json(&m) != crate::readonly::Kind::Watch {
        return;
    }
    if !matches!(m, ClientMsg::Hello { .. }) {
        c.speaks_v2();
    }
    match m {
        ClientMsg::Hello {
            v,
            offer,
            decode,
            hz,
            early,
        } if v >= crate::negotiate::PROTOCOL => {
            set_hz(c, hz);
            let gen = s.hub.offer_gen.load(Ordering::Relaxed);
            // It answers offers that have since changed; its answer to the new ones follows.
            if !Hub::answers(offer, gen) {
                if offer.is_some_and(|o| o < gen) {
                    c.speaks_v2();
                }
                return;
            }
            c.route.lock().early = early == Some(true.into());
            c.caps_hello(crate::negotiate::decode_caps(&decode), gen);
            s.hub.replan();
        }
        ClientMsg::Hello { .. } => {}
        ClientMsg::Ready { epoch } => {
            if c.codec_ready(epoch) {
                s.hub.wake();
            }
        }
        ClientMsg::Error { epoch, reason } => {
            if let Some(ch) = c.codec_error(epoch) {
                log::warn!(
                    "client {}: {:?} from {} failed ({reason}); trying the next codec",
                    c.id,
                    ch.cand.codec,
                    ch.cand.backend.name()
                );
                s.hub.replan();
            }
        }
        ClientMsg::Ack { epoch, frame } => {
            crate::trace::emit(
                || serde_json::json!({"e": "ackmsg", "c": c.id, "f": frame, "at": crate::trace::wall_ms()}),
            );
            if c.ack(Some(epoch), frame) {
                s.hub.wake();
            }
        }
        ClientMsg::Keyframe { epoch } => {
            crate::trace::emit(
                || serde_json::json!({"e": "kfmsg", "c": c.id, "at": crate::trace::wall_ms()}),
            );
            if c.request_keyframe(Some(epoch)) {
                s.hub.wake();
            }
        }
        ClientMsg::Hz { hz } => {
            set_hz(c, hz);
            s.hub.wake();
        }
        ClientMsg::Slow => {
            if !c.slow.swap(true, Ordering::Relaxed) {
                log::info!(
                    "client {}: its decoder keeps falling behind; no more than 60 fps for it",
                    c.id
                );
            }
        }
    }
}

fn handle_text(s: &AppState, c: &Arc<Client>, t: &str, rtts: &mut std::collections::VecDeque<u32>) {
    if t.starts_with('{') {
        match ClientMsg::parse(t) {
            Some(m) => handle_json(s, c, m),
            None => c.speaks_v2(),
        }
        return;
    }
    let (cmd, rest) = t.split_once(',').unwrap_or((t, ""));
    // --read-only: only what readonly.rs calls watching, right where commands are applied,
    // so a client that ignores the hello flag cannot drive the desktop; a command with no
    // decision there is dropped too.
    if s.read_only && crate::readonly::command(cmd) != Some(crate::readonly::Kind::Watch) {
        return;
    }
    let input = |ev: InputEvent| {
        if let Some(tx) = s.hub.input.lock().as_ref() {
            s.hub.note_input(&ev);
            let _ = tx.send(ev);
        }
    };
    let mut it = rest.split(',');
    match cmd {
        "a" => {
            if let Some(id) = num::<u32>(&mut it) {
                if c.ack(None, id) {
                    s.hub.wake();
                }
            }
        }
        "media" if rest == "ws" => crate::media::back_to_ws(&s.hub, c),
        "media" => {
            if !c.media_asks.allow(Instant::now()) {
                return;
            }
            c.speaks_v2();
            let v2 = c.route.lock().proto == Proto::V2;
            let offer = match (&s.media_tcp, &s.media_quic, rest) {
                (Some(tcp), _, "tcp") if v2 => tcp.offer(c),
                (_, Some(quic), "quic") if v2 => quic.offer(c),
                _ => r#"{"t":"media-offer"}"#.into(),
            };
            c.send(Out::Text(offer));
        }
        "m" => {
            if let (Some(x), Some(y)) = (num(&mut it), num(&mut it)) {
                input(InputEvent::Move { x, y });
            }
        }
        "b" => {
            if let (Some(button), Some(d)) = (num::<u8>(&mut it), num::<u8>(&mut it)) {
                input(InputEvent::Button {
                    button,
                    down: d == 1,
                });
            }
        }
        "s" => {
            if let (Some(dx), Some(dy)) = (num(&mut it), num(&mut it)) {
                input(InputEvent::Scroll { dx, dy });
            }
        }
        "sp" => {
            if let (Some(dx), Some(dy)) = (num::<f64>(&mut it), num::<f64>(&mut it)) {
                input(InputEvent::ScrollPx { dx, dy });
            }
        }
        "k" => {
            if let (Some(keysym), Some(d)) = (num::<u32>(&mut it), num::<u8>(&mut it)) {
                input(InputEvent::Key {
                    keysym,
                    down: d == 1,
                });
            }
        }
        "r" => input(InputEvent::ReleaseAll),
        "c" => input(InputEvent::Clipboard(crate::desktop::ClipContent::Text(
            rest.to_string(),
        ))),
        "v" => {
            c.set_video(rest == "1");
            s.hub.replan();
        }
        "au" => c.audio.store(rest == "1" && s.audio, Ordering::Relaxed),
        "mi" => {
            if let Some(tx) = &s.mic {
                let _ = tx.send(if rest == "1" {
                    crate::mic::MicMsg::Start(c.id)
                } else {
                    crate::mic::MicMsg::Stop(c.id)
                });
            }
        }
        // sz,w,h: the desktop size this client's window wants (dynamic resolution).
        // The latest request wins; the video thread clamps it and applies it.
        "sz" if s.resize => {
            if let (Some(w), Some(h), Some(max)) = (
                num::<u32>(&mut it),
                num::<u32>(&mut it),
                *s.hub.resize_max.lock(),
            ) {
                *s.hub.resize_req.lock() = Some(crate::screen::fit(w, h, max));
                s.hub.wake();
            }
        }
        "kf" => {
            if c.request_keyframe(None) {
                s.hub.wake();
            }
        }
        "po" => {
            if let Some(sent) = num::<u64>(&mut it).filter(|&us| us > 0) {
                let now = s.epoch.elapsed().as_micros() as u64;
                let rtt = (now.saturating_sub(sent) / 1000) as u32;
                rtts.push_back(rtt.max(1));
                if rtts.len() > 20 {
                    rtts.pop_front();
                }
                c.min_rtt_ms
                    .store(*rtts.iter().min().unwrap(), Ordering::Relaxed);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::HelloStep;

    /// A client as `handle_socket` registers one, and the generations of the hellos queued
    /// to it, in order.
    fn connected(hub: &Hub) -> (Arc<Client>, mpsc::UnboundedReceiver<Out>) {
        let (tx, rx) = mpsc::unbounded_channel::<Out>();
        (hub.add_client(tx), rx)
    }

    fn hello_gens(rx: &mut mpsc::UnboundedReceiver<Out>) -> Vec<u64> {
        let mut v = Vec::new();
        while let Ok(m) = rx.try_recv() {
            if let Out::Text(t) = m {
                let j: serde_json::Value = serde_json::from_str(&t).unwrap();
                if j["t"] == "hello" {
                    v.push(j["offer"].as_u64().unwrap());
                }
            }
        }
        v
    }

    /// What the video thread does for a new screen size: a new offer generation, then a
    /// hello at it to every connected client.
    fn new_size(hub: &Hub) {
        hub.next_offer_gen();
        hub.restart_clients();
    }

    /// A new size between a client's registration and its first hello's enqueue: its
    /// queue still ends on the newest generation, and only that one's answer is taken.
    #[test]
    fn a_new_size_while_a_viewer_connects_ends_its_queue_on_the_newest_hello() {
        let hub = Hub::new();
        let (c, mut rx) = connected(&hub);
        hub.send_first_hello_with(&c, |s| {
            if s == HelloStep::Built(0) {
                new_size(&hub);
            }
        });
        let gens = hello_gens(&mut rx);
        assert_eq!(gens, vec![1, 0, 1], "restart hello, ours at 0, ours at 1");
        let now = hub.offer_gen.load(Ordering::SeqCst);
        assert_eq!(gens.last(), Some(&now));
        assert!(Hub::answers(gens.last().copied(), now));
        assert!(
            !Hub::answers(Some(0), now),
            "an answer to the stale hello is refused"
        );
    }

    /// Two new sizes between a check and the next enqueue: the loop checks again after
    /// every enqueue, so the queue still ends on the newest.
    #[test]
    fn two_new_sizes_between_a_check_and_the_next_hello_still_end_on_the_newest() {
        let hub = Hub::new();
        let (c, mut rx) = connected(&hub);
        hub.send_first_hello_with(&c, |s| match s {
            HelloStep::Built(0) => new_size(&hub),
            HelloStep::Built(1) => {
                new_size(&hub);
                new_size(&hub);
            }
            _ => {}
        });
        let gens = hello_gens(&mut rx);
        assert_eq!(gens, vec![1, 0, 2, 3, 1, 3]);
        let now = hub.offer_gen.load(Ordering::SeqCst);
        assert_eq!((now, gens.last()), (3, Some(&3)));
        assert!(Hub::answers(Some(3), now));
    }

    /// No new size meanwhile: exactly one hello.
    #[test]
    fn a_viewer_that_connects_gets_one_hello_when_nothing_changes() {
        let hub = Hub::new();
        let (c, mut rx) = connected(&hub);
        let mut steps = Vec::new();
        hub.send_first_hello_with(&c, |s| steps.push(s));
        assert_eq!(steps, vec![HelloStep::Built(0), HelloStep::Sent(0)]);
        assert_eq!(hello_gens(&mut rx), vec![0]);
        hub.send_first_hello(&c);
        assert_eq!(
            hello_gens(&mut rx),
            vec![0],
            "the plain entry point: one hello"
        );
    }

    #[tokio::test]
    async fn dav1d_wasm_is_served_as_wasm() {
        let r = dav1d_wasm(HeaderMap::new()).await;
        assert_eq!(r.headers()[header::CONTENT_TYPE], "application/wasm");
        let body = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..4], b"\0asm");
    }

    /// Every command the web client sends (web/src/protocol.ts), with arguments.
    const ALL: &[&str] = &[
        "a,1",
        "m,10,20",
        "b,1,1",
        "b,1,0",
        "s,0,1",
        "sp,0.0,12.0",
        "k,65,1",
        "k,65,0",
        "r",
        "c,text",
        "v,1",
        "au,1",
        "mi,1",
        "sz,640,480",
        "kf",
        "po,1",
    ];

    fn app(
        hub: &Arc<Hub>,
        read_only: bool,
        mic: Option<std::sync::mpsc::Sender<crate::mic::MicMsg>>,
    ) -> AppState {
        AppState {
            hub: hub.clone(),
            audio: true,
            epoch: Instant::now(),
            files: Arc::new(crate::files::Files {
                root: None,
                upload: false,
                download: false,
                default_dir: String::new(),
                max_upload_bytes: 0,
            }),
            mic,
            resize: true,
            read_only,
            recorder: crate::record::Recorder::new(
                hub.clone(),
                Duration::from_secs(1),
                true,
                crate::record::default_dir(),
            ),
            index: Page::default(),
            favicon: Bytes::new(),
            favicon_type: "image/x-icon",
            encoders: Default::default(),
            framed: false,
            media_tcp: None,
            media_quic: None,
        }
    }

    /// How [`drive`]'s messages come: on /ws, plain or numbered, or numbered in datagrams.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Way {
        Plain,
        Numbered,
        Datagram,
    }

    /// Sends every command and, on /ws, a clipboard image and two microphone packets, to a
    /// server that has input, a microphone and resizing wired up, and returns (input events,
    /// microphone messages, a resize was asked for).
    fn drive(read_only: bool, way: Way) -> (usize, usize, bool) {
        let hub = Hub::new();
        hub.width.store(1280, Ordering::Relaxed);
        hub.height.store(800, Ordering::Relaxed);
        *hub.resize_max.lock() = Some((2560, 1600));
        let (input_tx, input_rx) = std::sync::mpsc::channel();
        *hub.input.lock() = Some(input_tx);
        let (mic_tx, mic_rx) = std::sync::mpsc::channel();
        let s = app(&hub, read_only, Some(mic_tx));
        let (tx, _rx) = mpsc::unbounded_channel();
        let client = hub.add_client(tx);
        let mut rtts = Default::default();
        let binary = [&[0x11u8, 0x89, b'P'][..], &[0x12, 1, 2], &[0x13, 1, 2]];
        let mut inbox = Inbox::default();
        let mut texts: Vec<String> = ALL.iter().map(|c| c.to_string()).collect();
        if way != Way::Plain {
            for (i, t) in texts.iter_mut().enumerate() {
                *t = format!("n,{},{t}", i + 1);
            }
            texts.push("mv,1,1,10,20".into());
        }
        if way == Way::Datagram {
            for t in &texts {
                handle_datagram(&s, &client, t.as_bytes(), &mut rtts, &mut inbox);
            }
        } else {
            let texts = texts.into_iter().map(|t| Message::Text(t.into()));
            let binary = binary.map(|b| Message::Binary(Bytes::copy_from_slice(b)));
            for m in texts.chain(binary) {
                assert!(handle_message(&s, &client, m, &mut rtts, &mut inbox));
            }
        }
        let resized = hub.resize_req.lock().is_some();
        (
            input_rx.try_iter().count(),
            mic_rx.try_iter().count(),
            resized,
        )
    }

    mod resize {
        use super::*;
        use crate::video::resize_due;

        const OLD: (u32, u32) = (1280, 800);
        const NEW: (u32, u32) = (1600, 900);

        fn publish(hub: &Hub, (w, h): (u32, u32)) {
            hub.width.store(w, Ordering::Relaxed);
            hub.height.store(h, Ordering::Relaxed);
        }

        fn viewers() -> (AppState, Arc<Client>, Arc<Client>) {
            let hub = Hub::new();
            publish(&hub, OLD);
            (app(&hub, false, None), connected(&hub).0, connected(&hub).0)
        }

        // without a display's list of modes, macOS and Windows use the maximum
        fn ask(s: &AppState, c: &Arc<Client>, (w, h): (u32, u32)) {
            *s.hub.resize_max.lock() = Some((w, h));
            handle_text(s, c, &format!("sz,{w},{h}"), &mut Default::default());
        }

        #[test]
        fn a_request_for_the_old_size_during_a_restart_is_kept() {
            let (s, a, b) = viewers();
            ask(&s, &a, NEW);
            assert_eq!(s.hub.resize_req.lock().take(), Some(NEW));
            ask(&s, &b, OLD);
            publish(&s.hub, NEW);
            assert!(resize_due(&s.hub));
            assert_eq!(s.hub.resize_req.lock().take(), Some(OLD));
        }

        #[test]
        fn the_latest_request_counts_and_a_cancelled_one_restarts_nothing() {
            let (s, a, b) = viewers();
            ask(&s, &a, NEW);
            assert!(resize_due(&s.hub));
            ask(&s, &b, OLD);
            assert!(!resize_due(&s.hub));
        }

        #[test]
        fn a_request_that_is_met_does_not_come_back() {
            let (s, a, _) = viewers();
            ask(&s, &a, NEW);
            publish(&s.hub, NEW);
            assert!(!resize_due(&s.hub));
            publish(&s.hub, OLD);
            assert!(!resize_due(&s.hub));
        }

        #[test]
        fn a_request_outlives_the_viewer_that_made_it() {
            let (s, a, _) = viewers();
            ask(&s, &a, NEW);
            s.hub.remove_client(a.id);
            assert!(resize_due(&s.hub));
        }
    }

    #[test]
    fn only_keys_count_as_typing() {
        let hub = Hub::new();
        hub.width.store(1280, Ordering::Relaxed);
        hub.height.store(800, Ordering::Relaxed);
        let (input_tx, _input_rx) = std::sync::mpsc::channel();
        *hub.input.lock() = Some(input_tx);
        let s = app(&hub, false, None);
        let (tx, _rx) = mpsc::unbounded_channel();
        let client = hub.add_client(tx);
        let mut rtts = Default::default();
        for c in ["m,10,20", "b,1,1", "b,1,0", "s,0,1", "sp,0.0,12.0"] {
            handle_text(&s, &client, c, &mut rtts);
        }
        assert!(hub.input_at.lock().is_some(), "pointer input went unnoted");
        assert!(
            hub.key_at.lock().is_none(),
            "pointer input counted as typing"
        );
        handle_text(&s, &client, "k,65,1", &mut rtts);
        assert!(hub.key_at.lock().is_some(), "a key went unnoted");
    }

    #[test]
    fn read_only_viewers_cannot_act_on_the_desktop() {
        for way in [Way::Plain, Way::Numbered, Way::Datagram] {
            let (input, mic, resized) = drive(true, way);
            assert_eq!(input, 0, "{way:?}: input events from a read-only viewer");
            assert_eq!(mic, 0, "{way:?}: microphone messages from one");
            assert!(!resized, "{way:?}: a read-only viewer resized the desktop");
        }
    }

    #[test]
    fn other_viewers_still_can() {
        // The same commands do reach the desktop without --read-only, so the test above
        // checks the guard rather than an unwired server.
        let (input, mic, resized) = drive(false, Way::Plain);
        assert!(input >= 10, "{input} input events");
        assert_eq!(mic, 3, "the mi command and two binary packets");
        assert!(resized);
        assert_eq!(drive(false, Way::Numbered), (input + 1, 3, true));
        assert_eq!(drive(false, Way::Datagram), (input, 1, true), "no binary");
    }

    #[test]
    fn a_datagram_brings_acknowledgements_and_nothing_else_without_a_number() {
        let hub = Hub::new();
        let (input_tx, input_rx) = std::sync::mpsc::channel();
        *hub.input.lock() = Some(input_tx);
        let s = app(&hub, false, None);
        let (tx, _rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        {
            let mut r = c.route.lock();
            (r.proto, r.cohort, r.epoch, r.phase) = (Proto::V2, Some(1), 3, Phase::Ready);
        }
        for id in [1, 2] {
            c.inflight.lock().push_back(crate::hub::Inflight {
                id,
                sent: Instant::now(),
                bytes: 1,
                held: false,
                pass: false,
                sharpens: false,
            });
        }
        let ack = r#"{"t":"ack","epoch":3,"frame":1}"#;
        let d = format!("k,97,1\n{ack}\nv,1\n{{\"t\":\"slow\"}}");
        for d in [d.as_bytes(), b"\xff"] {
            handle_datagram(&s, &c, d, &mut Default::default(), &mut Inbox::default());
        }
        assert_eq!(c.inflight.lock().len(), 1);
        assert_eq!(input_rx.try_iter().count(), 0);
        assert!(!c.video.load(Ordering::Relaxed) && !c.slow.load(Ordering::Relaxed));
    }

    #[test]
    fn the_answer_to_a_ping_without_the_time_is_no_round_trip() {
        let hub = Hub::new();
        let s = app(&hub, false, None);
        let (tx, _rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        let mut rtts = std::collections::VecDeque::new();
        for (m, n) in [("po,0", 0), ("po,1", 1)] {
            let m = Message::Text(m.into());
            handle_message(&s, &c, m, &mut rtts, &mut Inbox::default());
            assert_eq!(rtts.len(), n);
        }
    }

    #[test]
    fn the_hello_says_the_display_rate_and_slow_takes_it_back() {
        let hub = Hub::new();
        let s = app(&hub, true, None);
        let mut rtts = Default::default();
        let (tx, _rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        assert_eq!(c.display_hz(), None);
        let hello = |hz: &str| format!(r#"{{"t":"hello","v":2,"offer":0,"decode":[],"hz":{hz}}}"#);
        handle_text(&s, &c, &hello("119.88"), &mut rtts);
        assert_eq!(c.display_hz(), Some(120));
        handle_text(&s, &c, &hello("-5"), &mut rtts);
        assert_eq!(c.display_hz(), Some(120), "nonsense is ignored");
        let (tx, _rx) = mpsc::unbounded_channel();
        let odd = hub.add_client(tx);
        for hz in [r#""120""#, "null", "{}"] {
            odd.route.lock().proto = Proto::Unknown;
            handle_text(&s, &odd, &hello(hz), &mut rtts);
            assert_eq!(odd.route.lock().proto, Proto::V2, "the hello stands: {hz}");
            assert_eq!(odd.display_hz(), None, "{hz}");
        }
        handle_text(&s, &odd, r#"{"t":"hz","hz":143.9}"#, &mut rtts);
        assert_eq!(odd.display_hz(), Some(144), "measured after the hello");
        handle_text(&s, &c, r#"{"t":"slow"}"#, &mut rtts);
        assert_eq!(c.display_hz(), None);
    }

    #[test]
    fn the_hello_says_whether_early_pictures_are_kept() {
        let hub = Hub::new();
        let s = app(&hub, true, None);
        for (early, kept) in [
            ("", false),
            (r#","early":true"#, true),
            (r#","early":"yes""#, false),
        ] {
            let (tx, _rx) = mpsc::unbounded_channel();
            let c = hub.add_client(tx);
            let hello = format!(r#"{{"t":"hello","v":2,"offer":0,"decode":[]{early}}}"#);
            handle_text(&s, &c, &hello, &mut Default::default());
            let r = c.route.lock();
            assert_eq!((r.proto, r.early), (Proto::V2, kept), "{hello}");
        }
    }

    /// A protocol 2 message the server drops (an answer to offers that have since changed,
    /// JSON it cannot read, or a message for an epoch it has not announced) still tells
    /// protocol 2: a `v,1` after it does not make the
    /// viewer protocol 1, and it is not negotiated before it answers the offers in force.
    #[test]
    fn a_dropped_protocol_2_message_then_v1_is_not_protocol_1() {
        let hub = Hub::new();
        let s = app(&hub, false, None);
        let mut rtts = Default::default();
        hub.next_offer_gen();
        for first in [
            r#"{"t":"hello","v":2,"offer":0,"decode":[]}"#,
            r#"{"t":"hello","v":2,"offer":"0","decode":[]}"#,
            r#"{"t":"later"}"#,
            "{",
            r#"{"t":"codec-ready","epoch":1}"#,
            r#"{"t":"codec-error","epoch":1,"reason":"x"}"#,
            r#"{"t":"ack","epoch":1,"frame":1}"#,
            r#"{"t":"keyframe","epoch":1}"#,
            r#"{"t":"hz","hz":60}"#,
            r#"{"t":"slow"}"#,
        ] {
            let (tx, _rx) = mpsc::unbounded_channel();
            let c = hub.add_client(tx);
            handle_text(&s, &c, first, &mut rtts);
            handle_text(&s, &c, "v,1", &mut rtts);
            let r = c.route.lock();
            assert_eq!((r.proto, r.caps_gen), (Proto::V2, None), "{first}");
            drop(r);
            assert!(c.video.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn protocol_is_told_by_the_first_message() {
        let hub = Hub::new();
        let s = app(&hub, true, None);
        let mut rtts = Default::default();
        let (tx, _rx) = mpsc::unbounded_channel();
        let old = hub.add_client(tx);
        handle_text(&s, &old, "v,1", &mut rtts);
        assert_eq!(old.route.lock().proto, Proto::Legacy);
        // Read-only viewers negotiate too: every protocol 2 message is about watching.
        let (tx, _rx) = mpsc::unbounded_channel();
        let new = hub.add_client(tx);
        let caps = r#"{"t":"hello","v":2,"offer":0,"decode":[{"codec":"avc1.42c01f","codedWidth":640,"codedHeight":480,"implementation":"webcodecs"}]}"#;
        handle_text(&s, &new, caps, &mut rtts);
        handle_text(&s, &new, "v,1", &mut rtts);
        let r = new.route.lock();
        assert_eq!(r.proto, Proto::V2);
        assert_eq!(r.caps.len(), 1);
        drop(r);
        assert!(new.video.load(Ordering::Relaxed));
        // An answer to an offer generation not yet made is ignored.
        let (tx, _rx) = mpsc::unbounded_channel();
        let ahead = hub.add_client(tx);
        handle_text(
            &s,
            &ahead,
            &caps.replace("\"offer\":0", "\"offer\":9"),
            &mut rtts,
        );
        assert_eq!(ahead.route.lock().proto, Proto::Unknown);
        // A v2 ack is ignored from a protocol 1 viewer, and `a,` from a protocol 2 one.
        old.inflight.lock().push_back(crate::hub::Inflight {
            id: 1,
            sent: Instant::now(),
            bytes: 1,
            held: false,
            pass: false,
            sharpens: false,
        });
        handle_text(&s, &old, r#"{"t":"ack","epoch":0,"frame":1}"#, &mut rtts);
        assert_eq!(old.inflight.lock().len(), 1);
        handle_text(&s, &old, "a,1", &mut rtts);
        assert_eq!(old.inflight.lock().len(), 0);
        new.inflight.lock().push_back(crate::hub::Inflight {
            id: 1,
            sent: Instant::now(),
            bytes: 1,
            held: false,
            pass: false,
            sharpens: false,
        });
        handle_text(&s, &new, "a,1", &mut rtts);
        assert_eq!(new.inflight.lock().len(), 1);
    }

    #[test]
    fn favicon_uses_file_extension_for_content_type() {
        let (bytes, content_type) = favicon(None).unwrap();
        assert_eq!(content_type, "image/x-icon");
        assert!(!bytes.is_empty());

        let dir = std::env::temp_dir().join(format!("starfold-favicon-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("icon.PNG");
        std::fs::write(&png, b"\\x89PNG").unwrap();
        let (bytes, content_type) = favicon(Some(png.to_str().unwrap())).unwrap();
        assert_eq!(content_type, "image/png");
        assert_eq!(&bytes[..], b"\\x89PNG");
        assert!(favicon(Some(dir.join("icon.txt").to_str().unwrap())).is_err());
        assert!(favicon(Some(dir.join("missing.ico").to_str().unwrap())).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    mod close {
        use super::*;
        use futures_util::{SinkExt, StreamExt};
        use std::future::IntoFuture;
        use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
        use tokio_tungstenite::tungstenite::Message as Ws;
        use tokio_tungstenite::WebSocketStream;

        pub(super) fn wired() -> (Arc<Hub>, std::sync::mpsc::Receiver<InputEvent>) {
            let hub = Hub::new();
            hub.width.store(1280, Ordering::Relaxed);
            hub.height.store(800, Ordering::Relaxed);
            let (tx, rx) = std::sync::mpsc::channel();
            *hub.input.lock() = Some(tx);
            (hub, rx)
        }

        pub(super) async fn raw<S: AsyncRead + AsyncWrite + Unpin>(
            ws: &mut WebSocketStream<S>,
        ) -> Ws {
            tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .expect("nothing within 5 s")
                .expect("the server hung up")
                .expect("a WebSocket error")
        }

        pub(super) async fn gone(hub: &Hub) {
            for _ in 0..500 {
                if hub.clients.lock().is_empty() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("the client was never removed");
        }

        /// A protocol 1 viewer on a server that streams only AV1, with its hello read.
        async fn legacy_viewer() -> (
            Arc<Hub>,
            std::sync::mpsc::Receiver<InputEvent>,
            WebSocketStream<tokio::net::TcpStream>,
            Arc<std::sync::atomic::AtomicBool>,
            std::thread::JoinHandle<()>,
            tokio::task::JoinHandle<std::io::Result<()>>,
        ) {
            let (hub, input) = wired();
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let engine = crate::video::tests::av1_only_engine(hub.clone(), stop.clone());
            let (mut ws, server) = viewer(&hub).await;
            let Ws::Text(hello) = raw(&mut ws).await else {
                panic!("the hello is a text message");
            };
            assert_eq!(hello.as_str(), hub.hello());
            ws.send(Ws::Text("v,1".into())).await.unwrap();
            (hub, input, ws, stop, engine, server)
        }

        async fn viewer(
            hub: &Arc<Hub>,
        ) -> (
            WebSocketStream<tokio::net::TcpStream>,
            tokio::task::JoinHandle<std::io::Result<()>>,
        ) {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = l.local_addr().unwrap().port();
            let server = tokio::spawn(axum::serve(l, router(app(hub, false, None))).into_future());
            let sock = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            let (ws, _) =
                tokio_tungstenite::client_async(format!("ws://127.0.0.1:{port}/ws"), sock)
                    .await
                    .unwrap();
            (ws, server)
        }

        /// The next JSON message whose `t` is `t`, skipping everything else; a close
        /// before it fails the test with its code and reason.
        async fn json_of(
            ws: &mut WebSocketStream<tokio::net::TcpStream>,
            t: &str,
        ) -> serde_json::Value {
            loop {
                match raw(ws).await {
                    Ws::Text(m) => {
                        let j: serde_json::Value = serde_json::from_str(m.as_str()).unwrap();
                        if j["t"] == t {
                            return j;
                        }
                    }
                    Ws::Close(c) => panic!("closed before a {t:?} message: {c:?}"),
                    _ => {}
                }
            }
        }

        /// Everything queued to `c` so far reaches the viewer: a marker is queued behind
        /// it and read back, failing the test on a close before it. The `t` of each JSON
        /// message before the marker, in order.
        async fn flushed(
            c: &Client,
            ws: &mut WebSocketStream<tokio::net::TcpStream>,
        ) -> Vec<String> {
            c.send(Out::Text(r#"{"t":"marker"}"#.into()));
            let mut seen = Vec::new();
            loop {
                match raw(ws).await {
                    Ws::Text(m) => {
                        let j: serde_json::Value = serde_json::from_str(m.as_str()).unwrap();
                        if j["t"] == "marker" {
                            return seen;
                        }
                        seen.push(j["t"].as_str().unwrap_or_default().to_string());
                    }
                    Ws::Close(c) => panic!("closed before the marker: {c:?}"),
                    _ => {}
                }
            }
        }

        /// Waits, without sleeping, until the server has handled what the viewer sent:
        /// `done` reads the state that the last message sets.
        async fn handled(done: impl Fn() -> bool) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !done() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the server never handled the message");
        }

        /// A protocol 2 viewer's answer to a hello: every stripe of every offer decodes.
        fn answer(hello: &serde_json::Value) -> String {
            let decode: Vec<serde_json::Value> = hello["videoOffers"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|o| o["stripes"].as_array().unwrap().iter())
                .map(|s| {
                    let mut c = s["config"].clone();
                    c["implementation"] = "webcodecs".into();
                    c
                })
                .collect();
            serde_json::json!({"t": "hello", "v": 2, "offer": hello["offer"], "decode": decode})
                .to_string()
        }

        /// A protocol 2 viewer connected to a server whose stream has not started, with
        /// the stream started after its empty hello at generation 0 was read: the hello at
        /// the new generation is queued to it, unanswered.
        async fn viewer_at_startup() -> (
            Arc<Hub>,
            crate::video::tests::Av1Engine,
            Arc<Client>,
            WebSocketStream<tokio::net::TcpStream>,
            tokio::task::JoinHandle<std::io::Result<()>>,
            serde_json::Value,
        ) {
            let (hub, _input) = wired();
            let (mut ws, server) = viewer(&hub).await;
            let first = json_of(&mut ws, "hello").await;
            assert_eq!(first["offer"], 0);
            assert_eq!(first["videoOffers"], serde_json::json!([]));
            let c = hub.clients.lock()[0].clone();
            let eng = crate::video::tests::Av1Engine::new(&hub);
            assert!(hub.offer_gen.load(Ordering::SeqCst) > 0);
            (hub, eng, c, ws, server, first)
        }

        /// A viewer that connects as the stream starts answers the empty hello of
        /// generation 0 and turns its video on, both reaching the server after the first
        /// offers moved the generation on. It is still a protocol 2 viewer: not closed with
        /// 4406, and its answer to the hello at the new generation gets it the AV1 stream.
        #[tokio::test]
        async fn a_viewer_whose_first_answer_crosses_the_first_offer_still_gets_av1() {
            let (hub, mut eng, c, mut ws, server, first) = viewer_at_startup().await;
            ws.send(Ws::Text(answer(&first).into())).await.unwrap();
            ws.send(Ws::Text("v,1".into())).await.unwrap();
            handled(|| c.video.load(Ordering::Relaxed)).await;
            eng.replan();
            let offered = json_of(&mut ws, "hello").await;
            flushed(&c, &mut ws).await;
            assert_eq!(offered["offer"], hub.offer_gen.load(Ordering::SeqCst));
            assert_eq!(offered["videoOffers"][0]["codec"], "av1");
            ws.send(Ws::Text(answer(&offered).into())).await.unwrap();
            handled(|| !c.route.lock().caps.is_empty()).await;
            eng.replan();
            let codec = json_of(&mut ws, "codec").await;
            assert_eq!(codec["codec"], "av1", "{codec}");
            ws.close(None).await.unwrap();
            gone(&hub).await;
            server.abort();
        }

        /// The same viewer that never answers the hello at the new generation: no encoder
        /// is planned for it and nothing closes it, and each new generation offers again;
        /// its answer to the one in force gets it the AV1 stream.
        #[tokio::test]
        async fn a_viewer_that_never_answers_the_offers_in_force_is_offered_each_new_generation() {
            let (hub, mut eng, c, mut ws, server, first) = viewer_at_startup().await;
            ws.send(Ws::Text(answer(&first).into())).await.unwrap();
            ws.send(Ws::Text("v,1".into())).await.unwrap();
            handled(|| c.video.load(Ordering::Relaxed)).await;
            for _ in 0..3 {
                eng.replan();
            }
            let seen = flushed(&c, &mut ws).await;
            assert!(seen.contains(&"hello".to_string()), "{seen:?}");
            assert!(!seen.contains(&"codec".to_string()), "{seen:?}");
            {
                let r = c.route.lock();
                assert_eq!((r.proto, r.caps_gen, r.cohort), (Proto::V2, None, None));
            }
            hub.next_offer_gen();
            hub.restart_clients();
            let gen = hub.offer_gen.load(Ordering::SeqCst);
            let again = json_of(&mut ws, "hello").await;
            assert_eq!(again["offer"], gen);
            ws.send(Ws::Text(answer(&again).into())).await.unwrap();
            handled(|| c.route.lock().caps_gen == Some(gen)).await;
            eng.replan();
            let codec = json_of(&mut ws, "codec").await;
            assert_eq!(codec["codec"], "av1", "{codec}");
            ws.close(None).await.unwrap();
            gone(&hub).await;
            server.abort();
        }

        async fn close_frame(
            ws: &mut WebSocketStream<tokio::net::TcpStream>,
        ) -> tokio_tungstenite::tungstenite::protocol::CloseFrame {
            loop {
                match raw(ws).await {
                    Ws::Close(c) => break c.expect("a close frame with a code"),
                    Ws::Binary(b) => panic!("protocol 1 got {} bytes of video", b.len()),
                    _ => {}
                }
            }
        }

        /// Whether the next close is 1012 "server restarting"; a viewer that gets none within
        /// 5 s (pings keep coming) fails the test.
        async fn restart_close(ws: &mut WebSocketStream<tokio::net::TcpStream>) -> bool {
            let close = tokio::time::timeout(Duration::from_secs(5), close_frame(ws))
                .await
                .expect("no close within 5 s");
            (u16::from(close.code), close.reason.as_str()) == (1012, "server restarting")
        }

        fn shut_down_task(hub: &Arc<Hub>, sockets: Duration) -> tokio::task::JoinHandle<Duration> {
            let hub = hub.clone();
            let t = Instant::now();
            tokio::spawn(async move {
                shut_down(&hub, sockets, Duration::ZERO).await;
                t.elapsed()
            })
        }

        #[cfg(target_os = "macos")]
        #[tokio::test]
        async fn connecting_wakes_the_display_before_the_first_hello() {
            let (hub, _input) = wired();
            crate::mac::WAKE_REQUESTED.set(false);
            let (mut ws, server) = viewer(&hub).await;
            assert!(matches!(raw(&mut ws).await, Ws::Text(_)));
            assert!(crate::mac::WAKE_REQUESTED.get());
            ws.close(None).await.unwrap();
            gone(&hub).await;
            server.abort();
        }

        #[tokio::test]
        async fn a_viewer_connected_at_shutdown_reads_1012_before_input_is_released() {
            let (hub, input) = wired();
            let (mut ws, server) = viewer(&hub).await;
            let Ws::Text(_) = raw(&mut ws).await else {
                panic!("the hello is a text message");
            };
            let shutdown = shut_down_task(&hub, Duration::from_secs(5));
            assert!(restart_close(&mut ws).await, "not 1012");
            assert!(
                !input.try_iter().any(|e| matches!(e, InputEvent::Shutdown)),
                "input released while a viewer was still on"
            );
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(Ok(_)) = ws.next().await {}
            })
            .await
            .expect("the socket never closed");
            let took = tokio::time::timeout(Duration::from_secs(10), shutdown)
                .await
                .expect("the shutdown never returned")
                .unwrap();
            assert!(
                took < Duration::from_secs(1),
                "waited {took:?} for a viewer that answered the close"
            );
            assert!(input.try_iter().any(|e| matches!(e, InputEvent::Shutdown)));
            assert!(hub.sealed());
            server.abort();
        }

        #[tokio::test]
        async fn with_no_viewer_a_shutdown_takes_only_the_release() {
            let (hub, input) = wired();
            let release = Duration::from_millis(200);
            let t = Instant::now();
            tokio::time::timeout(
                Duration::from_secs(10),
                shut_down(&hub, Duration::from_secs(5), release),
            )
            .await
            .expect("the shutdown never returned");
            let took = t.elapsed();
            assert!(
                took >= release && took < release + Duration::from_millis(300),
                "took {took:?} with nobody to close"
            );
            assert!(input.try_iter().any(|e| matches!(e, InputEvent::Shutdown)));
            assert!(hub.sealed());
        }

        #[tokio::test]
        async fn a_viewer_that_joins_during_shutdown_is_closed_with_1012_then_refused() {
            let (hub, _input) = wired();
            hub.begin_close();
            let (mut ws, server) = viewer(&hub).await;
            assert!(restart_close(&mut ws).await, "not 1012");
            hub.seal();
            let port = {
                let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = l.local_addr().unwrap().port();
                tokio::spawn(axum::serve(l, router(app(&hub, false, None))).into_future());
                port
            };
            let sock = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            match tokio_tungstenite::client_async(format!("ws://127.0.0.1:{port}/ws"), sock).await {
                Err(tokio_tungstenite::tungstenite::Error::Http(r)) => {
                    assert_eq!(r.status(), 503)
                }
                r => panic!("a sealed server took the upgrade: {:?}", r.map(|_| ())),
            }
            server.abort();
        }

        #[tokio::test]
        async fn a_peer_that_never_reads_holds_up_shutdown_for_the_bound_at_most() {
            let (hub, input) = wired();
            let (mut ws, server) = viewer(&hub).await;
            let mut joined = None;
            for _ in 0..500 {
                joined = hub.clients.lock().first().cloned();
                if joined.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let c = joined.expect("the viewer never joined");
            let mb = Bytes::from(vec![0u8; 1 << 20]);
            for _ in 0..64 {
                c.send(Out::Bin(mb.clone()));
            }
            let bound = Duration::from_millis(300);
            let shutdown = shut_down_task(&hub, bound);
            while !hub.closing() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            ws.send(Ws::Text("k,65,1".into())).await.unwrap();
            let took = tokio::time::timeout(bound + Duration::from_secs(2), shutdown)
                .await
                .expect("a peer that never reads held the shutdown up past the bound")
                .unwrap();
            assert!(
                took >= bound && took < bound + Duration::from_secs(2),
                "returned after {took:?}"
            );
            assert_eq!(
                hub.clients.lock().len(),
                1,
                "the bound, not the peer, ended the wait"
            );
            let events: Vec<_> = input.try_iter().collect();
            assert!(
                !events.iter().any(|e| matches!(e, InputEvent::Key { .. })),
                "a closing viewer's key reached the desktop"
            );
            assert!(events.iter().any(|e| matches!(e, InputEvent::Shutdown)));
            drop(ws);
            server.abort();
        }

        #[tokio::test]
        async fn a_protocol_1_viewer_of_an_av1_server_is_closed_with_4406() {
            let (hub, _input, mut ws, stop, engine, server) = legacy_viewer().await;
            let close = close_frame(&mut ws).await;
            assert_eq!(
                (u16::from(close.code), close.reason.as_str()),
                (
                    crate::negotiate::NO_H264_CLOSE,
                    crate::negotiate::NO_H264_REASON
                )
            );
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(Ok(_)) = ws.next().await {}
            })
            .await
            .expect("the socket never closed");
            gone(&hub).await;
            stop.store(true, std::sync::atomic::Ordering::Release);
            engine.join().unwrap();
            server.abort();
        }

        #[tokio::test]
        async fn a_peer_that_ignores_the_close_is_dropped_and_its_input_ignored() {
            let (hub, input, mut ws, stop, engine, server) = legacy_viewer().await;
            close_frame(&mut ws).await;
            let key = b"k,65,1";
            let mut f = vec![0x81, 0x80 | key.len() as u8, 0, 0, 0, 0];
            f.extend_from_slice(key);
            ws.get_mut().write_all(&f).await.unwrap();
            gone(&hub).await;
            assert!(
                !input
                    .try_iter()
                    .any(|e| matches!(e, InputEvent::Key { .. })),
                "input taken after the server closed the socket"
            );
            stop.store(true, std::sync::atomic::Ordering::Release);
            engine.join().unwrap();
            server.abort();
        }
    }

    mod media_tcp {
        use super::close::{gone, raw, wired};
        use super::*;
        use futures_util::SinkExt;
        use std::future::IntoFuture;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;
        use tokio_tungstenite::tungstenite::Message as Ws;
        use tokio_tungstenite::WebSocketStream;

        type Viewer = WebSocketStream<TcpStream>;

        /// A server with --listen-media-tcp on loopback: its hub, its port and the media port.
        async fn server() -> (Arc<Hub>, u16, u16, Vec<tokio::task::JoinHandle<()>>) {
            let (hub, _input) = wired();
            let ml = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mport = ml.local_addr().unwrap().port();
            let tcp = crate::media::Tcp::new(mport);
            let media = tokio::spawn(crate::media::serve(ml, tcp.clone(), hub.clone()));
            let mut state = app(&hub, false, None);
            state.media_tcp = Some(tcp);
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = l.local_addr().unwrap().port();
            let http = tokio::spawn(async move {
                let _ = axum::serve(l, router(state)).into_future().await;
            });
            (hub, port, mport, vec![media, http])
        }

        /// A viewer with its hello read that has sent `first`, if any.
        async fn viewer_on(port: u16, first: Option<&str>) -> Viewer {
            let sock = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let (mut ws, _) =
                tokio_tungstenite::client_async(format!("ws://127.0.0.1:{port}/ws"), sock)
                    .await
                    .unwrap();
            assert!(matches!(raw(&mut ws).await, Ws::Text(_)), "the hello first");
            if let Some(first) = first {
                ws.send(Ws::Text(first.into())).await.unwrap();
            }
            ws
        }

        /// A protocol 2 viewer: a JSON message first.
        async fn viewer(port: u16) -> Viewer {
            viewer_on(port, Some("{}")).await
        }

        /// The next message that is not a ping or a hello.
        async fn next(ws: &mut Viewer) -> Ws {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let m = raw(ws).await;
                    match &m {
                        Ws::Text(t) if t.starts_with(r#"{"t":"ping""#) => {}
                        Ws::Text(t) if t.starts_with(r#"{"t":"hello""#) => {}
                        _ => return m,
                    }
                }
            })
            .await
            .expect("nothing but pings within 5 s")
        }

        /// What a frame sent on the old path leaves behind, for a switch to clear.
        fn mid_stream(c: &Client) {
            c.started.store(true, Ordering::Relaxed);
            c.needs_keyframe.store(false, Ordering::Relaxed);
            c.inflight.lock().push_back(crate::hub::Inflight {
                id: 1,
                sent: Instant::now(),
                bytes: 10,
                held: false,
                pass: false,
                sharpens: false,
            });
        }

        fn starts_over(c: &Client) {
            assert!(!c.started.load(Ordering::Relaxed));
            assert!(c.needs_keyframe.load(Ordering::Relaxed));
            assert!(c.inflight.lock().is_empty());
        }

        async fn text(ws: &mut Viewer) -> serde_json::Value {
            match next(ws).await {
                Ws::Text(t) => serde_json::from_str(t.as_str()).unwrap(),
                m => panic!("expected text, got {m:?}"),
            }
        }

        /// Asks for the media connection, opens it with `token` (the offered one if None)
        /// and returns it with the offer.
        async fn open(
            ws: &mut Viewer,
            mport: u16,
            token: Option<&[u8]>,
        ) -> (TcpStream, serde_json::Value) {
            ws.send(Ws::Text("media,tcp".into())).await.unwrap();
            let offer = text(ws).await;
            assert_eq!(offer["t"], "media-offer");
            assert_eq!(offer["tcp"], mport);
            let mut s = TcpStream::connect(("127.0.0.1", mport)).await.unwrap();
            let offered = offer["token"].as_str().unwrap().as_bytes().to_vec();
            s.write_all(token.unwrap_or(&offered)).await.unwrap();
            (s, offer)
        }

        async fn read_media(s: &mut TcpStream) -> Bytes {
            tokio::time::timeout(Duration::from_secs(5), async {
                let n = s.read_u32().await.unwrap() as usize;
                let mut b = vec![0; n];
                s.read_exact(&mut b).await.unwrap();
                Bytes::from(b)
            })
            .await
            .expect("no media message within 5 s")
        }

        async fn closed(s: &mut TcpStream) {
            let mut b = [0u8; 1];
            let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut b))
                .await
                .expect("still open after 5 s");
            assert!(matches!(n, Ok(0) | Err(_)), "{n:?}");
        }

        fn frames() -> Vec<Bytes> {
            let big: Vec<u8> = (0..(3 << 20)).map(|i| (i * 7 % 251) as u8).collect();
            vec![
                Bytes::from_static(&[0x05, 1, 0, 0, 0, 7]),
                Bytes::from_static(&[0x02, 9, 9]),
                Bytes::from([&[0x05u8][..], &big].concat()),
                Bytes::from_static(&[0x05]),
            ]
        }

        #[tokio::test]
        async fn the_same_frames_arrive_over_a_websocket_and_a_media_connection() {
            let (hub, port, mport, tasks) = server().await;
            let mut on_ws = viewer(port).await;
            let mut on_tcp = viewer(port).await;
            let (mut media, _) = open(&mut on_tcp, mport, None).await;
            assert_eq!(text(&mut on_tcp).await["on"], "tcp");
            for f in frames() {
                for c in hub.clients.lock().iter() {
                    c.send_media(f.clone());
                }
            }
            for f in frames() {
                assert_eq!(next(&mut on_ws).await, Ws::Binary(f.clone()));
                assert_eq!(read_media(&mut media).await, f);
            }
            hub.clients.lock()[1].send(Out::Bin(Bytes::from_static(&[0x03, 1])));
            assert_eq!(
                next(&mut on_tcp).await,
                Ws::Binary(Bytes::from_static(&[0x03, 1]))
            );
            on_tcp.close(None).await.unwrap();
            closed(&mut media).await;
            on_ws.close(None).await.unwrap();
            gone(&hub).await;
            tasks.iter().for_each(|t| t.abort());
        }

        /// How many pings without the time come within `ms`.
        async fn asks(ws: &mut Viewer, ms: u64) -> usize {
            let mut n = 0;
            let _ = tokio::time::timeout(Duration::from_millis(ms), async {
                loop {
                    n += (raw(ws).await == Ws::Text(r#"{"t":"ping","s":0}"#.into())) as usize;
                }
            })
            .await;
            n
        }

        /// TCP finds out about a lost picture only from something that arrives after it.
        #[tokio::test]
        async fn a_picture_on_the_websocket_without_its_answer_is_followed_by_one_ping() {
            let (hub, port, _, tasks) = server().await;
            let mut ws = viewer(port).await;
            let c = hub.clients.lock()[0].clone();
            let m = Bytes::from_static(&[0x03, 2]);
            let picture = |usual| {
                c.delay.lock().base_ms = usual;
                mid_stream(&c);
                c.send_media(m.clone());
            };
            for _ in 0..2 {
                picture(30.0);
                assert_eq!(asks(&mut ws, 300).await, 1, "no answer");
                c.on_ack(1);
            }
            picture(500.0);
            assert_eq!(next(&mut ws).await, Ws::Binary(m.clone()));
            c.on_ack(1);
            assert_eq!(asks(&mut ws, 800).await, 0, "answered in time");
            ws.close(None).await.unwrap();
            gone(&hub).await;
            tasks.iter().for_each(|t| t.abort());
        }

        #[tokio::test]
        async fn a_closed_media_connection_sends_media_back_to_the_websocket() {
            let (hub, port, mport, tasks) = server().await;
            let mut ws = viewer(port).await;
            let c = hub.clients.lock()[0].clone();
            mid_stream(&c);
            let (media, _) = open(&mut ws, mport, None).await;
            assert_eq!(text(&mut ws).await["on"], "tcp");
            starts_over(&c);
            assert_eq!(route_stats(&c)["media"], "tcp");
            mid_stream(&c);
            drop(media);
            assert_eq!(text(&mut ws).await["on"], "ws");
            starts_over(&c);
            assert_eq!(route_stats(&c)["media"], "ws");
            c.send_media(Bytes::from_static(&[0x05, 2]));
            assert_eq!(
                next(&mut ws).await,
                Ws::Binary(Bytes::from_static(&[0x05, 2]))
            );
            ws.close(None).await.unwrap();
            gone(&hub).await;
            tasks.iter().for_each(|t| t.abort());
        }

        #[tokio::test]
        async fn a_wrong_or_spent_token_gets_nothing() {
            let (hub, port, mport, tasks) = server().await;
            let mut ws = viewer(port).await;
            let (mut wrong, _) = open(&mut ws, mport, Some(&[b'0'; 64])).await;
            closed(&mut wrong).await;
            let mut short = TcpStream::connect(("127.0.0.1", mport)).await.unwrap();
            short.write_all(b"0123").await.unwrap();
            short.shutdown().await.unwrap();
            closed(&mut short).await;
            assert_eq!(route_stats(&hub.clients.lock()[0])["media"], "ws");
            let (mut ok, offer) = open(&mut ws, mport, None).await;
            assert_eq!(text(&mut ws).await["on"], "tcp");
            let token = offer["token"].as_str().unwrap().as_bytes().to_vec();
            let mut again = TcpStream::connect(("127.0.0.1", mport)).await.unwrap();
            again.write_all(&token).await.unwrap();
            closed(&mut again).await;
            hub.clients.lock()[0].send_media(Bytes::from_static(&[0x05, 3]));
            assert_eq!(read_media(&mut ok).await, Bytes::from_static(&[0x05, 3]));
            ws.close(None).await.unwrap();
            closed(&mut ok).await;
            gone(&hub).await;
            tasks.iter().for_each(|t| t.abort());
        }

        #[tokio::test]
        async fn without_the_listener_the_offer_is_empty() {
            let (hub, _input) = wired();
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = l.local_addr().unwrap().port();
            let server = tokio::spawn(axum::serve(l, router(app(&hub, false, None))).into_future());
            let mut ws = viewer(port).await;
            ws.send(Ws::Text("media,tcp".into())).await.unwrap();
            assert_eq!(text(&mut ws).await, serde_json::json!({"t": "media-offer"}));
            ws.close(None).await.unwrap();
            gone(&hub).await;
            server.abort();
        }

        use crate::quic::receiver::{relay, Cut};

        /// A server with --listen-quic on loopback: its hub and its port.
        async fn quic_server() -> (Arc<Hub>, u16, Vec<tokio::task::JoinHandle<()>>) {
            let (hub, _input) = wired();
            let q = crate::quic::Quic::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let quic = tokio::spawn(crate::quic::serve(q.clone(), hub.clone()));
            let mut state = app(&hub, false, None);
            state.media_quic = Some(q);
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = l.local_addr().unwrap().port();
            let http = tokio::spawn(async move {
                let _ = axum::serve(l, router(state)).into_future().await;
            });
            (hub, port, vec![quic, http])
        }

        async fn quic_offer(ws: &mut Viewer) -> serde_json::Value {
            ws.send(Ws::Text("media,quic".into())).await.unwrap();
            let offer = text(ws).await;
            assert_eq!(offer["t"], "media-offer");
            offer
        }

        /// Connects to what `offer` names and sends `token` (the offered one if None).
        async fn quic_open(
            offer: &serde_json::Value,
            token: Option<&[u8]>,
        ) -> crate::quic::receiver::Receiver {
            let offered = offer["token"].as_str().unwrap().as_bytes();
            crate::quic::receiver::connect(
                offer["quic"].as_u64().unwrap() as u16,
                offer["cert"].as_str().unwrap(),
                token.unwrap_or(offered),
                100,
            )
            .await
            .unwrap()
        }

        async fn refused(r: &crate::quic::receiver::Receiver) {
            let e = tokio::time::timeout(Duration::from_secs(5), r.conn.closed())
                .await
                .expect("still open after 5 s");
            assert!(
                matches!(&e, quinn::ConnectionError::ApplicationClosed(c) if c.error_code == quinn::VarInt::from_u32(1)),
                "{e:?}"
            );
        }

        #[tokio::test]
        async fn the_same_frames_arrive_over_a_websocket_and_quic() {
            let (hub, port, tasks) = quic_server().await;
            let mut on_ws = viewer(port).await;
            let mut on_quic = viewer(port).await;
            let offer = quic_offer(&mut on_quic).await;
            let mut media = quic_open(&offer, None).await;
            assert_eq!(text(&mut on_quic).await["on"], "quic");
            assert_eq!(route_stats(&hub.clients.lock()[1])["media"], "quic");
            for f in frames() {
                for c in hub.clients.lock().iter() {
                    c.send_media(f.clone());
                }
            }
            let mut got = Vec::new();
            for f in frames() {
                assert_eq!(next(&mut on_ws).await, Ws::Binary(f.clone()));
                got.push(media.next().await.unwrap());
            }
            let mut want = frames();
            want.sort();
            got.sort();
            assert_eq!(got, want);
            on_quic.close(None).await.unwrap();
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(5), media.conn.closed())
                    .await
                    .expect("still open after 5 s"),
                quinn::ConnectionError::ApplicationClosed(_)
            ));
            on_ws.close(None).await.unwrap();
            gone(&hub).await;
            tasks.iter().for_each(|t| t.abort());
        }

        #[tokio::test]
        async fn keys_in_datagrams_overtake_the_websocket_and_count_once_and_in_order() {
            let (hub, port, tasks) = quic_server().await;
            let (tx, input) = std::sync::mpsc::channel();
            *hub.input.lock() = Some(tx);
            let mut ws = viewer(port).await;
            let offer = quic_offer(&mut ws).await;
            assert_eq!(offer["input"], 1);
            let media = quic_open(&offer, None).await;
            assert_eq!(text(&mut ws).await["on"], "quic");
            // the next `n` keys, and what else comes within 100 ms
            let keys = async |n: usize| {
                let (mut got, t) = (Vec::new(), Instant::now());
                while got.len() < n && t.elapsed() < Duration::from_secs(5) {
                    got.extend(input.try_iter());
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                got.extend(input.try_iter());
                let key = |e| match e {
                    InputEvent::Key { keysym, down } => (keysym, down),
                    _ => panic!("not a key"),
                };
                got.into_iter().map(key).collect::<Vec<_>>()
            };
            let copy = |s: &'static str| {
                let d = Bytes::from_static(s.as_bytes());
                media.conn.send_datagram(d).unwrap();
            };
            copy("n,3,k,97,0\nn,2,k,97,1\nk,98,1");
            assert!(keys(0).await.is_empty(), "number 1 comes first");
            ws.send(Ws::Text("n,1,".into())).await.unwrap();
            assert_eq!(keys(2).await, [(97, true), (97, false)]);
            copy("n,4,k,99,1");
            assert_eq!(keys(1).await, [(99, true)]);
            for m in ["n,2,k,97,1", "n,3,k,97,0", "n,4,k,99,1", "n,5,k,99,0"] {
                ws.send(Ws::Text(m.into())).await.unwrap();
            }
            assert_eq!(keys(1).await, [(99, false)]);
            ws.close(None).await.unwrap();
            gone(&hub).await;
            tasks.iter().for_each(|t| t.abort());
        }

        #[tokio::test]
        async fn a_wrong_or_spent_quic_token_gets_nothing() {
            let (hub, port, tasks) = quic_server().await;
            let mut ws = viewer(port).await;
            let offer = quic_offer(&mut ws).await;
            refused(&quic_open(&offer, Some(&[b'0'; 64])).await).await;
            assert_eq!(route_stats(&hub.clients.lock()[0])["media"], "ws");
            let mut ok = quic_open(&offer, None).await;
            assert_eq!(text(&mut ws).await["on"], "quic");
            refused(&quic_open(&offer, None).await).await;
            hub.clients.lock()[0].send_media(Bytes::from_static(&[0x05, 3]));
            assert_eq!(ok.next().await.unwrap(), Bytes::from_static(&[0x05, 3]));
            ws.close(None).await.unwrap();
            gone(&hub).await;
            tasks.iter().for_each(|t| t.abort());
        }

        /// The default listener has two sockets where the machine has IPv6: one viewer, one
        /// token and one media connection across both.
        #[tokio::test]
        async fn a_quic_token_is_good_once_across_both_loopback_addresses() {
            use crate::quic::receiver::{beside, connect_at, has_v6, v4, v6};
            if !has_v6() {
                return;
            }
            let (hub, _input) = wired();
            let (l, q) = beside("127.0.0.1", &hub).await;
            let port = l.local_addr().unwrap().port();
            let mut state = app(&hub, false, None);
            state.media_quic = Some(q);
            let http = tokio::spawn(axum::serve(l, router(state)).into_future());
            for (first, second) in [(v6(port), v4(port)), (v4(port), v6(port))] {
                let mut ws = viewer(port).await;
                let offer = quic_offer(&mut ws).await;
                let cert = offer["cert"].as_str().unwrap();
                let token = offer["token"].as_str().unwrap().as_bytes();
                for at in [first, second] {
                    refused(&connect_at(at, cert, &[b'0'; 64], 100).await.unwrap()).await;
                }
                assert_eq!(route_stats(&hub.clients.lock()[0])["media"], "ws");
                let mut ok = connect_at(first, cert, token, 100).await.unwrap();
                assert_eq!(text(&mut ws).await["on"], "quic");
                for at in [second, first] {
                    refused(&connect_at(at, cert, token, 100).await.unwrap()).await;
                }
                hub.clients.lock()[0].send_media(Bytes::from_static(&[0x05, 3]));
                assert_eq!(ok.next().await.unwrap(), Bytes::from_static(&[0x05, 3]));
                ws.close(None).await.unwrap();
                gone(&hub).await;
            }
            http.abort();
        }

        /// A WebSocket to `port` with `query` and `headers`, or the status it was refused with.
        async fn ws_with(
            port: u16,
            query: &str,
            headers: &[(&'static str, &str)],
        ) -> Result<Viewer, u16> {
            use tokio_tungstenite::tungstenite::client::IntoClientRequest;
            let mut req = format!("ws://127.0.0.1:{port}/ws{query}")
                .into_client_request()
                .unwrap();
            for (k, v) in headers {
                req.headers_mut().insert(*k, v.parse().unwrap());
            }
            let sock = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            match tokio_tungstenite::client_async(req, sock).await {
                Ok((ws, _)) => Ok(ws),
                Err(tokio_tungstenite::tungstenite::Error::Http(r)) => Err(r.status().as_u16()),
                Err(e) => panic!("{e}"),
            }
        }

        #[tokio::test]
        async fn a_quic_token_goes_only_to_a_viewer_past_the_host_origin_and_login_checks() {
            let (hub, _input) = wired();
            let q = crate::quic::Quic::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let quic = tokio::spawn(crate::quic::serve(q.clone(), hub.clone()));
            let mut state = app(&hub, false, None);
            state.media_quic = Some(q);
            let login = Arc::new(crate::login::Login::new(None, "sesame-0123".into()));
            let access = Arc::new(crate::access::Access::new(None, None));
            let app = axum::ServiceExt::<axum::extract::Request>::into_make_service(
                crate::base_path::compose(router(state), None, Some(login), access),
            );
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = l.local_addr().unwrap().port();
            let http = tokio::spawn(async move {
                let _ = axum::serve(l, app).into_future().await;
            });
            let pw = "?token=sesame-0123";
            assert_eq!(ws_with(port, "", &[]).await.err(), Some(401));
            assert_eq!(ws_with(port, "?token=sesame", &[]).await.err(), Some(401));
            assert_eq!(
                ws_with(port, pw, &[("host", "elsewhere.example")])
                    .await
                    .err(),
                Some(403)
            );
            assert_eq!(
                ws_with(port, pw, &[("origin", "https://elsewhere.example")])
                    .await
                    .err(),
                Some(403)
            );
            assert!(hub.clients.lock().is_empty(), "no session, so no token");
            let mut ws = ws_with(port, pw, &[]).await.unwrap();
            assert!(matches!(raw(&mut ws).await, Ws::Text(_)), "the hello first");
            ws.send(Ws::Text("{}".into())).await.unwrap();
            let offer = quic_offer(&mut ws).await;
            assert_eq!(offer["token"].as_str().unwrap().len(), 64);
            ws.close(None).await.unwrap();
            gone(&hub).await;
            quic.abort();
            http.abort();
        }

        #[tokio::test]
        async fn a_viewer_offered_quic_keeps_its_media_on_the_websocket_until_it_connects() {
            let (hub, port, tasks) = quic_server().await;
            let mut ws = viewer(port).await;
            let _offer = quic_offer(&mut ws).await;
            hub.clients.lock()[0].send_media(Bytes::from_static(&[0x05, 7]));
            assert_eq!(
                next(&mut ws).await,
                Ws::Binary(Bytes::from_static(&[0x05, 7]))
            );
            assert_eq!(route_stats(&hub.clients.lock()[0])["media"], "ws");
            ws.close(None).await.unwrap();
            gone(&hub).await;
            tasks.iter().for_each(|t| t.abort());
        }

        #[tokio::test]
        async fn a_viewer_back_on_the_websocket_gets_quic_again_on_the_same_socket() {
            let (hub, port, tasks) = quic_server().await;
            let mut ws = viewer(port).await;
            let c = hub.clients.lock()[0].clone();
            for _ in 0..2 {
                let _unused = quic_offer(&mut ws).await;
                let offer = quic_offer(&mut ws).await;
                let mut media = quic_open(&offer, None).await;
                assert_eq!(text(&mut ws).await["on"], "quic");
                starts_over(&c);
                c.send_media(Bytes::from_static(&[0x05, 4]));
                assert_eq!(media.next().await.unwrap(), Bytes::from_static(&[0x05, 4]));
                mid_stream(&c);
                media.conn.close(quinn::VarInt::from_u32(0), b"");
                assert_eq!(text(&mut ws).await["on"], "ws");
                starts_over(&c);
            }
            ws.close(None).await.unwrap();
            gone(&hub).await;
            tasks.iter().for_each(|t| t.abort());
        }

        #[tokio::test]
        async fn typing_does_not_hide_that_nothing_gets_through_to_the_viewer() {
            let (hub, port, mut tasks) = quic_server().await;
            let mut ws = viewer(port).await;
            let c = hub.clients.lock()[0].clone();
            let mut offer = quic_offer(&mut ws).await;
            let (at, cut, task) =
                relay(offer["quic"].as_u64().unwrap() as u16, Cut::ToViewer).await;
            tasks.push(task);
            offer["quic"] = at.into();
            let mut media = quic_open(&offer, None).await;
            assert_eq!(text(&mut ws).await["on"], "quic");
            c.send_media(Bytes::from_static(&[0x05, 4]));
            assert_eq!(media.next().await.unwrap(), Bytes::from_static(&[0x05, 4]));
            cut.store(true, Ordering::Relaxed);
            c.send_media(Bytes::from_static(&[0x05, 5]));
            let t = Instant::now();
            let moved = loop {
                assert!(t.elapsed() < Duration::from_secs(8));
                ws.send(Ws::Text("a,0".into())).await.unwrap();
                let key = Bytes::from_static(b"n,1,k,97,1");
                media.conn.send_datagram(key).unwrap();
                let m = tokio::time::timeout(Duration::from_millis(100), text(&mut ws)).await;
                if let Ok(m) = m {
                    break m;
                }
            };
            assert_eq!(moved["on"], "ws");
            ws.close(None).await.unwrap();
            gone(&hub).await;
            tasks.iter().for_each(|t| t.abort());
        }

        #[tokio::test]
        async fn a_silent_viewer_is_asked_again_before_its_media_moves() {
            let (hub, port, mut tasks) = quic_server().await;
            let mut ws = viewer(port).await;
            let c = hub.clients.lock()[0].clone();
            let mut offer = quic_offer(&mut ws).await;
            let port = offer["quic"].as_u64().unwrap() as u16;
            let (at, cut, task) = relay(port, Cut::FromViewer).await;
            tasks.push(task);
            offer["quic"] = at.into();
            let mut media = quic_open(&offer, None).await;
            assert_eq!(text(&mut ws).await["on"], "quic");
            c.send_media(Bytes::from_static(&[0x05, 4]));
            assert_eq!(media.next().await.unwrap(), Bytes::from_static(&[0x05, 4]));
            cut.store(true, Ordering::Relaxed);
            c.send_media(Bytes::from_static(&[0x05, 5]));
            let mut asked = 0;
            let t = Instant::now();
            let moved = loop {
                assert!(t.elapsed() < Duration::from_secs(8));
                ws.send(Ws::Text("a,0".into())).await.unwrap();
                tokio::select! {
                    Ok(d) = media.conn.read_datagram() => {
                        assert!(d.is_empty());
                        asked += 1;
                    }
                    m = text(&mut ws) => break m,
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
            };
            assert_eq!(moved["on"], "ws");
            assert!(asked > 1, "asked {asked} times");
            ws.close(None).await.unwrap();
            gone(&hub).await;
            tasks.iter().for_each(|t| t.abort());
        }

        #[tokio::test]
        async fn media_leaves_a_silent_quic_connection_while_the_websocket_answers() {
            let (hub, port, mut tasks) = quic_server().await;
            let mut ws = viewer(port).await;
            let c = hub.clients.lock()[0].clone();
            let mut offer = quic_offer(&mut ws).await;
            let (at, cut, task) = relay(offer["quic"].as_u64().unwrap() as u16, Cut::Both).await;
            tasks.push(task);
            offer["quic"] = at.into();
            let mut media = quic_open(&offer, None).await;
            assert_eq!(text(&mut ws).await["on"], "quic");
            c.send_media(Bytes::from_static(&[0x05, 4]));
            assert_eq!(media.next().await.unwrap(), Bytes::from_static(&[0x05, 4]));
            mid_stream(&c);
            cut.store(true, Ordering::Relaxed);
            c.send_media(Bytes::from_static(&[0x05, 5]));
            // this viewer answers no pings, so its WebSocket is as silent as QUIC
            let moved = tokio::time::timeout(Duration::from_secs(4), text(&mut ws)).await;
            assert!(moved.is_err(), "{moved:?}");
            let t = Instant::now();
            let moved = loop {
                assert!(t.elapsed() < Duration::from_secs(20));
                ws.send(Ws::Text("a,0".into())).await.unwrap();
                let m = tokio::time::timeout(Duration::from_millis(200), text(&mut ws)).await;
                if let Ok(m) = m {
                    break m;
                }
            };
            assert_eq!(moved["on"], "ws");
            assert!(t.elapsed() > Duration::from_secs(2), "{:?}", t.elapsed());
            starts_over(&c);
            assert!(!c.quiet.load(Ordering::Relaxed));
            c.send_media(Bytes::from_static(&[0x05, 6]));
            assert_eq!(
                next(&mut ws).await,
                Ws::Binary(Bytes::from_static(&[0x05, 6]))
            );
            ws.close(None).await.unwrap();
            gone(&hub).await;
            tasks.iter().for_each(|t| t.abort());
        }

        #[tokio::test]
        async fn a_viewer_that_finds_its_connection_gone_gets_its_media_back_at_once() {
            let (hub, port, tasks) = quic_server().await;
            let mut ws = viewer(port).await;
            let c = hub.clients.lock()[0].clone();
            let offer = quic_offer(&mut ws).await;
            let media = quic_open(&offer, None).await;
            assert_eq!(text(&mut ws).await["on"], "quic");
            mid_stream(&c);
            ws.send(Ws::Text("media,ws".into())).await.unwrap();
            assert_eq!(text(&mut ws).await["on"], "ws");
            starts_over(&c);
            c.send_media(Bytes::from_static(&[0x05, 6]));
            assert_eq!(
                next(&mut ws).await,
                Ws::Binary(Bytes::from_static(&[0x05, 6]))
            );
            tokio::time::timeout(Duration::from_secs(5), media.conn.closed())
                .await
                .expect("the server closes the connection it left");
            // on the WebSocket already: nothing to do, and no second notice
            mid_stream(&c);
            ws.send(Ws::Text("media,ws".into())).await.unwrap();
            let _offer = quic_offer(&mut ws).await;
            assert!(c.started.load(Ordering::Relaxed));
            ws.close(None).await.unwrap();
            gone(&hub).await;
            tasks.iter().for_each(|t| t.abort());
        }

        #[tokio::test]
        async fn a_viewer_asking_in_a_loop_gets_a_few_offers_and_no_more_answers() {
            let (hub, port, tasks) = quic_server().await;
            let mut ws = viewer(port).await;
            let c = hub.clients.lock()[0].clone();
            let t = Instant::now();
            for _ in 0..1000 {
                ws.send(Ws::Text("media,quic".into())).await.unwrap();
            }
            // read after all the requests
            ws.send(Ws::Text(r#"{"t":"hello","v":2,"early":true}"#.into()))
                .await
                .unwrap();
            while !c.route.lock().early {
                assert!(t.elapsed() < Duration::from_secs(30));
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let offers = c.media_offer.load(Ordering::Relaxed);
            let most = 8 + t.elapsed().as_secs() + 1;
            assert!((8..=most).contains(&offers), "{offers} of at most {most}");
            drop(c);
            ws.close(None).await.unwrap();
            gone(&hub).await;
            tasks.iter().for_each(|t| t.abort());
        }

        #[tokio::test]
        async fn a_closed_quic_connection_sends_media_back_to_the_websocket() {
            let (hub, port, tasks) = quic_server().await;
            let mut ws = viewer(port).await;
            let c = hub.clients.lock()[0].clone();
            mid_stream(&c);
            let offer = quic_offer(&mut ws).await;
            let media = quic_open(&offer, None).await;
            assert_eq!(text(&mut ws).await["on"], "quic");
            starts_over(&c);
            assert_eq!(route_stats(&c)["media"], "quic");
            mid_stream(&c);
            media.conn.close(quinn::VarInt::from_u32(0), b"");
            assert_eq!(text(&mut ws).await["on"], "ws");
            starts_over(&c);
            assert_eq!(route_stats(&c)["media"], "ws");
            c.send_media(Bytes::from_static(&[0x05, 2]));
            assert_eq!(
                next(&mut ws).await,
                Ws::Binary(Bytes::from_static(&[0x05, 2]))
            );
            ws.close(None).await.unwrap();
            gone(&hub).await;
            tasks.iter().for_each(|t| t.abort());
        }

        #[tokio::test]
        async fn a_quic_token_used_after_its_websocket_ended_gets_nothing() {
            let (hub, port, tasks) = quic_server().await;
            let mut ws = viewer(port).await;
            let offer = quic_offer(&mut ws).await;
            let held = hub.clients.lock()[0].clone();
            ws.close(None).await.unwrap();
            gone(&hub).await;
            let late = quic_open(&offer, None).await;
            let e = tokio::time::timeout(Duration::from_secs(5), late.conn.closed())
                .await
                .expect("still open after 5 s");
            assert!(
                matches!(e, quinn::ConnectionError::ApplicationClosed(_)),
                "{e:?}"
            );
            assert_eq!(route_stats(&held)["media"], "ws");
            assert!(matches!(*held.media.lock(), crate::media::Slot::Closed));
            tasks.iter().for_each(|t| t.abort());
        }

        #[tokio::test]
        async fn a_protocol_1_viewer_gets_no_offer() {
            let (hub, port, _, tasks) = server().await;
            let mut ws = viewer_on(port, Some("v,1")).await;
            ws.send(Ws::Text("media,tcp".into())).await.unwrap();
            assert_eq!(text(&mut ws).await, serde_json::json!({"t": "media-offer"}));
            ws.close(None).await.unwrap();
            gone(&hub).await;
            tasks.iter().for_each(|t| t.abort());
        }

        #[tokio::test]
        async fn asking_first_makes_a_protocol_2_viewer() {
            let (hub, port, mport, tasks) = server().await;
            let mut ws = viewer_on(port, None).await;
            let (mut media, _) = open(&mut ws, mport, None).await;
            assert_eq!(text(&mut ws).await["on"], "tcp");
            assert_eq!(hub.clients.lock()[0].route.lock().proto, Proto::V2);
            hub.clients.lock()[0].send_media(Bytes::from_static(&[0x02, 4]));
            assert_eq!(read_media(&mut media).await, Bytes::from_static(&[0x02, 4]));
            ws.close(None).await.unwrap();
            closed(&mut media).await;
            gone(&hub).await;
            tasks.iter().for_each(|t| t.abort());
        }

        #[tokio::test]
        async fn a_token_used_after_its_websocket_ended_gets_nothing() {
            let (hub, port, mport, tasks) = server().await;
            let mut ws = viewer(port).await;
            ws.send(Ws::Text("media,tcp".into())).await.unwrap();
            let offer = text(&mut ws).await;
            let held = hub.clients.lock()[0].clone();
            ws.close(None).await.unwrap();
            gone(&hub).await;
            let mut late = TcpStream::connect(("127.0.0.1", mport)).await.unwrap();
            late.write_all(offer["token"].as_str().unwrap().as_bytes())
                .await
                .unwrap();
            closed(&mut late).await;
            assert_eq!(route_stats(&held)["media"], "ws");
            assert!(matches!(*held.media.lock(), crate::media::Slot::Closed));
            tasks.iter().for_each(|t| t.abort());
        }

        #[tokio::test]
        async fn a_stalled_media_connection_ends_with_its_websocket() {
            let (hub, port, mport, tasks) = server().await;
            let mut ws = viewer(port).await;
            let (mut media, _) = open(&mut ws, mport, None).await;
            assert_eq!(text(&mut ws).await["on"], "tcp");
            let big = Bytes::from(vec![0x05u8; 8 << 20]);
            for _ in 0..8 {
                hub.clients.lock()[0].send_media(big.clone());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            ws.close(None).await.unwrap();
            gone(&hub).await;
            let mut got = 0usize;
            let mut b = vec![0u8; 1 << 20];
            let drained = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match media.read(&mut b).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => got += n,
                    }
                }
            })
            .await;
            assert!(
                drained.is_ok(),
                "the media connection outlived its WebSocket"
            );
            assert!(
                got < 64 << 20,
                "got all {got} bytes queued: nothing was dropped"
            );
            tasks.iter().for_each(|t| t.abort());
        }
    }

    #[cfg(target_os = "linux")]
    mod socket {
        use super::close::{gone, raw, wired};
        use super::*;
        use crate::frame::Payload;
        use futures_util::SinkExt;
        use std::future::IntoFuture;
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::{AsyncRead, AsyncWrite};
        use tokio_tungstenite::tungstenite::Message as Ws;
        use tokio_tungstenite::WebSocketStream;

        fn dir(name: &str) -> std::path::PathBuf {
            let d = std::env::temp_dir().join(format!("sf-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
            d
        }

        /// A socket at `path` that nothing listens on, as a server killed by a signal leaves
        /// it. Bound and closed without ever listening: a listener bound and dropped here
        /// would still accept while a child another test forks holds a copy of its fd.
        fn dead_socket(path: &std::path::Path) {
            use std::os::fd::FromRawFd;
            use std::os::unix::ffi::OsStrExt;
            let fd = cvt(unsafe {
                libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0)
            })
            .unwrap();
            let _sock = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
            let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
            addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
            let bytes = path.as_os_str().as_bytes();
            assert!(bytes.len() < addr.sun_path.len(), "{}", path.display());
            for (d, b) in addr.sun_path.iter_mut().zip(bytes) {
                *d = *b as libc::c_char;
            }
            cvt(unsafe {
                libc::bind(
                    fd,
                    (&raw const addr).cast(),
                    std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
                )
            })
            .unwrap();
        }

        fn runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        }

        /// The next message other than a ping, as plain WebSockets would carry it.
        async fn next<S: AsyncRead + AsyncWrite + Unpin>(
            ws: &mut WebSocketStream<S>,
            framed: bool,
        ) -> Payload {
            loop {
                let p = match (raw(ws).await, framed) {
                    (Ws::Binary(b), true) => frame::decode(b).unwrap(),
                    (Ws::Binary(b), false) => Payload::Binary(b),
                    (Ws::Text(t), false) => Payload::Text(t.to_string()),
                    (m, _) => panic!("unexpected {m:?}"),
                };
                if !matches!(&p, Payload::Text(t) if t.starts_with(r#"{"t":"ping""#)) {
                    return p;
                }
            }
        }

        async fn close_code<S: AsyncRead + AsyncWrite + Unpin>(ws: &mut WebSocketStream<S>) -> u16 {
            loop {
                if let Ws::Close(c) = raw(ws).await {
                    return c.map_or(0, |c| c.code.into());
                }
            }
        }

        async fn key(
            rx: std::sync::mpsc::Receiver<InputEvent>,
        ) -> (bool, std::sync::mpsc::Receiver<InputEvent>) {
            tokio::task::spawn_blocking(move || {
                let ev = rx.recv_timeout(Duration::from_secs(5));
                (
                    matches!(
                        ev,
                        Ok(InputEvent::Key {
                            keysym: 65,
                            down: true
                        })
                    ),
                    rx,
                )
            })
            .await
            .unwrap()
        }

        #[tokio::test]
        async fn a_framed_session_over_a_unix_socket() {
            let (hub, input) = wired();
            let mut s = app(&hub, false, None);
            s.framed = true;
            let d = dir("framed");
            let path = d.join("sf");
            let (l, _) = bind_unix(&path, 0o600).unwrap();
            let mode = std::fs::metadata(unix_socket_path(&path))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
            let server = tokio::spawn(axum::serve(l, router(s)).into_future());
            let sock = tokio::net::UnixStream::connect(unix_socket_path(&path))
                .await
                .unwrap();
            let (mut ws, _) = tokio_tungstenite::client_async("ws://localhost/ws", sock)
                .await
                .unwrap();

            let Payload::Text(hello) = next(&mut ws, true).await else {
                panic!("the hello is text");
            };
            assert_eq!(hello, hub.hello());
            let v: serde_json::Value = serde_json::from_str(&hello).unwrap();
            assert_eq!(
                (v["t"].as_str(), v["w"].as_u64()),
                (Some("hello"), Some(1280))
            );

            let video = Bytes::from_static(&[0x05, 1, 0, 0, 0, 7, 0xaa, 0xbb]);
            hub.clients.lock()[0].send(Out::Bin(video.clone()));
            assert_eq!(next(&mut ws, true).await, Payload::Binary(video));

            ws.send(Ws::Binary(frame::encode_text("k,65,1").unwrap()))
                .await
                .unwrap();
            let (typed, input) = key(input).await;
            assert!(typed, "the key never reached the desktop");

            ws.close(None).await.unwrap();
            gone(&hub).await;
            let released =
                tokio::task::spawn_blocking(move || input.recv_timeout(Duration::from_secs(5)))
                    .await
                    .unwrap();
            assert!(matches!(released, Ok(InputEvent::ReleaseAll)));
            server.abort();
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// `attach`'s relay between two pipes and the socket: a WebSocket spoken over the
        /// pipes reaches the server, and the end of the input pipe alone (no close frame)
        /// ends the server's session with its cleanup, releasing every key, and then the
        /// relay, cleanly.
        #[tokio::test]
        async fn a_session_relayed_by_attach_ends_with_its_input() {
            let (hub, input) = wired();
            let s = app(&hub, false, None);
            let d = dir("attach-relay");
            let path = d.join("sf");
            let (l, _) = bind_unix(&path, 0o600).unwrap();
            let server = tokio::spawn(axum::serve(l, router(s)).into_future());
            let sock = tokio::net::UnixStream::connect(unix_socket_path(&path))
                .await
                .unwrap();
            let (stdin, ours_in) = tokio::io::duplex(4096);
            let (stdout, ours_out) = tokio::io::duplex(4096);
            let relay = tokio::spawn(crate::attach::relay(stdin, stdout, sock));
            let pipes = tokio::io::join(ours_out, ours_in);
            let (mut ws, _) = tokio_tungstenite::client_async("ws://localhost/ws", pipes)
                .await
                .unwrap();
            let Payload::Text(hello) = next(&mut ws, false).await else {
                panic!("the hello is text");
            };
            assert_eq!(hello, hub.hello());
            ws.send(Ws::Text("k,65,1".into())).await.unwrap();
            let (typed, input) = key(input).await;
            assert!(typed, "the key never reached the desktop");

            let (mut from_relay, to_relay) = ws.into_inner().into_inner();
            drop(to_relay);
            let drained = tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut rest = Vec::new();
                from_relay.read_to_end(&mut rest).await.map(|_| ())
            });
            gone(&hub).await;
            let released =
                tokio::task::spawn_blocking(move || input.recv_timeout(Duration::from_secs(5)))
                    .await
                    .unwrap();
            assert!(matches!(released, Ok(InputEvent::ReleaseAll)));
            let ended = tokio::time::timeout(Duration::from_secs(5), relay)
                .await
                .expect("the relay outlived the server's end of the socket");
            assert_eq!(ended.unwrap(), Ok(()));
            tokio::time::timeout(Duration::from_secs(5), drained)
                .await
                .expect("the relay's output never ended")
                .unwrap()
                .unwrap();
            server.abort();
            std::fs::remove_dir_all(&d).unwrap();
        }

        #[tokio::test]
        async fn a_framed_socket_closes_on_text_and_unknown_kinds() {
            let (hub, input) = wired();
            let mut s = app(&hub, false, None);
            s.framed = true;
            let d = dir("refuse");
            let path = d.join("sf");
            let server = tokio::spawn(
                axum::serve(bind_unix(&path, 0o600).unwrap().0, router(s)).into_future(),
            );
            for (bad, code) in [
                (Ws::Text("k,65,1".into()), 1003),
                (Ws::Binary(Bytes::from_static(&[9, b'k'])), 1003),
                (Ws::Binary(Bytes::new()), 1003),
                (Ws::Binary(Bytes::from_static(&[1, 0xff])), 1007),
            ] {
                let sock = tokio::net::UnixStream::connect(unix_socket_path(&path))
                    .await
                    .unwrap();
                let (mut ws, _) = tokio_tungstenite::client_async("ws://localhost/ws", sock)
                    .await
                    .unwrap();
                next(&mut ws, true).await;
                ws.send(bad).await.unwrap();
                assert_eq!(close_code(&mut ws).await, code);
                gone(&hub).await;
            }
            let events: Vec<_> = input.try_iter().collect();
            assert!(
                events.iter().all(|e| matches!(e, InputEvent::ReleaseAll)),
                "a refused message acted on the desktop"
            );
            server.abort();
            std::fs::remove_dir_all(&d).unwrap();
        }

        #[tokio::test]
        async fn a_fragmented_message_over_the_limit_closes_with_1009() {
            use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};
            use tokio_tungstenite::tungstenite::protocol::frame::Frame;
            let (hub, _input) = wired();
            let mut s = app(&hub, false, None);
            s.framed = true;
            let d = dir("oversized");
            let path = d.join("sf");
            let (l, file) = bind_unix(&path, 0o600).unwrap();
            let server = tokio::spawn(axum::serve(l, router(s)).into_future());
            let sock = tokio::net::UnixStream::connect(unix_socket_path(&path))
                .await
                .unwrap();
            let (mut ws, _) = tokio_tungstenite::client_async("ws://localhost/ws", sock)
                .await
                .unwrap();
            next(&mut ws, true).await;
            // Five 15 MiB fragments: each under the 16 MiB frame limit, 75 MiB together.
            let part = Bytes::from(vec![0u8; 15 << 20]);
            for i in 0..5 {
                let op = if i == 0 { Data::Binary } else { Data::Continue };
                let f = Frame::message(part.clone(), OpCode::Data(op), i == 4);
                if ws.send(Ws::Frame(f)).await.is_err() {
                    break;
                }
            }
            assert_eq!(close_code(&mut ws).await, 1009);
            gone(&hub).await;
            server.abort();
            drop(file);
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// A framed server, and a viewer of it connected over its unix socket in a
        /// directory named for `name`.
        async fn framed_viewer(
            hub: &Arc<Hub>,
            name: &str,
        ) -> (
            WebSocketStream<tokio::net::UnixStream>,
            tokio::task::JoinHandle<std::io::Result<()>>,
            std::path::PathBuf,
        ) {
            let mut s = app(hub, false, None);
            s.framed = true;
            let d = dir(name);
            let path = d.join("sf");
            let (l, _) = bind_unix(&path, 0o600).unwrap();
            let server = tokio::spawn(axum::serve(l, router(s)).into_future());
            let sock = tokio::net::UnixStream::connect(unix_socket_path(&path))
                .await
                .unwrap();
            let (mut ws, _) = tokio_tungstenite::client_async("ws://localhost/ws", sock)
                .await
                .unwrap();
            next(&mut ws, true).await;
            (ws, server, d)
        }

        /// An outer text message that isn't even UTF-8, which the WebSocket refuses before
        /// it can be unframed, still gets a close code (1007), not a bare disconnect.
        #[tokio::test]
        async fn a_framed_socket_closes_on_outer_text_that_is_not_utf8() {
            use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};
            use tokio_tungstenite::tungstenite::protocol::frame::Frame;
            let (hub, _input) = wired();
            let (mut ws, server, d) = framed_viewer(&hub, "outer-utf8").await;
            let bad = Frame::message(
                Bytes::from_static(&[0xff, 0xfe]),
                OpCode::Data(Data::Text),
                true,
            );
            ws.send(Ws::Frame(bad)).await.unwrap();
            assert_eq!(close_code(&mut ws).await, 1007);
            gone(&hub).await;
            server.abort();
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// A 20 MiB framed message in one WebSocket frame is taken like the same message in
        /// several: the session goes on.
        #[tokio::test]
        async fn a_framed_message_under_the_cap_in_one_frame_is_taken() {
            let (hub, input) = wired();
            let (mut ws, server, d) = framed_viewer(&hub, "one-frame").await;
            let big = frame::encode_binary(&vec![0u8; 20 << 20]).unwrap();
            ws.send(Ws::Binary(big)).await.unwrap();
            ws.send(Ws::Binary(frame::encode_text("k,65,1").unwrap()))
                .await
                .unwrap();
            let (typed, _input) = key(input).await;
            assert!(typed, "the session ended at the 20 MiB frame");
            assert_eq!(hub.clients.lock().len(), 1);
            server.abort();
            std::fs::remove_dir_all(&d).unwrap();
        }

        #[tokio::test]
        async fn tcp_without_framed_is_unchanged() {
            let (hub, input) = wired();
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = l.local_addr().unwrap().port();
            let server = tokio::spawn(axum::serve(l, router(app(&hub, false, None))).into_future());
            let sock = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            let (mut ws, _) =
                tokio_tungstenite::client_async(format!("ws://127.0.0.1:{port}/ws"), sock)
                    .await
                    .unwrap();
            let Ws::Text(hello) = raw(&mut ws).await else {
                panic!("the hello is a text message");
            };
            assert_eq!(hello.as_str(), hub.hello());
            let video = Bytes::from_static(&[0x05, 1, 0, 0, 0, 7]);
            hub.clients.lock()[0].send(Out::Bin(video.clone()));
            assert_eq!(next(&mut ws, false).await, Payload::Binary(video));
            ws.send(Ws::Text("k,65,1".into())).await.unwrap();
            assert!(key(input).await.0);
            ws.close(None).await.unwrap();
            gone(&hub).await;
            server.abort();
        }

        #[test]
        fn a_path_that_exists_is_refused_and_left_as_it_was() {
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("exists");
            let refused = |p: &std::path::Path| {
                let e = bind_unix(p, 0o600).unwrap_err();
                assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists, "{e}");
                assert!(
                    e.to_string()
                        .contains(&format!("owner uid {}", unsafe { libc::geteuid() })),
                    "{e}"
                );
            };
            let open_dir = |p: &std::path::Path| {
                std::fs::create_dir(p).unwrap();
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
            };
            let empty = d.join("empty");
            open_dir(&empty);
            refused(&empty);
            assert_eq!(std::fs::read_dir(&empty).unwrap().count(), 0);
            let stale = d.join("stale");
            open_dir(&stale);
            drop(std::os::unix::net::UnixListener::bind(unix_socket_path(&stale)).unwrap());
            refused(&stale);
            assert!(
                unix_socket_path(&stale).exists(),
                "a stale socket was replaced"
            );
            let live = d.join("live");
            open_dir(&live);
            let server = std::os::unix::net::UnixListener::bind(unix_socket_path(&live)).unwrap();
            refused(&live);
            std::os::unix::net::UnixStream::connect(unix_socket_path(&live))
                .expect("the live socket is gone");
            let plain = d.join("plain");
            std::fs::write(&plain, b"x").unwrap();
            refused(&plain);
            assert_eq!(std::fs::read(&plain).unwrap(), b"x");
            let target = dir("exists-target");
            std::os::unix::fs::symlink(&target, d.join("link")).unwrap();
            refused(&d.join("link"));
            assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
            drop(server);
            std::fs::remove_dir_all(&d).unwrap();
            std::fs::remove_dir_all(&target).unwrap();
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn binding_leaves_the_umask_alone() {
            use std::sync::atomic::AtomicBool;
            let umask = || {
                std::fs::read_to_string("/proc/self/status")
                    .unwrap()
                    .lines()
                    .find_map(|l| l.strip_prefix("Umask:").map(|v| v.trim().to_string()))
                    .unwrap()
            };
            let before = umask();
            let stop = Arc::new(AtomicBool::new(false));
            let started = Arc::new(std::sync::Barrier::new(2));
            let watcher = {
                let (stop, started) = (stop.clone(), started.clone());
                std::thread::spawn(move || {
                    let mut seen = std::collections::BTreeSet::from([umask()]);
                    started.wait();
                    while !stop.load(Ordering::Relaxed) {
                        seen.insert(umask());
                    }
                    seen
                })
            };
            started.wait();
            let d = dir("umask");
            let rt = runtime();
            let _guard = rt.enter();
            for i in 0..1000 {
                let (l, file) = bind_unix(&d.join(format!("s{i}")), 0o666).unwrap();
                drop(l);
                remove_unix(&file);
            }
            stop.store(true, Ordering::Relaxed);
            let seen = watcher.join().unwrap();
            assert_eq!(seen.into_iter().collect::<Vec<_>>(), vec![before]);
            assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
            std::fs::remove_dir_all(&d).unwrap();
        }

        #[test]
        fn the_directory_lets_in_only_who_may_connect() {
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("modes");
            // Whoever can write the (sticky) parent: the directory made in it is private all
            // the same.
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o1777)).unwrap();
            for (mode, dir_mode) in [
                (0o600, 0o700),
                (0o660, 0o710),
                (0o606, 0o701),
                (0o666, 0o711),
                // Read alone doesn't let a class connect, so it doesn't let it search.
                (0o640, 0o700),
                (0o604, 0o700),
                (0o620, 0o710),
                (0o602, 0o701),
            ] {
                let at = d.join(format!("m{mode:o}"));
                let (l, file) = bind_unix(&at, mode).unwrap();
                let m = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode();
                assert_eq!(m(&at) & 0o7777, dir_mode, "{mode:o}");
                assert_eq!(m(&unix_socket_path(&at)) & 0o777, mode, "{mode:o}");
                drop(l);
                remove_unix(&file);
                assert!(!at.exists());
            }
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// Under a setgid parent of another group the directory would take that group; it
        /// gets this process's instead, the socket's, so the group that may connect is the
        /// one that may search. Needs a supplementary group other than the effective one.
        #[test]
        fn a_setgid_parent_leaves_the_directory_in_the_sockets_group() {
            use std::os::unix::fs::MetadataExt;
            let rt = runtime();
            let _guard = rt.enter();
            let egid = unsafe { libc::getegid() };
            let mut groups = vec![0 as libc::gid_t; 256];
            let n = unsafe { libc::getgroups(groups.len() as libc::c_int, groups.as_mut_ptr()) };
            let Some(other) = groups[..n.max(0) as usize]
                .iter()
                .copied()
                .find(|&g| g != egid)
            else {
                eprintln!("skipped: no supplementary group other than {egid}");
                return;
            };
            let d = dir("setgid");
            let c = std::ffi::CString::new(d.as_os_str().as_encoded_bytes()).unwrap();
            assert_eq!(
                unsafe { libc::chown(c.as_ptr(), libc::uid_t::MAX, other) },
                0
            );
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o2700)).unwrap();
            let at = d.join("sf");
            let (l, file) = bind_unix(&at, 0o660).unwrap();
            let meta = |p: &std::path::Path| std::fs::metadata(p).unwrap();
            assert_eq!(meta(&at).gid(), egid, "the directory's group");
            assert_eq!(
                meta(&unix_socket_path(&at)).gid(),
                egid,
                "the socket's group"
            );
            assert_eq!(meta(&at).mode() & 0o7777, 0o710);
            drop(l);
            remove_unix(&file);
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// A parent in which other users could rename entries is refused before anything
        /// is made in it: writable by group or other without the sticky bit. A sticky
        /// world-writable one (as /tmp) is taken.
        #[test]
        fn a_parent_others_can_rename_in_is_refused() {
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("contract");
            for mode in [0o770, 0o707, 0o777, 0o730] {
                std::fs::set_permissions(&d, std::fs::Permissions::from_mode(mode)).unwrap();
                let e = bind_unix(&d.join("sf"), 0o600).unwrap_err();
                assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{mode:o}");
                assert!(e.to_string().contains("not sticky"), "{mode:o}: {e}");
                assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0, "{mode:o}");
            }
            for mode in [0o1777, 0o1770, 0o755, 0o700] {
                std::fs::set_permissions(&d, std::fs::Permissions::from_mode(mode)).unwrap();
                let at = d.join("sf");
                let (l, file) = bind_unix(&at, 0o600).unwrap_or_else(|e| panic!("{mode:o}: {e}"));
                drop(l);
                remove_unix(&file);
            }
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// A parent whose access ACL lets a named user write is refused, whatever its mode
        /// bits say.
        #[cfg(target_os = "linux")]
        #[test]
        fn a_parent_with_a_write_acl_entry_is_refused() {
            use std::os::unix::ffi::OsStrExt;
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("acl-parent");
            // Sticky, so its group bits (the ACL's mask) alone don't refuse it: the ACL
            // entry does.
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o1700)).unwrap();
            let c = std::ffi::CString::new(d.as_os_str().as_bytes()).unwrap();
            // user::rwx, user:nobody:rwx, group::---, mask::rwx, other::---.
            let mut acl = 2u32.to_le_bytes().to_vec();
            for (tag, perm, id) in [
                (0x01u16, 7u16, u32::MAX),
                (0x02, 7, 65534),
                (0x04, 0, u32::MAX),
                (0x10, 7, u32::MAX),
                (0x20, 0, u32::MAX),
            ] {
                acl.extend(tag.to_le_bytes());
                acl.extend(perm.to_le_bytes());
                acl.extend(id.to_le_bytes());
            }
            let set = unsafe {
                libc::setxattr(
                    c.as_ptr(),
                    c"system.posix_acl_access".as_ptr(),
                    acl.as_ptr().cast(),
                    acl.len(),
                    0,
                )
            };
            if set != 0 {
                let e = std::io::Error::last_os_error();
                assert_eq!(e.raw_os_error(), Some(libc::EOPNOTSUPP), "{e}");
                eprintln!("skipped: no ACLs on this filesystem");
                std::fs::remove_dir_all(&d).unwrap();
                return;
            }
            let e = bind_unix(&d.join("sf"), 0o600).unwrap_err();
            assert!(e.to_string().contains("ACL entry"), "{e}");
            assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// The directory is renamed away just before the bind and another put at its path:
        /// the socket still lands in the directory that was made and opened, never in the
        /// replacement.
        #[cfg(target_os = "linux")]
        #[test]
        fn the_bind_lands_in_the_opened_directory_after_a_rename() {
            use std::os::unix::fs::FileTypeExt;
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("rename");
            let at = d.join("sf");
            let aside = d.join("aside");
            let (from, to) = (at.clone(), aside.clone());
            BEFORE_BIND.with(|h| {
                h.set(Some(Box::new(move || {
                    std::fs::rename(&from, &to).unwrap();
                    std::fs::create_dir(&from).unwrap();
                })))
            });
            let (l, file) = bind_unix(&at, 0o600).unwrap();
            assert!(
                std::fs::symlink_metadata(aside.join("s"))
                    .unwrap()
                    .file_type()
                    .is_socket(),
                "the socket isn't in the directory that was made"
            );
            assert!(
                !at.join("s").exists(),
                "the socket landed in the replacement"
            );
            drop(l);
            remove_unix(&file);
            assert!(at.exists(), "the replacement was removed");
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// Under a umask of 0777 the directory comes out mode 000, which even its owner
        /// can't open: the setup fails, and takes the directory back so the next start can
        /// make it. The umask is the process's, so this runs in a child process of its own.
        #[test]
        fn a_directory_its_owner_cant_open_is_taken_back() {
            const CHILD: &str = "STARFOLD_TEST_UMASK_CHILD";
            if let Some(at) = std::env::var_os(CHILD) {
                if unsafe { libc::geteuid() } == 0 {
                    eprintln!("skipped: root opens a mode-000 directory");
                    return;
                }
                unsafe { libc::umask(0o777) };
                let rt = runtime();
                let _guard = rt.enter();
                let at = std::path::PathBuf::from(at);
                let e = bind_unix(&at, 0o600).unwrap_err();
                assert!(!at.exists(), "{} left behind ({e})", at.display());
                return;
            }
            let d = dir("umask-child");
            let at = d.join("sf");
            let name = "server::tests::socket::a_directory_its_owner_cant_open_is_taken_back";
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture", "--test-threads=1"])
                .env(CHILD, &at)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            assert!(!at.exists());
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// A directory above the parent in which other users could rename entries (here
        /// one of ours, writable by everyone, not sticky) is refused before anything is
        /// made, and the error names it: someone could move the parent aside and put
        /// another in its place. Sticky, it is taken.
        #[test]
        fn an_ancestor_others_can_rename_in_is_refused() {
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("ancestor");
            let parent = d.join("p");
            std::fs::create_dir(&parent).unwrap();
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o777)).unwrap();
            let e = bind_unix(&parent.join("sf"), 0o600).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
            let said = e.to_string();
            assert!(
                said.contains(&format!(
                    "{} is writable by other users and not sticky",
                    d.display()
                )),
                "{said}"
            );
            assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 0);
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o1777)).unwrap();
            let (l, file) = bind_unix(&parent.join("sf"), 0o600).unwrap();
            drop(l);
            remove_unix(&file);
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// A symlink of this user's on the way is followed, and where it leads is held to
        /// the same rules: a target under a directory others can rename in is refused, with
        /// nothing made there; a good one takes the socket.
        #[test]
        fn a_symlinked_parent_is_walked_by_the_same_rules() {
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("via");
            let open = dir("via-open");
            let target = open.join("t");
            std::fs::create_dir(&target).unwrap();
            std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
            std::os::unix::fs::symlink(&target, d.join("via")).unwrap();
            let e = bind_unix(&d.join("via").join("sf"), 0o600).unwrap_err();
            assert!(e.to_string().contains("not sticky"), "{e}");
            assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
            std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o700)).unwrap();
            let (l, file) = bind_unix(&d.join("via").join("sf"), 0o600).unwrap();
            assert!(unix_socket_path(&target.join("sf")).exists());
            drop(l);
            remove_unix(&file);
            std::fs::remove_dir_all(&d).unwrap();
            std::fs::remove_dir_all(&open).unwrap();
        }

        /// A path through something that isn't a directory is refused, naming it.
        #[test]
        fn a_file_on_the_way_is_refused() {
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("file-on-way");
            std::fs::write(d.join("f"), "").unwrap();
            let e = bind_unix(&d.join("f").join("sf"), 0o600).unwrap_err();
            assert!(
                e.to_string()
                    .contains(&format!("{} is not a directory", d.join("f").display())),
                "{e}"
            );
            std::fs::remove_dir_all(&d).unwrap();
        }

        #[test]
        fn internal_names_are_free_for_the_directory() {
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("names");
            let held: Vec<_> = ["s", "s.lock", ".sf", ".starfold.lock"]
                .into_iter()
                .map(|n| {
                    let at = d.join(n);
                    let r = bind_unix(&at, 0o600).unwrap_or_else(|e| panic!("{n}: {e}"));
                    std::os::unix::net::UnixStream::connect(unix_socket_path(&at)).unwrap();
                    r
                })
                .collect();
            for (l, file) in held {
                drop(l);
                remove_unix(&file);
            }
            assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
            std::fs::remove_dir_all(&d).unwrap();
        }

        #[test]
        fn shutdown_removes_only_what_it_made() {
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("cleanup");
            let at = d.join("sf");
            let (l, file) = bind_unix(&at, 0o600).unwrap();
            drop(l);
            remove_unix(&file);
            assert!(!at.exists());

            let (l, file) = bind_unix(&at, 0o600).unwrap();
            drop(l);
            std::fs::write(at.join("other"), b"x").unwrap();
            remove_unix(&file);
            assert!(!unix_socket_path(&at).exists(), "left its own socket");
            assert_eq!(std::fs::read(at.join("other")).unwrap(), b"x");
            std::fs::remove_dir_all(&at).unwrap();

            let (l, file) = bind_unix(&at, 0o600).unwrap();
            drop(l);
            std::fs::remove_file(unix_socket_path(&at)).unwrap();
            std::fs::write(unix_socket_path(&at), b"x").unwrap();
            remove_unix(&file);
            assert_eq!(std::fs::read(unix_socket_path(&at)).unwrap(), b"x");
            std::fs::remove_dir_all(&d).unwrap();
        }

        #[test]
        fn shutdown_works_in_the_directory_it_made_wherever_the_path_now_leads() {
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("moved");
            let at = d.join("sf");
            let away = d.join("away");
            let (l, file) = bind_unix(&at, 0o600).unwrap();
            std::fs::rename(&at, &away).unwrap();
            std::fs::create_dir(&at).unwrap();
            remove_unix(&file);
            assert!(at.exists(), "removed the directory now at the path");
            assert!(!unix_socket_path(&away).exists(), "left its own socket");
            drop(l);
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// A directory of this user's with mode 0700, as a server killed by a signal leaves
        /// it with its dead socket, is taken back: the dead socket is replaced by a live one.
        #[test]
        fn a_directory_left_behind_is_taken_back() {
            use std::os::unix::fs::MetadataExt;
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("left");
            let at = d.join("sf");
            std::fs::create_dir(&at).unwrap();
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o700)).unwrap();
            dead_socket(&unix_socket_path(&at));
            let refused = std::os::unix::net::UnixStream::connect(unix_socket_path(&at))
                .unwrap_err()
                .raw_os_error();
            assert_eq!(
                refused,
                Some(libc::ECONNREFUSED),
                "the socket left behind is dead"
            );
            let (l, file) = bind_unix(&at, 0o600).unwrap();
            let now = std::fs::symlink_metadata(unix_socket_path(&at)).unwrap();
            assert_eq!(file.socket_id, Some((now.dev(), now.ino())));
            std::os::unix::net::UnixStream::connect(unix_socket_path(&at)).unwrap();
            drop(l);
            remove_unix(&file);
            assert!(!at.exists());
            std::fs::create_dir(&at).unwrap();
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o700)).unwrap();
            let (l, file) = bind_unix(&at, 0o600).expect("an empty directory of ours");
            drop(l);
            remove_unix(&file);
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// In a directory that could be taken back, a socket something listens on is left
        /// alone, and anything at `s` that isn't a socket is too; each refusal names it.
        #[test]
        fn what_is_in_the_way_in_a_directory_of_ours_is_left_alone() {
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("in-the-way");
            let at = d.join("sf");
            let s = unix_socket_path(&at);
            std::fs::create_dir(&at).unwrap();
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o700)).unwrap();
            let live = std::os::unix::net::UnixListener::bind(&s).unwrap();
            let e = bind_unix(&at, 0o600).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists, "{e}");
            assert!(
                e.to_string().contains(&format!(
                    "{} is in the way (a socket something listens on)",
                    s.display()
                )),
                "{e}"
            );
            std::os::unix::net::UnixStream::connect(&s).expect("the live socket is gone");
            drop(live);
            std::fs::remove_file(&s).unwrap();
            for what in ["a file", "a directory", "a symlink"] {
                match what {
                    "a file" => std::fs::write(&s, b"x").unwrap(),
                    "a directory" => std::fs::create_dir(&s).unwrap(),
                    _ => std::os::unix::fs::symlink("/tmp", &s).unwrap(),
                }
                let e = bind_unix(&at, 0o600).unwrap_err();
                assert!(
                    e.to_string()
                        .contains(&format!("{} is in the way ({what}, owner uid", s.display())),
                    "{what}: {e}"
                );
                assert!(std::fs::symlink_metadata(&s).is_ok(), "{what} was removed");
                let _ = std::fs::remove_file(&s);
                let _ = std::fs::remove_dir(&s);
            }
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// An existing directory of ours is taken only with mode 0700 exactly.
        #[test]
        fn a_directory_of_ours_with_another_mode_is_refused() {
            use std::os::unix::fs::MetadataExt;
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("mode-0750");
            let at = d.join("sf");
            std::fs::create_dir(&at).unwrap();
            for mode in [0o750, 0o710, 0o701, 0o500, 0o2750, 0o4700, 0o1700, 0o6700] {
                std::fs::set_permissions(&at, std::fs::Permissions::from_mode(mode)).unwrap();
                let e = bind_unix(&at, 0o600).unwrap_err();
                assert!(
                    e.to_string().contains(&format!(
                        "is in the way (a directory, owner uid {}, mode {mode:04o})",
                        unsafe { libc::geteuid() }
                    )),
                    "{mode:o}: {e}"
                );
                assert_eq!(std::fs::metadata(&at).unwrap().mode() & 0o7777, mode);
            }
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// Shutdown stops the socket accepting before its name goes: reached through a
        /// second name (a hard link) while the server's listener is still open, it refuses
        /// the connection once the removal has run.
        #[test]
        fn removal_stops_the_socket_accepting_before_the_name_goes() {
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("stop-first");
            let at = d.join("sf");
            let (l, file) = bind_unix(&at, 0o600).unwrap();
            let held = at.join("held");
            std::fs::hard_link(unix_socket_path(&at), &held).unwrap();
            std::os::unix::net::UnixStream::connect(&held).expect("listening before");
            remove_unix(&file);
            assert!(!unix_socket_path(&at).exists());
            let e = std::os::unix::net::UnixStream::connect(&held).unwrap_err();
            assert_eq!(e.raw_os_error(), Some(libc::ECONNREFUSED), "{e}");
            drop(l);
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// A path through procfs (here /proc/self/cwd, which resolves differently for each
        /// process) is refused, naming /proc, and nothing is made.
        #[test]
        fn a_path_through_procfs_is_refused() {
            let rt = runtime();
            let _guard = rt.enter();
            let name = format!("sf-through-procfs-{}", std::process::id());
            let at = Path::new("/proc/self/cwd").join(&name);
            let e = bind_unix(&at, 0o600).unwrap_err();
            assert!(e.to_string().contains("/proc is on procfs"), "{e}");
            assert!(!Path::new(&name).exists(), "{name} was made");
        }

        /// A socket of ours at `s` that can't be probed (mode 0400: connecting needs
        /// write permission) is in the way and named, not replaced.
        #[test]
        fn a_socket_that_cant_be_probed_is_left_alone() {
            if unsafe { libc::geteuid() } == 0 {
                eprintln!("skipped: root connects to a 0400 socket");
                return;
            }
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("unprobed");
            let at = d.join("sf");
            let s = unix_socket_path(&at);
            std::fs::create_dir(&at).unwrap();
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o700)).unwrap();
            drop(std::os::unix::net::UnixListener::bind(&s).unwrap());
            std::fs::set_permissions(&s, std::fs::Permissions::from_mode(0o400)).unwrap();
            let e = bind_unix(&at, 0o600).unwrap_err();
            assert!(
                e.to_string().contains(&format!(
                    "{} is in the way (a socket that can't be probed",
                    s.display()
                )),
                "{e}"
            );
            assert!(s.exists());
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// A FUSE-type directory is judged by its mount's line in /proc/self/mountinfo:
        /// virtiofs and a FUSE mount of root's or ours are taken; another user's FUSE mount,
        /// one without an owner, any other type, a mount that isn't listed, a mountinfo that
        /// can't be read and a kernel without mount ids are refused, quoting what was read.
        #[test]
        fn a_fuse_type_directory_is_judged_by_its_mount() {
            let info = |l: &str| {
                Ok(format!("22 1 0:20 / / rw,relatime shared:1 - ext4 /dev/vda rw\n{l}\n30 22 0:5 / /proc rw - proc proc rw\n").into_bytes())
            };
            let virtiofs = "29 22 0:27 / /run/kata rw,relatime shared:9 - virtiofs kataShared rw";
            assert_eq!(judge_fuse_mount(Some(29), info(virtiofs), 1000), Ok(()));
            let fuse = |id: u32, ty: &str| {
                format!("29 22 0:41 / /mnt/x rw,nosuid,nodev,relatime shared:9 - {ty} src rw,user_id={id},group_id={id},allow_other")
            };
            for ty in ["fuse", "fuseblk", "fuse.bindfs", "fuse.sshfs"] {
                assert_eq!(
                    judge_fuse_mount(Some(29), info(&fuse(0, ty)), 1000),
                    Ok(()),
                    "{ty}"
                );
                assert_eq!(
                    judge_fuse_mount(Some(29), info(&fuse(1000, ty)), 1000),
                    Ok(()),
                    "{ty}"
                );
                let e = judge_fuse_mount(Some(29), info(&fuse(1001, ty)), 1000).unwrap_err();
                assert!(
                    e.starts_with("is on a FUSE mount of user 1001"),
                    "{ty}: {e}"
                );
                assert!(e.contains("user_id=1001"), "{ty}: {e}");
            }
            let no_owner = "29 22 0:41 / /mnt/x rw - fuse.x src rw,allow_other";
            let e = judge_fuse_mount(Some(29), info(no_owner), 1000).unwrap_err();
            assert!(e.contains("owner can't be read"), "{e}");
            let other = "29 22 0:41 / /mnt/x rw - ceph src rw";
            let e = judge_fuse_mount(Some(29), info(other), 1000).unwrap_err();
            assert!(e.contains("neither virtiofs nor FUSE"), "{e}");
            let e = judge_fuse_mount(Some(31), info(virtiofs), 1000).unwrap_err();
            assert!(
                e.contains("its mount 31 isn't in /proc/self/mountinfo"),
                "{e}"
            );
            let e = judge_fuse_mount(Some(2), info(virtiofs), 1000).unwrap_err();
            assert!(
                e.contains("its mount 2 isn't"),
                "a prefix of an id isn't the id: {e}"
            );
            let e = judge_fuse_mount(Some(29), Err("/proc: Permission denied".into()), 1000)
                .unwrap_err();
            assert!(
                e.contains("can't be looked up: /proc: Permission denied"),
                "{e}"
            );
            let e = judge_fuse_mount(None, info(virtiofs), 1000).unwrap_err();
            assert!(e.contains("no mount id"), "{e}");
            let garbled = "29 22 0:41 / /mnt/x rw fuse src";
            let e = judge_fuse_mount(Some(29), info(garbled), 1000).unwrap_err();
            assert!(e.contains(&format!("its mount reads \"{garbled}\"")), "{e}");
        }

        /// The real /proc/self/mountinfo is read through the checked procfs, and the mount
        /// of / is in it.
        #[test]
        fn mountinfo_is_read_from_procfs() {
            let real = std::fs::read("/proc/self/mountinfo").unwrap();
            assert_eq!(
                read_proc_self(Path::new("/proc"), "mountinfo", 16 << 20).unwrap(),
                real
            );
            let root = open_at(None, c"/", libc::O_PATH | libc::O_DIRECTORY).unwrap();
            let id = mount_id(&root).expect("a mount id for /").to_string();
            assert!(real
                .split(|b| *b == b'\n')
                .any(|l| l.split(|b| *b == b' ').next() == Some(id.as_bytes())));
        }

        /// A directory of ours left with mode 02700 (made under a setgid parent and left
        /// before its mode was set) is taken back like a 0700 one.
        #[test]
        fn a_setgid_directory_left_behind_is_taken_back() {
            use std::os::unix::fs::MetadataExt;
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("left-setgid");
            let at = d.join("sf");
            std::fs::create_dir(&at).unwrap();
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o2700)).unwrap();
            assert_eq!(std::fs::metadata(&at).unwrap().mode() & 0o7777, 0o2700);
            dead_socket(&unix_socket_path(&at));
            let (l, file) = bind_unix(&at, 0o600).expect("a 02700 directory of ours");
            std::os::unix::net::UnixStream::connect(unix_socket_path(&at)).unwrap();
            drop(l);
            remove_unix(&file);
            std::fs::remove_dir_all(&d).unwrap();
        }

        #[test]
        fn a_second_server_on_the_path_is_turned_away() {
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("second");
            let at = d.join("sf");
            let (l, file) = bind_unix(&at, 0o600).unwrap();
            let e = bind_unix(&at, 0o600).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists, "{e}");
            assert!(e.to_string().contains("another server is using it"), "{e}");
            std::os::unix::net::UnixStream::connect(unix_socket_path(&at)).unwrap();
            drop(l);
            remove_unix(&file);
            let (l, file) = bind_unix(&at, 0o600).unwrap();
            drop(l);
            remove_unix(&file);
            std::fs::remove_dir_all(&d).unwrap();
        }

        #[test]
        fn servers_starting_together_get_one_socket() {
            let d = dir("race");
            for round in 0..20 {
                let at = d.join(format!("s{round}"));
                let go = Arc::new(std::sync::Barrier::new(6));
                let (tx, rx) = std::sync::mpsc::channel();
                let threads: Vec<_> = (0..6)
                    .map(|_| {
                        let (go, tx, at) = (go.clone(), tx.clone(), at.clone());
                        std::thread::spawn(move || {
                            let rt = runtime();
                            let _guard = rt.enter();
                            go.wait();
                            let r = bind_unix(&at, 0o600);
                            let won = r.as_ref().is_ok_and(|(_, f)| {
                                use std::os::unix::fs::MetadataExt;
                                let m = std::fs::symlink_metadata(unix_socket_path(&at)).unwrap();
                                f.socket_id == Some((m.dev() as _, m.ino() as _))
                            });
                            tx.send((r.is_ok(), won)).unwrap();
                            // Hold on until everyone has tried.
                            std::thread::sleep(Duration::from_millis(300));
                            drop(r);
                        })
                    })
                    .collect();
                drop(tx);
                let results: Vec<_> = rx.iter().collect();
                for t in threads {
                    t.join().unwrap();
                }
                let ok = results.iter().filter(|r| r.0).count();
                assert_eq!(ok, 1, "round {round}: {results:?}");
                assert!(
                    results.iter().any(|r| r.1),
                    "round {round}: the path isn't the winner's"
                );
            }
            std::fs::remove_dir_all(&d).unwrap();
        }

        fn max_path() -> usize {
            unsafe { std::mem::zeroed::<libc::sockaddr_un>() }
                .sun_path
                .len()
                - 1
        }

        #[test]
        fn a_path_too_long_for_a_socket_is_refused_up_front() {
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("long");
            // `<dir>/s`: the directory's name plus 2 bytes, after `<d>/`.
            let base = d.as_os_str().len() + 1;
            let at = d.join("a".repeat(max_path() + 1 - base - 2));
            assert_eq!(unix_socket_path(&at).as_os_str().len(), max_path() + 1);
            let e = bind_unix(&at, 0o600).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{e}");
            assert!(e.to_string().contains("too long for a unix socket"), "{e}");
            assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
            let at = d.join("a".repeat(max_path() - base - 2));
            let (l, file) = bind_unix(&at, 0o600).expect("the longest path that fits");
            std::os::unix::net::UnixStream::connect(unix_socket_path(&at)).unwrap();
            drop((l, file));
            std::fs::remove_dir_all(&d).unwrap();
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn an_inherited_acl_is_cleared() {
            use std::os::unix::ffi::OsStrExt;
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("acl");
            let c = |p: &std::path::Path| std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
            // A default ACL (version 2): user::rwx, user:nobody:rwx, group::---, mask::rwx, other::---.
            let mut acl = 2u32.to_le_bytes().to_vec();
            for (tag, perm, id) in [
                (0x01u16, 7u16, u32::MAX),
                (0x02, 7, 65534),
                (0x04, 0, u32::MAX),
                (0x10, 7, u32::MAX),
                (0x20, 0, u32::MAX),
            ] {
                acl.extend(tag.to_le_bytes());
                acl.extend(perm.to_le_bytes());
                acl.extend(id.to_le_bytes());
            }
            let set = unsafe {
                libc::setxattr(
                    c(&d).as_ptr(),
                    c"system.posix_acl_default".as_ptr(),
                    acl.as_ptr().cast(),
                    acl.len(),
                    0,
                )
            };
            assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
            let has = |p: &std::path::Path, name: &std::ffi::CStr| unsafe {
                libc::getxattr(c(p).as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) >= 0
            };
            let plain = d.join("plain");
            std::fs::create_dir(&plain).unwrap();
            assert!(has(&plain, c"system.posix_acl_access"), "no ACL to inherit");
            let at = d.join("sf");
            let (l, file) = bind_unix(&at, 0o660).unwrap();
            for (p, name) in [
                (at.clone(), c"system.posix_acl_default"),
                (at.clone(), c"system.posix_acl_access"),
                (unix_socket_path(&at), c"system.posix_acl_access"),
            ] {
                assert!(!has(&p, name), "{} kept {name:?}", p.display());
            }
            drop((l, file));
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// A listener bound but refused by tokio's registration (an exhausted epoll watch
        /// limit, say) leaves neither the socket nor the directory: the socket was on
        /// record before the registration, and the next start on the path works.
        #[test]
        fn a_failed_registration_leaves_nothing_behind() {
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("registration");
            let at = d.join("sf");
            REGISTRATION_FAILS.with(|f| f.set(true));
            let e = bind_unix(&at, 0o600).unwrap_err();
            assert!(e.to_string().contains("registration"), "{e}");
            assert!(!at.exists(), "{} left behind", at.display());
            let (l, file) = bind_unix(&at, 0o600).expect("a start after it");
            drop(l);
            remove_unix(&file);
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// The bind sets the working directory and the umask for a moment; afterwards both
        /// are what they were (the directory by identity), whether it succeeded or failed
        /// at the bind, at the first look at the socket or at the listen. A failure leaves
        /// nothing behind, and the path takes the next start. When the `fchdir` back fails,
        /// that is the error, named even after an earlier failure; the umask is restored
        /// all the same. Run on a thread with its own working directory and umask, as the
        /// binary's bind runs alone.
        #[test]
        fn the_bind_restores_the_working_directory_and_umask_on_every_path() {
            let d = dir("restore");
            let base = d.clone();
            std::thread::spawn(move || {
                cvt(unsafe { libc::unshare(libc::CLONE_FS) }).unwrap();
                unsafe { libc::umask(0o027) };
                std::env::set_current_dir(&base).unwrap();
                let here = || {
                    let st = std::fs::metadata(".").unwrap();
                    use std::os::unix::fs::MetadataExt;
                    (st.dev(), st.ino())
                };
                let umask = || unsafe {
                    let u = libc::umask(0);
                    libc::umask(u);
                    u
                };
                let before = (here(), umask());
                let cases: [&[&'static str]; 7] = [
                    &[],
                    &["bind"],
                    &["stat"],
                    &["listen"],
                    &["return"],
                    &["bind", "return"],
                    &["listen", "return"],
                ];
                for (i, fail) in cases.into_iter().enumerate() {
                    let at = base.join(format!("r{i}"));
                    FAIL_AT.with(|f| f.set(fail.to_vec()));
                    let r = bind_unix_std(&at, 0o600);
                    let returned = !fail.contains(&"return");
                    assert_eq!(umask(), before.1, "{fail:?}");
                    assert_eq!(
                        here() == before.0,
                        returned,
                        "{fail:?}: the working directory"
                    );
                    match fail {
                        [] => {
                            let (l, file) = r.unwrap();
                            assert!(at.join("s").exists());
                            drop(l);
                            remove_unix(&file);
                        }
                        steps => {
                            let e = r.unwrap_err().to_string();
                            for step in steps.iter().filter(|s| **s != "return") {
                                assert!(e.contains(&format!("injected: {step} failed")), "{e}");
                            }
                            assert_eq!(
                                e.contains("could not return to the working directory"),
                                !returned,
                                "{e}"
                            );
                        }
                    }
                    std::env::set_current_dir(&base).unwrap();
                    assert!(!at.exists(), "{fail:?}: {} left behind", at.display());
                    let (l, file) = bind_unix_std(&at, 0o600).expect("the next start");
                    drop(l);
                    remove_unix(&file);
                    assert_eq!((here(), umask()), before, "{fail:?}: the next start");
                }
            })
            .join()
            .unwrap();
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// Only the server's own uid is let in.
        #[test]
        fn only_the_servers_own_uid_is_admitted() {
            assert!(admits(1000, 1000));
            assert!(admits(0, 0));
            assert!(!admits(1001, 1000));
            assert!(!admits(0, 1000));
            assert!(!admits(65534, 1000));
        }

        /// Only the full identity map, as the kernel writes it, is accepted.
        #[test]
        fn only_the_full_identity_uid_map_is_accepted() {
            assert!(is_identity_uid_map(b"         0          0 4294967295\n"));
            assert!(is_identity_uid_map(b"0 0 4294967295\n"));
            for map in [
                &b""[..],
                b"\n",
                b"0 0 4294967295",
                b"0 0 4294967295\n\n",
                b"0 0 4294967294\n",
                b"0 1000 1\n",
                b"0 100000 65536\n",
                b"1000 1000 1\n",
                b"0 0 4294967295\n0 0 4294967295\n",
                b"0 0 1000\n1000 1000 4294966295\n",
                b"0 0 4294967295 0\n",
                b"0 0\n",
                b"+0 0 4294967295\n",
                b"0\t0\t4294967295\n",
                b"00 0 4294967295\n",
                b"0 0 4294967296\n",
                b"0 0 04294967295\n",
            ] {
                assert!(!is_identity_uid_map(map), "{}", map.escape_ascii());
            }
        }

        /// A namespace with another map is refused, and the refusal quotes what was read,
        /// cut when long.
        #[test]
        fn a_refusal_quotes_the_uid_map() {
            assert_eq!(quote_bytes(b"0 1000 1\n"), "\"0 1000 1\\n\"");
            let long = b"0 1000 1\n".repeat(100);
            let q = quote_bytes(&long);
            assert!(q.ends_with("(the first 200 of 900 bytes)"), "{q}");
        }

        /// The real procfs gives this process's own uid_map, whatever it is here.
        #[test]
        fn the_uid_map_is_read_from_procfs() {
            let real = std::fs::read("/proc/self/uid_map").unwrap();
            assert_eq!(read_uid_map(Path::new("/proc")).unwrap(), real);
            assert_eq!(
                uid_map_is_identity(Path::new("/proc")).is_ok(),
                is_identity_uid_map(&real)
            );
        }

        /// A directory that isn't procfs is refused, even one laid out like it, holding the
        /// identity map; so is a symlink to the real /proc and a path that doesn't exist.
        #[test]
        fn a_uid_map_not_on_procfs_is_refused() {
            let d = std::env::temp_dir().join(format!("sf-fake-proc-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(d.join("self")).unwrap();
            std::fs::write(d.join("self/uid_map"), "0 0 4294967295\n").unwrap();
            let e = uid_map_is_identity(&d).unwrap_err();
            assert!(e.contains("is not procfs"), "{e}");
            let link = d.join("proc-link");
            std::os::unix::fs::symlink("/proc", &link).unwrap();
            let e = uid_map_is_identity(&link).unwrap_err();
            assert!(e.contains("cannot read"), "{e}");
            let e = uid_map_is_identity(&d.join("missing")).unwrap_err();
            assert!(e.contains("cannot read"), "{e}");
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// The first look at the socket after the bind fails (as an EIO would make it):
        /// with no identity on record, the socket is unlinked by name in the directory held
        /// open, the directory goes too, and the path takes the next start.
        #[test]
        fn a_stat_failure_right_after_the_bind_leaves_nothing_behind() {
            let rt = runtime();
            let _guard = rt.enter();
            let d = dir("stat");
            let at = d.join("sf");
            FAIL_AT.with(|f| f.set(vec!["stat"]));
            let e = bind_unix(&at, 0o600).unwrap_err();
            assert!(e.to_string().contains("injected: stat failed"), "{e}");
            assert!(!at.exists(), "{} left behind", at.display());
            let (l, file) = bind_unix(&at, 0o600).expect("a start after it");
            drop(l);
            remove_unix(&file);
            std::fs::remove_dir_all(&d).unwrap();
        }
    }

    /// The whole router for `app(hub, read_only, None)`, served on a loopback port.
    async fn served(read_only: bool) -> u16 {
        serve(app(&Hub::new(), read_only, None)).await
    }

    /// The whole router for `s`, served on a loopback port.
    async fn serve(s: AppState) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, router(s)).await.unwrap() });
        port
    }

    /// The status and the body of a request, with JSON when `json` is set.
    async fn ask(port: u16, method: &str, target: &str, json: &str) -> (u16, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let req = format!(
            "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
             Content-Type: application/json\r\nx-starfold-upload: 1\r\nContent-Length: {}\r\n\r\n{json}",
            json.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8_lossy(&buf).into_owned();
        let status = text
            .split(' ')
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        let body = text
            .split_once("\r\n\r\n")
            .map_or("", |(_, b)| b)
            .to_string();
        (status, body)
    }

    /// A file asked for with more headers (each ending in \r\n): its status, head and body.
    async fn page(port: u16, path: &str, more: &str) -> (u16, String, Vec<u8>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let req =
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n{more}\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        let end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let body = buf.split_off(end + 4);
        let head = String::from_utf8(buf).unwrap();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        (status, head, body)
    }

    /// A header of a response's head, "none" without it.
    fn value(head: &str, name: &str) -> String {
        let mut lines = head.lines().filter_map(|l| l.split_once(": "));
        let found = lines.find(|(n, _)| *n == name);
        found.map_or("none", |(_, v)| v).to_string()
    }

    /// Status, ETag, content type and length of the body of a file asked for with
    /// `If-None-Match: have`.
    async fn load(port: u16, path: &str, have: &str) -> (u16, String, String, usize) {
        let (status, head, body) = page(port, path, &format!("If-None-Match: {have}\r\n")).await;
        assert_eq!(value(&head, "cache-control"), "no-cache", "{path}");
        if status == 304 {
            assert_eq!(value(&head, "content-length"), "none", "{path}");
        }
        let (etag, ctype) = (value(&head, "etag"), value(&head, "content-type"));
        (status, etag, ctype, body.len())
    }

    #[tokio::test]
    async fn a_page_file_the_browser_has_is_not_sent_again() {
        let port = served(false).await;
        let js = "text/javascript";
        for (path, of) in [
            ("/client.js", js),
            ("/worker.js", js),
            ("/dav1d.js", js),
            ("/dav1d.wasm", "application/wasm"),
            ("/audio.js", js),
            ("/mic.js", js),
            ("/inter.woff2", "font/woff2"),
            ("/", "text/html; charset=utf-8"),
            ("/index.html", "text/html; charset=utf-8"),
            ("/favicon.ico", "image/x-icon"),
        ] {
            let (status, etag, ctype, len) = load(port, path, "\"of another build\"").await;
            assert_eq!((status, ctype.as_str()), (200, of), "{path}");
            // The test state's page and icon are empty.
            let empty = matches!(path, "/" | "/index.html" | "/favicon.ico");
            assert_eq!(len == 0, empty, "{path}: {len}");
            // A proxy that compresses makes it weak.
            for have in [etag.clone(), format!("W/{etag}")] {
                let again = load(port, path, &have).await;
                assert_eq!(again, (304, etag.clone(), "none".into(), 0), "{path}");
            }
        }
    }

    #[tokio::test]
    async fn a_browser_that_takes_gzip_gets_the_same_file_gzipped() {
        let mut state = app(&Hub::new(), false, None);
        state.index = index_html("a <title>");
        let port = serve(state).await;
        let takes = "Accept-Encoding: gzip, deflate\r\n";
        for path in [
            "/",
            "/client.js",
            "/worker.js",
            "/dav1d.js",
            "/dav1d.wasm",
            "/audio.js",
            "/mic.js",
        ] {
            let (_, head, plain) = page(port, path, "").await;
            assert_eq!(value(&head, "content-encoding"), "none", "{path}");
            assert_eq!(value(&head, "vary"), "accept-encoding", "{path}");
            let (_, zhead, gzip) = page(port, path, takes).await;
            assert_eq!(value(&zhead, "content-encoding"), "gzip", "{path}");
            assert_eq!(value(&zhead, "vary"), "accept-encoding", "{path}");
            let ctype = value(&head, "content-type");
            assert_eq!(value(&zhead, "content-type"), ctype, "{path}");
            assert!(gzip.len() < plain.len(), "{path}");
            let mut back = Vec::new();
            let mut unzip = flate2::read::GzDecoder::new(&gzip[..]);
            std::io::Read::read_to_end(&mut unzip, &mut back).unwrap();
            assert!(back == plain, "{path}");
            let have = |h: &str| format!("If-None-Match: {}\r\n", value(h, "etag"));
            let (plain, gzip) = (have(&head), have(&zhead));
            let (status, again, _) = page(port, path, &format!("{takes}{gzip}")).await;
            assert_eq!(status, 304, "{path}");
            assert_eq!(value(&again, "vary"), "accept-encoding", "{path}");
            assert_eq!(value(&again, "content-encoding"), "none", "{path}");
            // The other form is not the one it has, as after an upgrade.
            let (status, head, _) = page(port, path, &format!("{takes}{plain}")).await;
            let coding = value(&head, "content-encoding");
            assert_eq!((status, coding.as_str()), (200, "gzip"), "{path}");
            assert_eq!(page(port, path, &gzip).await.0, 200, "{path}");
        }
        let (_, _, html) = page(port, "/", "").await;
        assert!(String::from_utf8(html)
            .unwrap()
            .contains("<title>a &lt;title&gt;</title>"));
        for path in ["/inter.woff2", "/favicon.ico"] {
            let (_, head, _) = page(port, path, takes).await;
            assert_eq!(value(&head, "content-encoding"), "none", "{path}");
        }
    }

    #[tokio::test]
    async fn a_script_is_kept_for_good_only_under_the_hash_of_its_content() {
        let mut state = app(&Hub::new(), false, None);
        state.index = index_html("{{client.js}}");
        let port = serve(state).await;
        let (_, head, html) = page(port, "/", "").await;
        let html = String::from_utf8(html).unwrap();
        assert!(html.contains("<title>{{client.js}}</title>"));
        assert_eq!(value(&head, "cache-control"), "no-cache");
        let cache = |head: &str| value(head, "cache-control");
        let keep = "private, max-age=31536000, immutable";
        let mut names = Vec::new();
        for file in ["client.js", "worker.js"] {
            let (_, _, plain) = page(port, &format!("/{file}"), "").await;
            let v = version(&plain);
            let name = format!("{file}?v={v}");
            for query in [format!("v={v}"), format!("a=b&v={v}"), format!("v={v}&a")] {
                let path = format!("/{file}?{query}");
                let (status, head, body) = page(port, &path, "").await;
                assert_eq!((status, cache(&head).as_str()), (200, keep), "{path}");
                assert!(body == plain, "{path}");
                let have = format!("If-None-Match: {}\r\n", value(&head, "etag"));
                let (status, head, _) = page(port, &path, &have).await;
                assert_eq!((status, cache(&head).as_str()), (304, keep), "{path}");
                let takes = "Accept-Encoding: gzip\r\n";
                let (_, head, _) = page(port, &path, takes).await;
                assert_eq!(cache(&head), keep, "{path}");
                assert_eq!(value(&head, "content-encoding"), "gzip", "{path}");
                assert_eq!(value(&head, "vary"), "accept-encoding", "{path}");
            }
            // Another build's name, a query that a proxy has cut or changed, or none.
            for query in [
                "?v=0123456789abcdef".to_string(),
                "?v=".into(),
                "?".into(),
                String::new(),
                format!("?v={}", &v[..15]),
                format!("?v={v}0"),
                format!("?V={v}"),
                format!("?v%3D{v}"),
                format!("?x=v={v}"),
            ] {
                let path = format!("/{file}{query}");
                let (status, head, body) = page(port, &path, "").await;
                assert_eq!((status, cache(&head).as_str()), (200, "no-cache"), "{path}");
                assert!(body == plain, "{path}");
            }
            names.push(name);
        }
        let (client, worker) = (&names[0], &names[1]);
        let link = format!("<link id=\"worker\" rel=\"prefetch\" href=\"{worker}\" />");
        assert!(html.contains(&link), "{link}");
        let tag = format!("<script src=\"{client}\"></script>");
        assert!(html.contains(&tag), "{tag}");
        // Each name fits its own file only.
        let other = names[0].replace("client.js", "worker.js");
        let (_, swapped, _) = page(port, &format!("/{other}"), "").await;
        assert_eq!(cache(&swapped), "no-cache");
    }

    #[test]
    fn gzip_goes_only_to_who_names_it() {
        for (value, takes) in [
            ("gzip, deflate, br, zstd", true),
            ("br, GZIP", true),
            ("gzip;q=0.5", true),
            ("gzip; q=0", false),
            ("gzip;q=0.0, br", false),
            ("gzip;q=a", false),
            ("br, *", false),
            ("", false),
        ] {
            let mut h = HeaderMap::new();
            h.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(value));
            assert_eq!(takes_gzip(&h), takes, "{value}");
        }
        let mut two = HeaderMap::new();
        assert!(!takes_gzip(&two));
        two.append(header::ACCEPT_ENCODING, HeaderValue::from_static("br"));
        two.append(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        assert!(takes_gzip(&two));
    }

    #[tokio::test]
    async fn a_changed_page_file_is_sent_whole() {
        let file = |have: &HeaderMap, ctype, body: &'static str| {
            page_file(have, ctype, Bytes::from_static(body.as_bytes()), None)
        };
        let mut have = HeaderMap::new();
        let old = file(&have, "image/x-icon", "<svg/>");
        have.insert(header::IF_NONE_MATCH, old.headers()[header::ETAG].clone());
        let same = file(&have, "image/x-icon", "<svg/>");
        assert_eq!(same.status(), StatusCode::NOT_MODIFIED);
        for (ctype, body) in [("image/x-icon", "<new/>"), ("image/svg+xml", "<svg/>")] {
            let new = file(&have, ctype, body);
            assert_eq!(new.status(), StatusCode::OK, "{ctype} {body}");
            assert_eq!(new.headers()[header::CONTENT_TYPE], ctype);
            assert_ne!(new.headers()[header::ETAG], old.headers()[header::ETAG]);
            let got = axum::body::to_bytes(new.into_body(), 100).await.unwrap();
            assert_eq!(got, body);
        }
    }

    #[tokio::test]
    async fn a_read_only_server_refuses_recording_input_and_uploads() {
        let port = served(true).await;
        for (method, target, body) in [
            ("POST", "/record/start", ""),
            ("POST", "/record/stop?id=1", ""),
            ("GET", "/record?seconds=1", ""),
            ("POST", "/input", r#"{"type":"click","x":1,"y":1}"#),
            ("PUT", "/files/upload?name=a", "x"),
        ] {
            let (status, text) = ask(port, method, target, body).await;
            assert_eq!(status, 403, "{method} {target}: {text}");
            assert!(
                text.contains("\"read_only\":true"),
                "{method} {target}: {text}"
            );
        }
        assert_eq!(ask(port, "GET", "/healthz", "").await.0, 200);
    }

    #[tokio::test]
    async fn without_the_flag_no_recording_starts() {
        let hub = Hub::new();
        let mut s = app(&hub, false, None);
        let flags = crate::parse_args(["--port".to_string(), "6901".to_string()]);
        s.recorder = crate::recorder_from_args(&flags, &hub).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, router(s)).await.unwrap() });
        for (method, target) in [
            ("POST", "/record/start"),
            ("GET", "/record?seconds=1"),
            ("POST", "/record/stop?id=1"),
        ] {
            let (status, text) = ask(port, method, target, "").await;
            assert_eq!(status, 403, "{method} {target}: {text}");
            assert!(text.contains("\"recording\":false"), "{text}");
        }
        assert!(hub.clients.lock().is_empty(), "nothing joined the stream");
    }

    #[tokio::test]
    async fn a_recording_stops_only_with_the_id_it_was_given() {
        let port = served(false).await;
        let (status, text) = ask(port, "POST", "/record/start", "").await;
        assert_eq!(status, 200, "{text}");
        for guess in ["1", "0", "2"] {
            let (status, text) = ask(port, "POST", &format!("/record/stop?id={guess}"), "").await;
            assert_eq!(status, 404, "id {guess}: {text}");
        }
    }

    #[tokio::test]
    async fn a_recording_stopped_with_its_id_returns_its_clip_once() {
        let hub = Hub::new();
        hub.width.store(64, Ordering::Relaxed);
        hub.height.store(32, Ordering::Relaxed);
        let mut s = app(&hub, false, None);
        s.recorder = crate::record::Recorder::new(
            hub.clone(),
            Duration::from_secs(30),
            true,
            crate::record::default_dir(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, router(s)).await.unwrap() });
        let (status, text) = ask(port, "POST", "/record/start", "").await;
        assert_eq!(status, 200, "{text}");
        let started: serde_json::Value = serde_json::from_str(&text).unwrap();
        let id = started["id"].as_str().unwrap().to_string();
        // Three H.264 access units as the encode thread hands them out: a keyframe with SPS
        // and PPS, then two more frames.
        hub.taps.set_cohort(1);
        let mut key = vec![0x01, 1, 0, 0, 0, 1];
        key.resize(16, 0);
        key.extend_from_slice(&[
            0, 0, 0, 1, 0x67, 100, 0, 40, 0xac, 0, 0, 0, 1, 0x68, 0xee, 0, 0, 0, 1, 0x65, 0xaa,
        ]);
        let mut delta = vec![0x01, 0, 0, 0, 0, 2];
        delta.resize(16, 0);
        delta.extend_from_slice(&[0, 0, 0, 1, 0x41, 0xbb]);
        let mut seen = crate::record::tap::Seen::default();
        for frame in [&key, &delta, &delta] {
            let msg = Bytes::copy_from_slice(frame);
            let from = crate::record::tap::Source {
                cohort: 1,
                codec: crate::encoder::Codec::H264,
                size: (64, 32),
            };
            hub.taps
                .offer(&mut seen, from, frame[1] == 1, Instant::now(), &[msg]);
        }
        let stop = format!("/record/stop?id={id}");
        let (status, clip) = ask(port, "POST", &stop, "").await;
        assert_eq!(status, 200, "{clip}");
        assert!(clip.len() > 100, "a clip of {} bytes", clip.len());
        assert_eq!(clip.get(4..8), Some("ftyp"), "an MP4");
        assert!(clip.contains("moov") && clip.contains("mdat"));
        let (status, text) = ask(port, "POST", &stop, "").await;
        assert_eq!(status, 404, "a second stop: {text}");
    }
}
