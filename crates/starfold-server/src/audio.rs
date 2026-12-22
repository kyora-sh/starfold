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
type SuccessCb = unsafe extern "C" fn(*mut c_void, c_int, *mut c_void);
type EventCb = unsafe extern "C" fn(*mut c_void, u32, u32, *mut c_void);
type SinkInputCb = unsafe extern "C" fn(*mut c_void, *const PaSinkInputInfo, c_int, *mut c_void);
type ServerInfoCb = unsafe extern "C" fn(*mut c_void, *const PaServerInfo, *mut c_void);
/// The start of pa_server_info.
#[repr(C)]
struct PaServerInfo {
    user_name: *const c_char,
    host_name: *const c_char,
    server_version: *const c_char,
    server_name: *const c_char,
}
/// The start of pa_sink_input_info, up to the last field read here.
#[repr(C)]
struct PaSinkInputInfo {
    index: u32,
    name: *const c_char,
    owner_module: u32,
    client: u32,
    sink: u32,
    sample_spec: PaSampleSpec,
    channel_map: [u32; 33],
    volume: [u32; 33],
    buffer_usec: u64,
    sink_usec: u64,
    resample_method: *const c_char,
    driver: *const c_char,
    mute: c_int,
    proplist: *mut c_void,
    corked: c_int,
}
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
        cb: SuccessCb,
        data: *mut c_void,
    ) -> *mut c_void;
    fn pa_context_get_server_info(
        c: *mut c_void,
        cb: ServerInfoCb,
        data: *mut c_void,
    ) -> *mut c_void;
    fn pa_context_get_sink_input_info_list(
        c: *mut c_void,
        cb: SinkInputCb,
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
    fn pa_stream_get_device_name(s: *mut c_void) -> *const c_char;
    fn pa_stream_peek(s: *mut c_void, data: *mut *const c_void, bytes: *mut usize) -> c_int;
    fn pa_stream_drop(s: *mut c_void) -> c_int;
    fn pa_stream_set_buffer_attr(
        s: *mut c_void,
        attr: *const PaBufferAttr,
        cb: SuccessCb,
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
/// Reads this long carry on while no program plays; one that starts is announced by an event.
const IDLE: usize = 10 * FRAME;
/// Silence for this long goes over to IDLE reads.
const QUIET_FRAMES: u32 = 200;

/// How long the reads should be: IDLE after QUIET_FRAMES of silence without a program that
/// could end it unannounced, otherwise LIVE.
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
    fn read(&self, playing: bool) -> usize {
        if self.silent >= QUIET_FRAMES && !playing {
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

/// The programs with a playback stream, as PulseAudio's callbacks report them.
struct Players {
    /// The server is PulseAudio itself. PipeWire answers the same calls, but it can play sound
    /// that no stream announces, and it holds a long read back until it is full.
    pulseaudio: Cell<bool>,
    /// Changes are being reported.
    subscribed: Cell<bool>,
    changed: Cell<bool>,
    started: Cell<bool>,
    /// One was not paused in the list being received.
    seen: Cell<bool>,
    /// One was not paused in the last whole list, or there is no such list.
    playing: Cell<bool>,
}

unsafe extern "C" fn sink_input_event(_: *mut c_void, event: u32, _: u32, players: *mut c_void) {
    let players = &*(players as *const Players);
    players.changed.set(true);
    if event & EVENT_TYPE != EVENT_REMOVE {
        players.started.set(true);
    }
}

unsafe extern "C" fn sink_input_listed(
    _: *mut c_void,
    input: *const PaSinkInputInfo,
    end: c_int,
    players: *mut c_void,
) {
    let players = &*(players as *const Players);
    if end != 0 {
        players.playing.set(players.seen.take() || end < 0);
    } else if (*input).corked == 0 {
        players.seen.set(true);
    }
}

unsafe extern "C" fn server_known(_: *mut c_void, info: *const PaServerInfo, players: *mut c_void) {
    if !info.is_null() && !(*info).server_name.is_null() {
        let name = CStr::from_ptr((*info).server_name).to_string_lossy();
        (*(players as *const Players))
            .pulseaudio
            .set(!name.contains("PipeWire"));
    }
}

unsafe extern "C" fn subscribed(_: *mut c_void, ok: c_int, players: *mut c_void) {
    (*(players as *const Players)).subscribed.set(ok != 0);
}

unsafe extern "C" fn buffers_set(_: *mut c_void, ok: c_int, refused: *mut c_void) {
    if ok == 0 {
        (*(refused as *const Cell<bool>)).set(true);
    }
}

/// A recording of one PulseAudio source on this thread's own main loop.
struct Recording {
    main: *mut c_void,
    context: *mut c_void,
    stream: *mut c_void,
    players: Box<Players>,
    /// The server refused a change of the read length.
    refused: Box<Cell<bool>>,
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
            if main.is_null() {
                return Err(-1);
            }
            let mut r = Recording {
                main,
                context: pa_context_new(pa_mainloop_get_api(main), name.as_ptr()),
                stream: std::ptr::null_mut(),
                players: Box::new(Players {
                    pulseaudio: Cell::new(false),
                    subscribed: Cell::new(false),
                    changed: Cell::new(true),
                    started: Cell::new(false),
                    seen: Cell::new(false),
                    playing: Cell::new(true),
                }),
                refused: Box::new(Cell::new(false)),
                read: LIVE,
            };
            if r.context.is_null() {
                return Err(-1);
            }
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
            release(pa_context_get_server_info(
                r.context,
                server_known,
                r.data(),
            ));
            pa_context_set_subscribe_callback(r.context, Some(sink_input_event), r.data());
            release(pa_context_subscribe(
                r.context,
                SUBSCRIBE_SINK_INPUTS,
                subscribed,
                r.data(),
            ));
            Ok(r)
        }
    }

    fn data(&self) -> *mut c_void {
        &*self.players as *const Players as *mut c_void
    }

    /// Whether a program may be playing; asks for a new list after each change.
    fn playing(&self) -> bool {
        if self.players.changed.take() {
            self.players.playing.set(true);
            unsafe {
                release(pa_context_get_sink_input_info_list(
                    self.context,
                    sink_input_listed,
                    self.data(),
                ));
            }
        }
        let p = &self.players;
        p.playing.get() || !p.subscribed.get() || !p.pulseaudio.get() || !self.monitor()
    }

    /// Whether the device records what a sink plays, so that only a program can end its
    /// silence. The stream may have been moved since the last look.
    fn monitor(&self) -> bool {
        unsafe {
            let source = pa_stream_get_device_name(self.stream);
            !source.is_null() && CStr::from_ptr(source).to_bytes().ends_with(b".monitor")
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
            if pa_stream_get_state(self.stream) != STREAM_READY || self.refused.get() {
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
                if !data.is_null() {
                    let samples = std::slice::from_raw_parts(data as *const i16, bytes / 2);
                    pcm.extend_from_slice(samples);
                }
                if pa_stream_drop(self.stream) < 0 {
                    return Err(self.error());
                }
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
                    buffers_set,
                    &*self.refused as *const Cell<bool> as *mut c_void,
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
            if !self.context.is_null() {
                pa_context_disconnect(self.context);
                pa_context_unref(self.context);
            }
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
            let mut fixed = false;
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
                    if rec.players.started.take() || pcm.iter().any(|&s| s != 0) {
                        pacing.wake();
                    }
                    rec.set_read(pacing.read(rec.playing() || fixed));
                }
                fixed |= rec.refused.get();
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
        assert_eq!(p.read(false), LIVE);
        p.frame(true);
        assert_eq!(p.read(false), IDLE);
    }

    #[test]
    fn reads_stay_short_while_a_silent_program_plays() {
        let mut p = Pacing::default();
        (0..QUIET_FRAMES).for_each(|_| p.frame(true));
        assert_eq!(p.read(true), LIVE);
        assert_eq!(p.read(false), IDLE);
    }

    #[test]
    fn sound_or_a_program_starting_to_play_shortens_the_reads_at_once() {
        for sound in [true, false] {
            let mut p = Pacing::default();
            (0..QUIET_FRAMES).for_each(|_| p.frame(true));
            assert_eq!(p.read(false), IDLE);
            if sound {
                p.frame(false);
            } else {
                p.wake();
            }
            assert_eq!(p.read(false), LIVE);
        }
    }
}
