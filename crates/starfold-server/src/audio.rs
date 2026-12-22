//! Desktop audio: PulseAudio monitor capture -> Opus (10 ms frames) -> clients.

use crate::hub::Hub;
use bytes::Bytes;
use std::cell::Cell;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[repr(C)]
struct PaSampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}
#[repr(C)]
struct PaBufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}
type StreamCb = unsafe extern "C" fn(*mut c_void, usize, *mut c_void);
type EventCb = unsafe extern "C" fn(*mut c_void, u32, u32, *mut c_void);
#[link(name = "pulse")]
extern "C" {
    fn pa_mainloop_new() -> *mut c_void;
    fn pa_mainloop_free(m: *mut c_void);
    fn pa_mainloop_get_api(m: *mut c_void) -> *mut c_void;
    fn pa_mainloop_prepare(m: *mut c_void, timeout_us: c_int) -> c_int;
    fn pa_mainloop_poll(m: *mut c_void) -> c_int;
    fn pa_mainloop_dispatch(m: *mut c_void) -> c_int;
    fn pa_context_new(api: *mut c_void, name: *const c_char) -> *mut c_void;
    fn pa_context_connect(
        c: *mut c_void,
        server: *const c_char,
        flags: c_int,
        spawn: *const c_void,
    ) -> c_int;
    fn pa_context_get_state(c: *mut c_void) -> c_int;
    fn pa_context_errno(c: *mut c_void) -> c_int;
    fn pa_context_set_subscribe_callback(c: *mut c_void, cb: Option<EventCb>, data: *mut c_void);
    fn pa_context_subscribe(
        c: *mut c_void,
        mask: c_int,
        cb: *const c_void,
        data: *mut c_void,
    ) -> *mut c_void;
    fn pa_context_disconnect(c: *mut c_void);
    fn pa_context_unref(c: *mut c_void);
    fn pa_stream_new(
        c: *mut c_void,
        name: *const c_char,
        ss: *const PaSampleSpec,
        map: *const c_void,
    ) -> *mut c_void;
    fn pa_stream_connect_record(
        s: *mut c_void,
        dev: *const c_char,
        attr: *const PaBufferAttr,
        flags: c_int,
    ) -> c_int;
    fn pa_stream_get_state(s: *mut c_void) -> c_int;
    fn pa_stream_peek(s: *mut c_void, data: *mut *const c_void, bytes: *mut usize) -> c_int;
    fn pa_stream_drop(s: *mut c_void) -> c_int;
    fn pa_stream_set_buffer_attr(
        s: *mut c_void,
        attr: *const PaBufferAttr,
        cb: Option<StreamCb>,
        data: *mut c_void,
    ) -> *mut c_void;
    fn pa_stream_disconnect(s: *mut c_void) -> c_int;
    fn pa_stream_unref(s: *mut c_void);
    fn pa_operation_unref(o: *mut c_void);
}
#[link(name = "opus")]
extern "C" {
    fn opus_encoder_create(
        fs: i32,
        channels: c_int,
        application: c_int,
        error: *mut c_int,
    ) -> *mut c_void;
    fn opus_encoder_ctl(st: *mut c_void, request: c_int, ...) -> c_int;
    fn opus_encode(
        st: *mut c_void,
        pcm: *const i16,
        frame_size: c_int,
        data: *mut u8,
        max: i32,
    ) -> i32;
}

const RATE: u32 = 48000;
const FRAME: usize = 480;

/// Reads this long carry the sound while something plays.
const LIVE: usize = FRAME;
/// Reads this long are enough to notice sound after silence; the viewer's jitter buffer
/// holds more than one of them.
const IDLE: usize = 10 * FRAME;
/// Silence for this long goes over to IDLE reads.
const QUIET_FRAMES: u32 = 200;

/// How long the reads should be: LIVE from the first sound, or from a program starting to
/// play, until QUIET_FRAMES of silence.
#[derive(Default)]
struct Pacing {
    silent: u32,
}

impl Pacing {
    fn frame(&mut self, silent: bool) {
        self.silent = if silent {
            self.silent.saturating_add(1)
        } else {
            0
        };
    }
    fn wake(&mut self) {
        self.silent = 0;
    }
    fn read(&self) -> usize {
        if self.silent >= QUIET_FRAMES {
            IDLE
        } else {
            LIVE
        }
    }
}

