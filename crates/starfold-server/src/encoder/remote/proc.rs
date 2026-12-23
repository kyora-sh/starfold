//! A helper process and what the server shares with it: its stdin and stdout, read and
//! written without ever blocking, the shared section frames go through, and the means to
//! kill it. On Windows the helper is created inside a job object that kills it when the
//! server's handle closes, so it never outlives the server, and it inherits only its three
//! standard handles. On Linux it leads its own process group, inherits its standard
//! descriptors and the section's, and leaves by itself once the server's end of its stdin is
//! gone ([`super::helper`]).

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_micros(200);

/// A pipe end that never waits: `None` when nothing can be read or written right now.
pub trait Ready: Send {
    /// Lets a moment pass before the next read, returning before `until` if it can tell
    /// that there is something to read.
    fn wait(&self, _until: Instant) {
        std::thread::sleep(POLL);
    }
    /// Reads what is there: `Some(0)` at the end.
    fn read_ready(&mut self, buf: &mut [u8]) -> std::io::Result<Option<usize>>;
    /// Writes what fits: `None` when nothing does.
    fn write_ready(&mut self, buf: &[u8]) -> std::io::Result<Option<usize>>;
}

/// Why a request was not written.
#[derive(Debug, PartialEq)]
pub enum Unwritten {
    /// The helper stopped reading: it missed the deadline.
    Late,
    /// Its stdin is gone: it exited or closed it.
    Closed(String),
}

/// Writes all of `buf` before `until`, or fails: a helper that stops reading costs the
/// server this deadline and no more.
pub fn write_by(p: &mut dyn Ready, mut buf: &[u8], until: Instant) -> Result<(), Unwritten> {
    while !buf.is_empty() {
        match p.write_ready(buf) {
            Ok(Some(0)) => return Err(Unwritten::Closed("closed its stdin".into())),
            Ok(Some(n)) => buf = &buf[n..],
            Ok(None) if Instant::now() >= until => return Err(Unwritten::Late),
            Ok(None) => std::thread::sleep(POLL),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(Unwritten::Closed(format!("could not be written to ({e})"))),
        }
    }
    Ok(())
}

/// The helper, reaped at most once.
pub struct Proc {
    inner: Mutex<Inner>,
    pid: u32,
}

impl Proc {
    pub fn id(&self) -> u32 {
        self.pid
    }

    /// Kills the helper and whatever it started. Never waits.
    pub fn kill(&self) {
        let mut i = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !i.reaped {
            i.kill();
        }
    }

    /// Whether it has exited, reaping it if so. One that can't be waited for counts as
    /// still there.
    pub fn exited(&self) -> bool {
        let mut i = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !i.reaped && i.exited() {
            i.reaped = true;
        }
        i.reaped
    }
}

