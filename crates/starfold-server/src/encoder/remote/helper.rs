//! The helper process: the only place a driver is loaded and called to stream. It serves one
//! session, one request at a time ([`super::proto`]): requests on stdin, replies on stdout,
//! frames read from the server's section. A device that stops answering is reported and the
//! helper leaves at once, closing nothing; the server ends the rest.

use super::proto::{Open, Reply, Request, Unit};
use crate::encoder::hw::sample_config;
use crate::encoder::{
    Backend, EncodeError, EncodeOptions, EncoderConfig, FrameView, RateConfig, VideoEncoder,
};
use std::io::{Read, Write};

/// A session a helper serves.
pub trait Served: VideoEncoder {
    const BACKEND: Backend;
    /// Whether it runs LowPower, where the driver says.
    fn low_power(&self) -> Option<bool>;
    /// What is worth a line in the log once it is open.
    fn note(&self) -> Option<String> {
        None
    }
    /// The device hung, failed or was lost: nothing of the session may be freed.
    fn stopped(&self) -> bool {
        false
    }
    /// Whether `e` says so, from a session that never opened.
    fn stops(_: &EncodeError) -> bool {
        false
    }
}

/// The most a request may be: they carry fields, never pictures.
const MAX_REQUEST: usize = 4096;

/// The pictures the server shares: `slots` slots of `slot` bytes each.
pub trait Frames {
    fn bytes(&self) -> &[u8];
}

/// Exit codes.
pub const DONE: i32 = 0;
pub const BAD_REQUEST: i32 = 2;
pub const STOPPED_EXIT: i32 = 3;

fn read_request(input: &mut impl Read) -> Result<Option<Request>, String> {
    let mut head = [0u8; 4];
    match input.read_exact(&mut head) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(format!("reading a request: {e}")),
    }
    let len = u32::from_le_bytes(head) as usize;
    if len == 0 || len > MAX_REQUEST {
        return Err(format!("a {len}-byte request"));
    }
    let mut body = vec![0u8; len];
    input
        .read_exact(&mut body)
        .map_err(|e| format!("reading a request: {e}"))?;
    Request::parse(&body).map(Some)
}

fn reply(output: &mut impl Write, r: &Reply) -> bool {
    output
        .write_all(&r.bytes())
        .and_then(|_| output.flush())
        .is_ok()
}

fn error<S: Served>(e: &EncodeError, stopped: bool) -> Reply {
    Reply::Error {
        stopped: stopped || S::stops(e),
        reason: e.0.clone(),
    }
}

/// Serves the server until its stdin closes; returns the exit code. `map` gives the frame
/// section `Open` names, `open` the session (and what it runs on) on the device `Open`
/// names.
pub fn serve<S: Served>(
    mut input: impl Read,
    mut output: impl Write,
    map: impl FnOnce(&Open) -> Result<Box<dyn Frames>, String>,
    open: impl FnOnce(&EncoderConfig, &Open) -> Result<(S, String), EncodeError>,
) -> i32 {
    let o = match read_request(&mut input) {
        Ok(Some(Request::Open(o))) => o,
        Ok(None) => return DONE,
        Ok(Some(_)) => {
            eprintln!("the first request was not Open");
            return BAD_REQUEST;
        }
        Err(e) => {
            eprintln!("{e}");
            return BAD_REQUEST;
        }
    };
    let (w, h) = (o.width as usize, o.height as usize);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let need = w * h + 2 * cw * ch;
    if o.width == 0 || o.height == 0 || o.slot_size as usize != need || o.slots == 0 {
        reply(
            &mut output,
            &Reply::Error {
                stopped: false,
                reason: format!(
                    "a {}x{} picture in {}-byte slots",
                    o.width, o.height, o.slot_size
                ),
            },
        );
        return BAD_REQUEST;
    }
    let frames = match map(&o) {
        Ok(f) => f,
        Err(reason) => {
            reply(
                &mut output,
                &Reply::Error {
                    stopped: false,
                    reason,
                },
            );
            return BAD_REQUEST;
        }
    };
    let mut cfg = sample_config(S::BACKEND, o.codec, o.width, o.height, o.fps);
    cfg.rate = RateConfig {
        max_kbps: o.rate.max_kbps,
        buf_kbit: o.rate.buf_kbit,
        fps: o.rate.fps,
        quality: o.rate.quality,
    };
    let mut session = match open(&cfg, &o) {
        Ok((s, name)) => {
            if let Some(note) = s.note() {
                eprintln!("{note}");
            }
            let opened = Reply::Opened {
                low_power: s.low_power(),
                holds_cap: s.holds_cap(),
                name,
            };
            if !reply(&mut output, &opened) {
                return DONE;
            }
            s
        }
        Err(e) => {
            let r = error::<S>(&e, false);
            reply(&mut output, &r);
            return match r {
                Reply::Error { stopped: true, .. } => STOPPED_EXIT,
                _ => BAD_REQUEST,
            };
        }
    };
    loop {
        let req = match read_request(&mut input) {
            Ok(Some(r)) => r,
            Ok(None) => return DONE,
            Err(e) => {
                eprintln!("{e}");
                return BAD_REQUEST;
            }
        };
        let r = match req {
            Request::Open(_) => {
                eprintln!("a second Open");
                return BAD_REQUEST;
            }
            Request::Frame { slot, pts, key } => {
                let bytes = frames.bytes();
                let start = slot as usize * need;
                let Some(pic) = (slot < o.slots)
                    .then(|| bytes.get(start..start + need))
                    .flatten()
                else {
                    eprintln!("a frame in slot {slot}, out of the section");
                    return BAD_REQUEST;
                };
                let f = FrameView {
                    width: o.width,
                    height: o.height,
                    y: &pic[..w * h],
                    u: &pic[w * h..w * h + cw * ch],
                    v: &pic[w * h + cw * ch..],
                    stride_y: w,
                    stride_uv: cw,
                };
                let opts = EncodeOptions {
                    pts_ms: pts,
                    force_keyframe: key,
                    ..Default::default()
                };
                match session.encode(&f, opts) {
                    Ok(aus) => Reply::Done {
                        slot,
                        units: aus
                            .into_iter()
                            .map(|a| Unit {
                                key: a.keyframe,
                                data: a.data,
                            })
                            .collect(),
                    },
                    Err(e) => error::<S>(&e, session.stopped()),
                }
            }
            Request::Rate(r) => {
                let rate = RateConfig {
                    max_kbps: r.max_kbps,
                    buf_kbit: r.buf_kbit,
                    fps: r.fps,
                    quality: r.quality,
                };
                match session.set_rate(rate) {
                    Ok(()) => Reply::RateSet,
                    Err(e) => error::<S>(&e, session.stopped()),
                }
            }
        };
        let stopped = matches!(r, Reply::Error { stopped: true, .. }) || session.stopped();
        let sent = reply(&mut output, &r);
        // A stopped session frees nothing, whether or not the reply got out: a picture still
        // on the GPU can reach its output buffer and descriptors.
        if stopped {
            std::mem::forget(session);
            return STOPPED_EXIT;
        }
        if !sent {
            return DONE;
        }
    }
}