const CONTEXT_READY: c_int = 4;
const STREAM_READY: c_int = 2;
const ADJUST_LATENCY: c_int = 0x2000;
const SUBSCRIBE_SINK_INPUTS: c_int = 4;
const EVENT_TYPE: u32 = 0x30;
const EVENT_REMOVE: u32 = 0x20;

fn buffers(read: usize) -> PaBufferAttr {
    PaBufferAttr {
        maxlength: (IDLE * 4 * 8) as u32,
        tlength: u32::MAX,
        prebuf: u32::MAX,
        minreq: u32::MAX,
        fragsize: (read * 4) as u32,
    }
}

unsafe extern "C" fn sink_input_event(_: *mut c_void, event: u32, _: u32, started: *mut c_void) {
    if event & EVENT_TYPE != EVENT_REMOVE {
        (*(started as *const Cell<bool>)).set(true);
    }
}

/// A recording of one PulseAudio source on this thread's own main loop.
struct Recording {
    main: *mut c_void,
    context: *mut c_void,
    stream: *mut c_void,
    /// A program started or resumed playing since the last look.
    started: Box<Cell<bool>>,
    read: usize,
}

impl Recording {
    fn open(device: &CStr) -> Result<Self, c_int> {
        let name = c"starfold";
        let ss = PaSampleSpec {
            format: 3,
            rate: RATE,
            channels: 2,
        };
        unsafe {
            let main = pa_mainloop_new();
            let mut r = Recording {
                main,
                context: pa_context_new(pa_mainloop_get_api(main), name.as_ptr()),
                stream: std::ptr::null_mut(),
                started: Box::new(Cell::new(false)),
                read: LIVE,
            };
            if pa_context_connect(r.context, std::ptr::null(), 0, std::ptr::null()) < 0 {
                return Err(r.error());
            }
            r.until(CONTEXT_READY, |r| pa_context_get_state(r.context))?;
            r.stream = pa_stream_new(r.context, name.as_ptr(), &ss, std::ptr::null());
            if r.stream.is_null()
                || pa_stream_connect_record(
                    r.stream,
                    device.as_ptr(),
                    &buffers(LIVE),
                    ADJUST_LATENCY,
                ) < 0
            {
                return Err(r.error());
            }
            r.until(STREAM_READY, |r| pa_stream_get_state(r.stream))?;
            let started = &*r.started as *const Cell<bool> as *mut c_void;
            pa_context_set_subscribe_callback(r.context, Some(sink_input_event), started);
            release(pa_context_subscribe(
                r.context,
                SUBSCRIBE_SINK_INPUTS,
                std::ptr::null(),
                std::ptr::null_mut(),
            ));
            Ok(r)
        }
    }

    fn error(&self) -> c_int {
        unsafe { pa_context_errno(self.context) }
    }

    fn until(&self, ready: c_int, state: impl Fn(&Self) -> c_int) -> Result<(), c_int> {
        loop {
            match state(self) {
                s if s == ready => return Ok(()),
                s if s > ready => return Err(self.error()),
                _ => self.turn(-1)?,
            }
        }
    }

    /// Waits up to `timeout_us` (negative: no limit) for something from the server.
    fn turn(&self, timeout_us: c_int) -> Result<(), c_int> {
        let ok = unsafe {
            pa_mainloop_prepare(self.main, timeout_us) >= 0
                && pa_mainloop_poll(self.main) >= 0
                && pa_mainloop_dispatch(self.main) >= 0
        };
        ok.then_some(()).ok_or_else(|| self.error())
    }

    /// Appends what has been recorded to `pcm`, waiting up to half a second for it.
    fn read(&self, pcm: &mut Vec<i16>) -> Result<(), c_int> {
        self.turn(500_000)?;
        unsafe {
            if pa_stream_get_state(self.stream) != STREAM_READY {
                return Err(self.error());
            }
            loop {
                let (mut data, mut bytes) = (std::ptr::null(), 0);
                if pa_stream_peek(self.stream, &mut data, &mut bytes) < 0 {
                    return Err(self.error());
                }
                if bytes == 0 {
                    return Ok(());
                }
                let n = bytes / 2;
                if data.is_null() {
                    pcm.resize(pcm.len() + n, 0);
                } else {
                    pcm.extend_from_slice(std::slice::from_raw_parts(data as *const i16, n));
                }
                pa_stream_drop(self.stream);
            }
        }
    }