/// Kills every one of `procs` first, then reaps them all against one deadline, `grace`
/// away. Returns those still there after it: killed, but held in the kernel (a call stuck
/// in a driver); the caller keeps them.
pub fn end_all(procs: &[Arc<Proc>], grace: Duration) -> Vec<Arc<Proc>> {
    for p in procs {
        p.kill();
    }
    let end = Instant::now() + grace;
    let mut left: Vec<Arc<Proc>> = procs.to_vec();
    loop {
        left.retain(|p| !p.exited());
        if left.is_empty() || Instant::now() >= end {
            return left;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Why a helper didn't start, with any process that was started for it and is still
/// there after being killed: the caller keeps those, as it keeps any other.
pub struct NotStarted {
    pub why: String,
    pub left: Vec<Arc<Proc>>,
}

impl From<String> for NotStarted {
    fn from(why: String) -> NotStarted {
        NotStarted {
            why,
            left: Vec::new(),
        }
    }
}

/// The pipes the server holds: the helper's stdin and stdout.
pub struct Pipes {
    pub tx: Box<dyn Ready>,
    pub rx: Box<dyn Ready>,
}

#[cfg(all(unix, test))]
pub use unix::spawn;
#[cfg(unix)]
pub use unix::{spawn_helper, Mapped, Section};
#[cfg(windows)]
pub use win::{spawn_helper, Section};

#[cfg(unix)]
struct Inner {
    child: std::process::Child,
    reaped: bool,
}

#[cfg(unix)]
impl Inner {
    /// Kills the helper's process group, unless something else reaped the helper: its pid
    /// may be another process's by then.
    fn kill(&mut self) {
        use crate::encoder::isolate::{finished, lost};
        if finished(&mut self.child).is_err_and(|e| lost(&e)) {
            return;
        }
        if let Ok(pid) = libc::pid_t::try_from(self.child.id()) {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }

    fn exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd, RawFd};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    /// The longest one [`Ready::wait`] lasts, so that a give-up elsewhere is seen.
    const LOOK: Duration = Duration::from_millis(20);

    fn nonblocking(fd: i32) -> std::io::Result<()> {
        let ok = unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
        };
        if ok {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    struct Fd<T>(T);

    impl<T: Read + Write + Send + AsRawFd> Ready for Fd<T> {
        fn wait(&self, until: Instant) {
            let left = until.saturating_duration_since(Instant::now()).min(LOOK);
            let mut p = libc::pollfd {
                fd: self.0.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            unsafe { libc::poll(&mut p, 1, left.as_millis() as i32 + 1) };
        }

        fn read_ready(&mut self, buf: &mut [u8]) -> std::io::Result<Option<usize>> {
            match self.0.read(buf) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
                r => r.map(Some),
            }
        }

        fn write_ready(&mut self, buf: &[u8]) -> std::io::Result<Option<usize>> {
            match self.0.write(buf) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
                r => r.map(Some),
            }
        }
    }

    /// Stdin only writes and stdout only reads; each side of [`Fd`] needs both traits.
    struct WriteOnly(std::process::ChildStdin);
    struct ReadOnly(std::process::ChildStdout);

    impl AsRawFd for WriteOnly {
        fn as_raw_fd(&self) -> RawFd {
            self.0.as_raw_fd()
        }
    }

    impl AsRawFd for ReadOnly {
        fn as_raw_fd(&self) -> RawFd {
            self.0.as_raw_fd()
        }
    }

    impl Read for WriteOnly {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::Unsupported.into())
        }
    }

    impl Write for WriteOnly {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.0.flush()
        }
    }

    impl Read for ReadOnly {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(buf)
        }
    }

    impl Write for ReadOnly {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::Unsupported.into())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Starts `cmd` as a helper in a process group of its own.
    pub fn spawn(mut cmd: Command) -> Result<(Proc, Pipes), NotStarted> {
        cmd.process_group(0);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("the helper didn't start: {e}"))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("the helper has no pipes".to_string().into());
        };
        let pid = child.id();
        let proc = Proc {
            inner: Mutex::new(Inner {
                child,
                reaped: false,
            }),
            pid,
        };
        if let Err(e) = nonblocking(stdin.as_raw_fd()).and_then(|_| nonblocking(stdout.as_raw_fd()))
        {
            return Err(NotStarted {
                why: format!("the helper's pipes: {e}"),
                left: end_all(&[Arc::new(proc)], Duration::from_secs(2)),
            });
        }
        let pipes = Pipes {
            tx: Box::new(Fd(WriteOnly(stdin))),
            rx: Box::new(Fd(ReadOnly(stdout))),
        };
        Ok((proc, pipes))
    }

    /// Starts this executable as a helper for `backend` that keeps `section` open under the
    /// number [`Section::share`] gives. The running file itself is executed, so a helper is
    /// never another version's after an upgrade in place.
    pub fn spawn_helper(
        backend: crate::encoder::Backend,
        section: &Section,
    ) -> Result<(Proc, Pipes), NotStarted> {
        let fd = section.file.as_raw_fd();
        let mut cmd = Command::new("/proc/self/exe");
        cmd.arg0("starfold")
            .arg(super::super::HELPER_FLAG)
            .arg(backend.name());
        unsafe {
            cmd.pre_exec(move || match libc::fcntl(fd, libc::F_SETFD, 0) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            });
        }
        spawn(cmd)
    }

    fn map(fd: RawFd, len: usize, access: i32) -> Result<*mut u8, String> {
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len.max(1),
                access,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(format!(
                "no {len}-byte frame section: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(ptr.cast())
    }

    /// Shared memory the frames go through: an unnamed file, closed in every child but the
    /// helper, its size sealed so that no process can cut it under the server.
    pub struct Section {
        file: std::fs::File,
        ptr: *mut u8,
        len: usize,
    }

    unsafe impl Send for Section {}

    impl Section {
        pub fn new(len: usize) -> Result<Section, String> {
            let failed = |e: std::io::Error| format!("no {len}-byte frame section: {e}");
            let flags = libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING;
            let fd = unsafe { libc::memfd_create(c"starfold-frame".as_ptr(), flags) };
            if fd < 0 {
                return Err(failed(std::io::Error::last_os_error()));
            }
            let file = unsafe { std::fs::File::from_raw_fd(fd) };
            file.set_len(len.max(1) as u64).map_err(failed)?;
            let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
            if unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, seals) } != 0 {
                return Err(failed(std::io::Error::last_os_error()));
            }
            let ptr = map(fd, len, libc::PROT_READ | libc::PROT_WRITE)?;
            Ok(Section { file, ptr, len })
        }

        pub fn slice(&mut self) -> &mut [u8] {
            unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
        }

        /// The section's descriptor in a helper [`spawn_helper`] started with it.
        pub fn share(&self, _: &Proc) -> Result<u64, String> {
            Ok(self.file.as_raw_fd() as u64)
        }
    }

    impl Drop for Section {
        fn drop(&mut self) {
            unsafe {
                libc::munmap(self.ptr.cast(), self.len.max(1));
            }
        }
    }

    /// The helper's side of the section, mapped read-only.
    pub struct Mapped {
        ptr: *const u8,
        len: usize,
    }

    impl Mapped {
        pub fn open(fd: u64, len: usize) -> Result<Mapped, String> {
            let fd = RawFd::try_from(fd)
                .ok()
                .filter(|&fd| fd > 2)
                .ok_or_else(|| format!("descriptor {fd} is no frame section"))?;
            let file = unsafe { std::fs::File::from_raw_fd(fd) };
            let size = file
                .metadata()
                .map_err(|e| format!("the frame section: {e}"))?
                .len();
            if size < len as u64 {
                return Err(format!("a {size}-byte frame section, {len} bytes needed"));
            }
            let ptr = map(fd, len, libc::PROT_READ)?;
            Ok(Mapped { ptr, len })
        }

        pub fn slice(&self) -> &[u8] {
            unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
        }
    }

    impl Drop for Mapped {
        fn drop(&mut self) {
            unsafe {
                libc::munmap(self.ptr.cast_mut().cast(), self.len.max(1));
            }
        }
    }
}