/// [`serve`] on this process's stdin and stdout; whatever a driver prints goes to stderr.
/// Returns the exit code, or exits with it when the device stopped answering: nothing of the
/// session is closed then.
pub fn serve_here<S: Served>(
    open: impl FnOnce(&EncoderConfig, &Open) -> Result<(S, String), EncodeError>,
) -> i32 {
    struct Shared(super::proc::Mapped);
    impl Frames for Shared {
        fn bytes(&self) -> &[u8] {
            self.0.slice()
        }
    }
    #[cfg(unix)]
    if let Err(e) = leave_with_the_server() {
        eprintln!("no thread to watch the server with: {e}");
        return BAD_REQUEST;
    }
    let code = serve(
        std::io::stdin().lock(),
        crate::encoder::isolate::report_sink(),
        |o| {
            let len = o.slot_size as usize * o.slots as usize;
            super::proc::Mapped::open(o.section, len)
                .map(|m| Box::new(Shared(m)) as Box<dyn Frames>)
        },
        open,
    );
    if code == STOPPED_EXIT {
        crate::encoder::isolate::exit(code);
    }
    code
}

/// Ends this process once the server's end of its stdin is gone, a moment after a helper
/// that isn't stuck in the driver would have left by itself.
#[cfg(unix)]
fn leave_with_the_server() -> std::io::Result<()> {
    let watch = || {
        let mut stdin = libc::pollfd {
            fd: 0,
            events: 0,
            revents: 0,
        };
        while unsafe { libc::poll(&mut stdin, 1, -1) } < 1 {}
        std::thread::sleep(std::time::Duration::from_secs(1));
        unsafe { libc::_exit(DONE) }
    };
    std::thread::Builder::new()
        .name("helper-watch".into())
        .spawn(watch)
        .map(|_| ())
}

/// The helper's side, given the arguments after [`super::HELPER_FLAG`]: a backend's name and
/// what that backend takes. Returns the exit code.
pub fn main(args: &[String]) -> i32 {
    match args {
        #[cfg(target_os = "linux")]
        [b] if b == Backend::Vaapi.name() => crate::encoder::vaapi::helper_main(),
        [b] if b == Backend::Nvenc.name() => crate::encoder::nvenc::helper_main(),
        #[cfg(windows)]
        [b] if b == Backend::MediaFoundation.name() => crate::encoder::mf::helper_main(),
        #[cfg(all(windows, target_arch = "x86_64"))]
        [b, rest @ ..] if b == Backend::Qsv.name() => crate::encoder::qsv::helper_main(rest),
        _ => {
            eprintln!("{}: no such helper: {args:?}", super::HELPER_FLAG);
            BAD_REQUEST
        }
    }
}