    fn set_read(&mut self, read: usize) {
        if read != self.read {
            self.read = read;
            unsafe {
                release(pa_stream_set_buffer_attr(
                    self.stream,
                    &buffers(read),
                    None,
                    std::ptr::null_mut(),
                ));
            }
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        unsafe {
            if !self.stream.is_null() {
                pa_stream_disconnect(self.stream);
                pa_stream_unref(self.stream);
            }
            pa_context_disconnect(self.context);
            pa_context_unref(self.context);
            pa_mainloop_free(self.main);
        }
    }
}

unsafe fn release(op: *mut c_void) {
    if !op.is_null() {
        pa_operation_unref(op);
    }
}

pub fn spawn(device: String, bitrate: i32, hub: Arc<Hub>) {
    std::thread::Builder::new()
        .name("audio".into())
        .spawn(move || {
            let mut err = 0;
            let enc = unsafe { opus_encoder_create(RATE as i32, 2, 2051, &mut err) };
            if enc.is_null() {
                log::error!("opus init failed: {err}");
                return;
            }
            unsafe { opus_encoder_ctl(enc, 4002, bitrate as c_int) };
            let device = CString::new(device).unwrap();
            let mut out = vec![0u8; 4000];
            let want = || {
                hub.clients
                    .lock()
                    .iter()
                    .any(|c| c.audio.load(Ordering::Relaxed))
            };
            loop {
                if !want() {
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                }
                let mut rec = match Recording::open(&device) {
                    Ok(r) => r,
                    Err(e) => {
                        log::warn!("pulse connect failed ({e}); retrying");
                        std::thread::sleep(Duration::from_secs(2));
                        continue;
                    }
                };
                log::info!("audio capture started");
                let mut pacing = Pacing::default();
                let mut pcm: Vec<i16> = Vec::with_capacity(IDLE * 2 * 2);
                let mut checked = Instant::now();
                loop {
                    if let Err(e) = rec.read(&mut pcm) {
                        log::warn!("pulse read failed ({e})");
                        break;
                    }
                    if checked.elapsed() >= Duration::from_millis(500) {
                        checked = Instant::now();
                        if !want() {
                            break;
                        }
                    }
                    let frames = pcm.as_chunks::<{ FRAME * 2 }>().0;
                    let whole = frames.len() * FRAME * 2;
                    for frame in frames {
                        let silent = frame.iter().all(|&s| s == 0);
                        pacing.frame(silent);
                        if silent {
                            continue;
                        }
                        let n = unsafe {
                            opus_encode(
                                enc,
                                frame.as_ptr(),
                                FRAME as c_int,
                                out.as_mut_ptr(),
                                out.len() as i32,
                            )
                        };
                        if n <= 0 {
                            continue;
                        }
                        let mut m = Vec::with_capacity(n as usize + 1);
                        m.push(0x02);
                        m.extend_from_slice(&out[..n as usize]);
                        let b = Bytes::from(m);
                        for c in hub.clients.lock().iter() {
                            if c.audio.load(Ordering::Relaxed) {
                                c.send_media(b.clone());
                            }
                        }
                    }
                    pcm.drain(..whole);
                    if rec.started.take() {
                        pacing.wake();
                    }
                    rec.set_read(pacing.read());
                }
                drop(rec);
                log::info!("audio capture stopped");
            }
        })
        .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_grow_only_after_two_seconds_of_silence() {
        let mut p = Pacing::default();
        for _ in 1..QUIET_FRAMES {
            p.frame(true);
        }
        assert_eq!(p.read(), LIVE);
        p.frame(true);
        assert_eq!(p.read(), IDLE);
    }

    #[test]
    fn sound_or_a_program_starting_to_play_shortens_the_reads_at_once() {
        for sound in [true, false] {
            let mut p = Pacing::default();
            (0..QUIET_FRAMES).for_each(|_| p.frame(true));
            assert_eq!(p.read(), IDLE);
            if sound {
                p.frame(false);
            } else {
                p.wake();
            }
            assert_eq!(p.read(), LIVE);
        }
    }
}