/// `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`: the only handles the child inherits.
#[cfg(any(windows, test))]
pub const HANDLE_LIST: usize = 0x0002_0002;
/// `PROC_THREAD_ATTRIBUTE_JOB_LIST`: the jobs the child is created in (Windows 10 1607 /
/// Server 2016 and later).
#[cfg(any(windows, test))]
pub const JOB_LIST: usize = 0x0002_000D;
/// What a helper needs of Windows, said where it isn't there.
#[cfg(windows)]
pub const NEEDS: &str = "needs Windows 10 1607 / Server 2016 or later";

/// The attributes a helper is created with, as (attribute, value, size) for
/// UpdateProcThreadAttribute: its three standard handles as the only ones it inherits, and
/// its job, which it is a member of from creation on: there is no moment it exists outside
/// it, and no separate step that could put it there or fail to.
#[cfg(any(windows, test))]
pub fn attributes<H>(inherit: &[H; 3], job: &[H; 1]) -> [(usize, *const H, usize); 2] {
    [
        (
            HANDLE_LIST,
            inherit.as_ptr(),
            std::mem::size_of_val(inherit),
        ),
        (JOB_LIST, job.as_ptr(), std::mem::size_of_val(job)),
    ]
}

#[cfg(windows)]
struct Inner {
    process: std::os::windows::io::OwnedHandle,
    /// The job it was created in: ending the job ends it and whatever it started.
    job: std::os::windows::io::OwnedHandle,
    reaped: bool,
}

#[cfg(windows)]
impl Inner {
    fn kill(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        let job = HANDLE(self.job.as_raw_handle());
        if unsafe { windows::Win32::System::JobObjects::TerminateJobObject(job, 1) }.is_err() {
            unsafe { win::TerminateProcess(self.process.as_raw_handle(), 1) };
        }
    }

    fn exited(&mut self) -> bool {
        use std::os::windows::io::AsRawHandle;
        unsafe { win::WaitForSingleObject(self.process.as_raw_handle(), 0) == 0 }
    }
}

#[cfg(windows)]
mod win {
    //! CreateProcessW with an explicit handle list and job list, which
    //! `std::process::Command` doesn't offer, and the section calls. Prototypes as the
    //! Win32 documentation gives them.
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    type Handle = *mut c_void;
    type Bool = i32;

    #[repr(C)]
    struct SecurityAttributes {
        n_length: u32,
        security_descriptor: *mut c_void,
        inherit_handle: Bool,
    }

    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        reserved: *mut u16,
        desktop: *mut u16,
        title: *mut u16,
        x: u32,
        y: u32,
        x_size: u32,
        y_size: u32,
        x_count_chars: u32,
        y_count_chars: u32,
        fill_attribute: u32,
        flags: u32,
        show_window: u16,
        cb_reserved2: u16,
        reserved2: *mut u8,
        std_input: Handle,
        std_output: Handle,
        std_error: Handle,
    }

    #[repr(C)]
    struct StartupInfoExW {
        info: StartupInfoW,
        attribute_list: *mut c_void,
    }

    #[repr(C)]
    struct ProcessInformation {
        process: Handle,
        thread: Handle,
        process_id: u32,
        thread_id: u32,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(std::mem::size_of::<SecurityAttributes>() == 24);
        assert!(std::mem::size_of::<StartupInfoW>() == 104);
        assert!(std::mem::size_of::<StartupInfoExW>() == 112);
        assert!(std::mem::size_of::<ProcessInformation>() == 24);
    };

    const HANDLE_FLAG_INHERIT: u32 = 1;
    const PIPE_NOWAIT: u32 = 1;
    const STARTF_USESTDHANDLES: u32 = 0x100;
    const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x0008_0000;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const PAGE_READWRITE: u32 = 0x04;
    const FILE_MAP_WRITE: u32 = 0x02;
    pub const FILE_MAP_READ: u32 = 0x04;
    const ERROR_BROKEN_PIPE: i32 = 109;
    const ERROR_NO_DATA: i32 = 232;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreatePipe(
            read: *mut Handle,
            write: *mut Handle,
            sa: *const SecurityAttributes,
            size: u32,
        ) -> Bool;
        fn SetHandleInformation(h: Handle, mask: u32, flags: u32) -> Bool;
        fn SetNamedPipeHandleState(
            h: Handle,
            mode: *const u32,
            max: *const u32,
            timeout: *const u32,
        ) -> Bool;
        fn PeekNamedPipe(
            h: Handle,
            buf: *mut c_void,
            size: u32,
            read: *mut u32,
            avail: *mut u32,
            left: *mut u32,
        ) -> Bool;
        fn InitializeProcThreadAttributeList(
            list: *mut c_void,
            count: u32,
            flags: u32,
            size: *mut usize,
        ) -> Bool;
        fn UpdateProcThreadAttribute(
            list: *mut c_void,
            flags: u32,
            attribute: usize,
            value: *const c_void,
            size: usize,
            previous: *mut c_void,
            returned: *const usize,
        ) -> Bool;
        fn DeleteProcThreadAttributeList(list: *mut c_void);
        fn CreateProcessW(
            app: *const u16,
            cmdline: *mut u16,
            pa: *const c_void,
            ta: *const c_void,
            inherit: Bool,
            flags: u32,
            env: *const c_void,
            dir: *const u16,
            si: *const StartupInfoExW,
            pi: *mut ProcessInformation,
        ) -> Bool;
        pub fn TerminateProcess(process: Handle, code: u32) -> Bool;
        pub fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
        fn CreateFileMappingW(
            file: Handle,
            sa: *const c_void,
            protect: u32,
            high: u32,
            low: u32,
            name: *const u16,
        ) -> Handle;
        pub fn MapViewOfFile(
            mapping: Handle,
            access: u32,
            high: u32,
            low: u32,
            len: usize,
        ) -> *mut c_void;
        pub fn UnmapViewOfFile(base: *const c_void) -> Bool;
        fn DuplicateHandle(
            src_process: Handle,
            src: Handle,
            dst_process: Handle,
            dst: *mut Handle,
            access: u32,
            inherit: Bool,
            options: u32,
        ) -> Bool;
        fn GetCurrentProcess() -> Handle;
    }

    fn last(what: &str) -> String {
        format!("{what}: {}", std::io::Error::last_os_error())
    }

    fn owned(h: Handle) -> OwnedHandle {
        unsafe { OwnedHandle::from_raw_handle(h) }
    }

    /// An anonymous pipe: (read end, write end), both inheritable.
    fn pipe() -> Result<(OwnedHandle, OwnedHandle), String> {
        let sa = SecurityAttributes {
            n_length: std::mem::size_of::<SecurityAttributes>() as u32,
            security_descriptor: std::ptr::null_mut(),
            inherit_handle: 1,
        };
        let (mut r, mut w) = (std::ptr::null_mut(), std::ptr::null_mut());
        if unsafe { CreatePipe(&mut r, &mut w, &sa, 1 << 16) } == 0 {
            return Err(last("CreatePipe"));
        }
        Ok((owned(r), owned(w)))
    }

    fn keep_here(h: &OwnedHandle) -> Result<(), String> {
        if unsafe { SetHandleInformation(h.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(last("SetHandleInformation"));
        }
        Ok(())
    }

    /// The server's end of the helper's stdin: written without waiting (`PIPE_NOWAIT`).
    struct Tx(std::fs::File);
    /// The server's end of the helper's stdout: read only as far as `PeekNamedPipe` says.
    struct Rx(std::fs::File);

    impl Ready for Tx {
        fn read_ready(&mut self, _: &mut [u8]) -> std::io::Result<Option<usize>> {
            Err(std::io::ErrorKind::Unsupported.into())
        }

        fn write_ready(&mut self, buf: &[u8]) -> std::io::Result<Option<usize>> {
            match self.0.write(buf) {
                Ok(0) => Ok(None),
                Ok(n) => Ok(Some(n)),
                Err(e) if e.raw_os_error() == Some(ERROR_NO_DATA) => Ok(Some(0)),
                Err(e) => Err(e),
            }
        }
    }

    impl Ready for Rx {
        fn read_ready(&mut self, buf: &mut [u8]) -> std::io::Result<Option<usize>> {
            let mut avail = 0u32;
            let ok = unsafe {
                PeekNamedPipe(
                    self.0.as_raw_handle(),
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    &mut avail,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                let e = std::io::Error::last_os_error();
                return match e.raw_os_error() {
                    Some(ERROR_BROKEN_PIPE) => Ok(Some(0)),
                    _ => Err(e),
                };
            }
            if avail == 0 {
                return Ok(None);
            }
            let n = buf.len().min(avail as usize);
            self.0.read(&mut buf[..n]).map(Some)
        }

        fn write_ready(&mut self, _: &[u8]) -> std::io::Result<Option<usize>> {
            Err(std::io::ErrorKind::Unsupported.into())
        }
    }

    /// A job object that kills what is in it once its last handle, the server's, closes.
    fn job() -> Result<OwnedHandle, String> {
        use windows::Win32::System::JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        let job = unsafe { CreateJobObjectW(None, windows::core::PCWSTR::null()) }
            .map_err(|e| format!("no job object: {e}"))?;
        let owned_job = owned(job.0);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
        unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&limits).cast(),
                std::mem::size_of_val(&limits) as u32,
            )
        }
        .map_err(|e| format!("job object limits: {e}"))?;
        Ok(owned_job)
    }

    /// Forwards the helper's stderr to the log, a line at a time and bounded.
    fn forward(stderr: std::fs::File, backend: &'static str, pid: u32) {
        let _ = std::thread::Builder::new()
            .name("encoder-helper-log".into())
            .spawn(move || {
                use std::io::BufRead;
                let lines = std::io::BufReader::new(stderr.take(1 << 20)).lines();
                for line in lines.map_while(Result::ok).take(1000) {
                    let end = line.len().min(512);
                    let end = (0..=end)
                        .rev()
                        .find(|&i| line.is_char_boundary(i))
                        .unwrap_or(0);
                    log::warn!("{backend} helper {pid}: {}", &line[..end]);
                }
            });
    }

    /// Starts this executable as a helper for `backend` with `args` after its name,
    /// created inside a kill-on-close job (see [`super::attributes`]) and inheriting only
    /// its three pipe ends. Where Windows can't create a process in a job, there is no
    /// helper: it [`super::NEEDS`] a newer Windows.
    pub fn spawn_helper(
        backend: crate::encoder::Backend,
        args: &[&str],
    ) -> Result<(Proc, Pipes), NotStarted> {
        let backend = backend.name();
        let exe =
            std::env::current_exe().map_err(|e| format!("no path to this executable: {e}"))?;
        let exe = exe.to_string_lossy().into_owned();
        if exe.contains('"') {
            return Err(format!("{exe}: a path with a quote").into());
        }
        if args
            .iter()
            .any(|a| a.is_empty() || a.contains(['"', ' ', '\t']))
        {
            return Err(format!("helper arguments that need quoting: {args:?}").into());
        }
        let job = job()?;
        let (in_r, in_w) = pipe()?;
        let (out_r, out_w) = pipe()?;
        let (err_r, err_w) = pipe()?;
        for h in [&in_w, &out_r, &err_r] {
            keep_here(h)?;
        }
        let mode = PIPE_NOWAIT;
        if unsafe {
            SetNamedPipeHandleState(
                in_w.as_raw_handle(),
                &mode,
                std::ptr::null(),
                std::ptr::null(),
            )
        } == 0
        {
            return Err(last("SetNamedPipeHandleState").into());
        }
        let inherit: [Handle; 3] = [
            in_r.as_raw_handle(),
            out_w.as_raw_handle(),
            err_w.as_raw_handle(),
        ];
        let jobs: [Handle; 1] = [job.as_raw_handle()];
        let wanted = super::attributes(&inherit, &jobs);
        let mut size = 0usize;
        let n = wanted.len() as u32;
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), n, 0, &mut size) };
        let mut list = vec![0u64; size.div_ceil(8).max(1)];
        let attrs: *mut c_void = list.as_mut_ptr().cast();
        if unsafe { InitializeProcThreadAttributeList(attrs, n, 0, &mut size) } == 0 {
            return Err(last("InitializeProcThreadAttributeList").into());
        }
        for (attribute, value, len) in wanted {
            let updated = unsafe {
                UpdateProcThreadAttribute(
                    attrs,
                    0,
                    attribute,
                    value.cast(),
                    len,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            };
            if updated == 0 {
                let e = last("UpdateProcThreadAttribute");
                unsafe { DeleteProcThreadAttributeList(attrs) };
                return Err(if attribute == super::JOB_LIST {
                    format!("{} ({e})", super::NEEDS)
                } else {
                    e
                }
                .into());
            }
        }
        let si = StartupInfoExW {
            info: StartupInfoW {
                cb: std::mem::size_of::<StartupInfoExW>() as u32,
                reserved: std::ptr::null_mut(),
                desktop: std::ptr::null_mut(),
                title: std::ptr::null_mut(),
                x: 0,
                y: 0,
                x_size: 0,
                y_size: 0,
                x_count_chars: 0,
                y_count_chars: 0,
                fill_attribute: 0,
                flags: STARTF_USESTDHANDLES,
                show_window: 0,
                cb_reserved2: 0,
                reserved2: std::ptr::null_mut(),
                std_input: in_r.as_raw_handle(),
                std_output: out_w.as_raw_handle(),
                std_error: err_w.as_raw_handle(),
            },
            attribute_list: attrs,
        };
        let app: Vec<u16> = exe.encode_utf16().chain([0]).collect();
        let mut line = format!("\"{exe}\" {} {backend}", super::super::HELPER_FLAG);
        for a in args {
            line.push(' ');
            line.push_str(a);
        }
        let mut cmdline: Vec<u16> = line.encode_utf16().chain([0]).collect();
        let mut pi = ProcessInformation {
            process: std::ptr::null_mut(),
            thread: std::ptr::null_mut(),
            process_id: 0,
            thread_id: 0,
        };
        let created = unsafe {
            CreateProcessW(
                app.as_ptr(),
                cmdline.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW,
                std::ptr::null(),
                std::ptr::null(),
                &si,
                &mut pi,
            )
        };
        let created_err = (created == 0).then(|| {
            format!(
                "{} (a helper {}: it is created inside its job)",
                last("CreateProcessW"),
                super::NEEDS
            )
        });
        unsafe { DeleteProcThreadAttributeList(attrs) };
        drop(list);
        drop((in_r, out_w, err_w));
        if let Some(e) = created_err {
            return Err(e.into());
        }
        let process = owned(pi.process);
        drop(owned(pi.thread));
        let proc = Proc {
            inner: Mutex::new(Inner {
                process,
                job,
                reaped: false,
            }),
            pid: pi.process_id,
        };
        forward(std::fs::File::from(err_r), backend, pi.process_id);
        let pipes = Pipes {
            tx: Box::new(Tx(std::fs::File::from(in_w))),
            rx: Box::new(Rx(std::fs::File::from(out_r))),
        };
        Ok((proc, pipes))
    }

    /// An unnamed pagefile-backed section the frames go through; the helper gets a
    /// read-only handle to it.
    pub struct Section {
        handle: OwnedHandle,
        view: *mut u8,
        len: usize,
    }

    unsafe impl Send for Section {}

    impl Section {
        pub fn new(len: usize) -> Result<Section, String> {
            let invalid = -1isize as Handle;
            let h = unsafe {
                CreateFileMappingW(
                    invalid,
                    std::ptr::null(),
                    PAGE_READWRITE,
                    (len as u64 >> 32) as u32,
                    len as u32,
                    std::ptr::null(),
                )
            };
            if h.is_null() {
                return Err(last("CreateFileMappingW"));
            }
            let handle = owned(h);
            let view = unsafe { MapViewOfFile(h, FILE_MAP_WRITE, 0, 0, len) };
            if view.is_null() {
                return Err(last("MapViewOfFile"));
            }
            Ok(Section {
                handle,
                view: view.cast(),
                len,
            })
        }

        pub fn slice(&mut self) -> &mut [u8] {
            unsafe { std::slice::from_raw_parts_mut(self.view, self.len) }
        }

        /// The section's handle in `p`, read-only.
        pub fn share(&self, p: &Proc) -> Result<u64, String> {
            let i = p.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut out: Handle = std::ptr::null_mut();
            let ok = unsafe {
                DuplicateHandle(
                    GetCurrentProcess(),
                    self.handle.as_raw_handle(),
                    i.process.as_raw_handle(),
                    &mut out,
                    FILE_MAP_READ,
                    0,
                    0,
                )
            };
            if ok == 0 {
                return Err(last("DuplicateHandle"));
            }
            Ok(out as usize as u64)
        }
    }

    impl Drop for Section {
        fn drop(&mut self) {
            unsafe { UnmapViewOfFile(self.view.cast()) };
        }
    }
}

/// The helper's side of the section: mapped read-only from the handle the server gave it.
#[cfg(windows)]
pub struct Mapped {
    view: *const u8,
    len: usize,
}

#[cfg(windows)]
impl Mapped {
    pub fn open(handle: u64, len: usize) -> Result<Mapped, String> {
        let h = handle as usize as *mut std::ffi::c_void;
        let view = unsafe { win::MapViewOfFile(h, win::FILE_MAP_READ, 0, 0, len) };
        if view.is_null() {
            return Err(format!(
                "MapViewOfFile: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(Mapped {
            view: view.cast(),
            len,
        })
    }

    pub fn slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.view, self.len) }
    }
}

#[cfg(windows)]
impl Drop for Mapped {
    fn drop(&mut self) {
        unsafe { win::UnmapViewOfFile(self.view.cast()) };
    }
}
