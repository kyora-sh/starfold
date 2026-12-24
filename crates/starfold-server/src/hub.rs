//! Shared state between media producers (video/audio/cursor/clipboard) and websocket clients.

use crate::negotiate::{Choice, DecodeCap, Offer};
use bytes::Bytes;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// The close code and reason of a server that is shutting down (1012, service restart).
pub const RESTART_CLOSE: u16 = 1012;
pub const RESTART_REASON: &str = "server restarting";

pub enum Out {
    Bin(Bytes),
    Text(String),
    /// Closes the connection with this code and reason.
    Close(u16, &'static str),
}

/// Where [`Hub::send_first_hello_with`] is, with the generation of the hello it built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelloStep {
    /// Built, not yet enqueued.
    Built(u64),
    /// Enqueued, generation not yet read again.
    Sent(u64),
}

pub struct Inflight {
    pub id: u32,
    pub sent: Instant,
    pub bytes: usize,
    /// It waited in the page for the decoders, so its ack says nothing about the link.
    pub held: bool,
}

/// The protocol a client speaks: unknown until it sends `v,0|1` (protocol 1) or a
/// capability hello (protocol 2) first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Proto {
    #[default]
    Unknown,
    Legacy,
    V2,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    /// On no cohort.
    #[default]
    Idle,
    /// Sent a `codec` message; waiting for codec-ready.
    Announced(Instant),
    /// Gets the cohort's frames.
    Ready,
    /// Told that nothing the server streams decodes there.
    NoCodec,
}

/// Which cohort's frames a client gets, under which epoch. Changed only with the lock
/// held, and frames are sent with it held, so nothing of an old configuration is
/// queued after the message that replaces it.
#[derive(Default)]
pub struct Route {
    pub proto: Proto,
    /// Protocol 2: the decoder configurations of the client's last capability hello,
    /// and the offer generation they answer (none before its first answer is taken).
    pub caps: Vec<DecodeCap>,
    pub caps_gen: Option<u64>,
    pub cohort: Option<u64>,
    pub choice: Option<Choice>,
    /// Protocol 2: the configuration generation, one per `codec` message.
    pub epoch: u32,
    pub phase: Phase,
    /// Choices that failed on this client (codec-error or no codec-ready in time).
    pub rejected: Vec<Choice>,
    /// Protocol 2: the client keeps pictures that come before its codec-ready, so they
    /// follow the `codec` message at once.
    pub early: bool,
}

impl Route {
    /// Takes the client off its cohort: nothing more is sent to it until it is routed again.
    pub fn detach(&mut self) {
        self.cohort = None;
        self.choice = None;
        self.phase = Phase::Idle;
    }

    /// Whether the cohort's frames can go to this client (see [`Hub::cohort_clients`]).
    pub fn gets_frames(&self) -> bool {
        match (self.proto, self.phase) {
            (Proto::Legacy, _) | (Proto::V2, Phase::Ready) => true,
            (Proto::V2, Phase::Announced(_)) => self.early,
            _ => false,
        }
    }

    fn current(&self, epoch: u32) -> bool {
        self.proto == Proto::V2 && self.cohort.is_some() && self.epoch == epoch
    }
}

pub struct Client {
    pub id: u64,
    pub tx: mpsc::UnboundedSender<Out>,
    pub video: AtomicBool,
    pub audio: AtomicBool,
    pub inflight: Mutex<VecDeque<Inflight>>,
    /// When an ack last retired a frame in flight.
    pub acked_at: Mutex<Instant>,
    /// Smoothed min RTT (ms), from pings.
    pub min_rtt_ms: AtomicU32,
    /// Exponentially-weighted estimate of delivered bytes/sec, from acks.
    pub delivered: Mutex<RateEst>,
    pub needs_keyframe: AtomicBool,
    /// Has received a keyframe since (re)starting video.
    pub started: AtomicBool,
    pub delay: Mutex<DelayEst>,
    pub route: Mutex<Route>,
    /// The display's refresh rate from the capability hello (0: not said).
    pub hz: AtomicU32,
    /// Its decoder fell behind twice within 10 s.
    pub slow: AtomicBool,
    /// Where its video and audio go (media.rs). Locked after `route` when both are.
    pub media: Mutex<crate::media::Slot>,
    /// Counts its media offers, so only a connection with the latest one attaches.
    pub media_offer: AtomicU64,
    pub media_asks: crate::media::Asks,
    /// When its WebSocket last brought anything. The page answers a ping twice a second.
    pub heard_at: Mutex<Instant>,
    /// Its WebSocket answers but its QUIC connection does not (quic.rs): the pace and bitrate
    /// of the others don't follow its acknowledgements.
    pub quiet: AtomicBool,
    /// Where its QUIC datagrams go: to the loop that reads its WebSocket.
    pub datagrams: Mutex<Option<mpsc::Sender<Bytes>>>,
}

/// Send->ack delay tracking: `base` is the (slowly expiring) minimum, the excess over
/// it is queueing somewhere on the path (network buffers or a slow decoder).
pub struct DelayEst {
    pub base_ms: f64,
    pub base_at: Instant,
    pub queue_ms: f64,
}

pub struct RateEst {
    pub window_start: Instant,
    pub bytes: usize,
    pub rate_bps: f64,
}

impl Client {
    pub fn send(&self, m: Out) {
        let _ = self.tx.send(m);
    }

    /// Video or audio: on its media connection if it has one, else on its WebSocket, and
    /// nowhere once that has ended.
    pub fn send_media(&self, b: Bytes) {
        match &*self.media.lock() {
            crate::media::Slot::Tcp(l) | crate::media::Slot::Quic(l) => l.send(b),
            crate::media::Slot::Ws => self.send(Out::Bin(b)),
            crate::media::Slot::Closed => {}
        }
    }

    pub fn on_ack(&self, id: u32) {
        let mut q = self.inflight.lock();
        let mut acked = 0;
        let mut sample = None;
        let mut retired = false;
        while let Some(f) = q.front() {
            if wrapping_le(f.id, id) {
                retired = true;
                acked += f.bytes;
                crate::trace::emit(|| {
                    let now = crate::trace::wall_ms();
                    let sent = now - f.sent.elapsed().as_secs_f64() * 1000.0;
                    serde_json::json!({"e": "ack", "c": self.id, "f": f.id,
                        "sent": sent, "at": now, "own": f.id == id})
                });
                if f.id == id && !f.held {
                    sample = Some(f.sent.elapsed().as_secs_f64() * 1000.0);
                }
                q.pop_front();
            } else {
                break;
            }
        }
        drop(q);
        if retired {
            *self.acked_at.lock() = Instant::now();
        }
        if let Some(ms) = sample {
            let mut e = self.delay.lock();
            if ms < e.base_ms || e.base_at.elapsed().as_secs() >= 10 {
                e.base_ms = ms;
                e.base_at = Instant::now();
            }
            let qd = ms - e.base_ms;
            e.queue_ms = e.queue_ms * 0.7 + qd * 0.3;
        }
        let mut d = self.delivered.lock();
        d.bytes += acked;
        let el = d.window_start.elapsed().as_secs_f64();
        if el >= 0.5 {
            let r = d.bytes as f64 * 8.0 / el;
            d.rate_bps = if d.rate_bps == 0.0 {
                r
            } else {
                d.rate_bps * 0.6 + r * 0.4
            };
            d.bytes = 0;
            d.window_start = Instant::now();
        }
    }

    /// `v,0|1`. A client that sends it before any capability hello speaks protocol 1.
    pub fn set_video(&self, on: bool) {
        let mut r = self.route.lock();
        if r.proto == Proto::Unknown {
            r.proto = Proto::Legacy;
        }
        self.video.store(on, Ordering::Relaxed);
        if r.proto == Proto::V2 {
            // Turned back on, it gets a new epoch (its worker reset its decoders).
            r.detach();
        }
        if on {
            self.inflight.lock().clear();
            self.started.store(false, Ordering::Relaxed);
            self.needs_keyframe
                .store(r.proto == Proto::Legacy, Ordering::Relaxed);
        }
    }

    /// A capability hello answering offer generation `gen`: the client speaks protocol 2
    /// from now on and is negotiated afresh.
    pub fn caps_hello(&self, caps: Vec<DecodeCap>, gen: u64) {
        let mut r = self.route.lock();
        r.proto = Proto::V2;
        r.caps = caps;
        r.caps_gen = Some(gen);
        r.rejected.clear();
        r.detach();
        self.started.store(false, Ordering::Relaxed);
        self.needs_keyframe.store(false, Ordering::Relaxed);
    }

    /// A protocol 2 message other than an answer to the offers in force (one to offers
    /// that have since changed, one the server could not read, or any other protocol 2
    /// message, acted on or not): the client speaks protocol 2, so a later `v,1` does not
    /// make it protocol 1. It is negotiated once it
    /// answers the offers in force.
    pub fn speaks_v2(&self) {
        let mut r = self.route.lock();
        if r.proto == Proto::Unknown {
            r.proto = Proto::V2;
        }
    }

    /// The rate this viewer can show: None when it didn't say or can't keep up.
    pub fn display_hz(&self) -> Option<u32> {
        let hz = self.hz.load(Ordering::Relaxed);
        (hz > 0 && !self.slow.load(Ordering::Relaxed)).then_some(hz)
    }

    /// Setting up its decoders: what it was sent waits in the page, and it can't ack yet.
    pub fn sets_up(&self) -> bool {
        matches!(self.route.lock().phase, Phase::Announced(_))
    }

    /// codec-ready for `epoch`: false unless it is the epoch announced last. An early viewer
    /// goes on from the pictures it holds, and their time in flight starts now.
    pub fn codec_ready(&self, epoch: u32) -> bool {
        let mut r = self.route.lock();
        if !r.current(epoch) || !matches!(r.phase, Phase::Announced(_)) {
            return false;
        }
        r.phase = Phase::Ready;
        if r.early && self.started.load(Ordering::Relaxed) {
            for f in self.inflight.lock().iter_mut() {
                f.sent = Instant::now();
                f.held = true;
            }
            return true;
        }
        self.inflight.lock().clear();
        self.started.store(false, Ordering::Relaxed);
        self.needs_keyframe.store(true, Ordering::Relaxed);
        true
    }

    /// codec-error for `epoch`: the choice is never tried on this client again. Returns
    /// it, or None for a stale epoch.
    pub fn codec_error(&self, epoch: u32) -> Option<Choice> {
        let mut r = self.route.lock();
        if !r.current(epoch) {
            return None;
        }
        let c = r.choice?;
        if !r.rejected.contains(&c) {
            r.rejected.push(c);
        }
        r.detach();
        Some(c)
    }

    /// An ack: `a,<frame>` (protocol 1, `epoch` None) or one for `epoch`. Acks for an
    /// older configuration, or in the other protocol, are dropped.
    pub fn ack(&self, epoch: Option<u32>, frame: u32) -> bool {
        let r = self.route.lock();
        let ok = match epoch {
            None => r.proto == Proto::Legacy,
            Some(e) => r.current(e) && r.phase == Phase::Ready,
        };
        if ok {
            self.on_ack(frame);
        }
        ok
    }

    /// A keyframe request (`kf`, or one for `epoch`), on the same terms as `ack`.
    pub fn request_keyframe(&self, epoch: Option<u32>) -> bool {
        let r = self.route.lock();
        let ok = match epoch {
            None => r.proto == Proto::Legacy,
            Some(e) => r.current(e) && r.phase == Phase::Ready,
        };
        if ok {
            self.started.store(false, Ordering::Relaxed);
            self.needs_keyframe.store(true, Ordering::Relaxed);
        }
        ok
    }

    /// Frames in flight and age of the oldest unacknowledged one.
    pub fn backlog(&self) -> (usize, u128) {
        let q = self.inflight.lock();
        (
            q.len(),
            q.front().map(|f| f.sent.elapsed().as_millis()).unwrap_or(0),
        )
    }

    /// How long frames have been waiting with no ack retiring any of them: a slow link
    /// still acks, a hidden tab or dead socket doesn't.
    pub fn ack_silence_ms(&self) -> u128 {
        let (_, age) = self.backlog();
        age.min(self.acked_at.lock().elapsed().as_millis())
    }
}

/// A non-blocking, close-on-exec pipe for waking a thread that polls file descriptors
/// (`pipe2` with those flags, which macOS lacks).
#[cfg(unix)]
pub fn wake_pipe() -> nix::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use nix::fcntl::{fcntl, FcntlArg, FdFlag, OFlag};
    let (r, w) = nix::unistd::pipe()?;
    for fd in [&r, &w] {
        fcntl(fd, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
        fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    }
    Ok((r, w))
}

/// Something `wait_any` can wait for: a file descriptor on Unix, a handle on Windows.
#[cfg(unix)]
pub type Waitable<'a> = std::os::fd::BorrowedFd<'a>;
#[cfg(windows)]
pub type Waitable<'a> = std::os::windows::io::BorrowedHandle<'a>;

/// Wakes a thread blocked in `wait_any`: a pipe on Unix, an event on Windows.
pub struct Wake {
    #[cfg(unix)]
    r: std::os::fd::OwnedFd,
    #[cfg(unix)]
    w: std::os::fd::OwnedFd,
    #[cfg(windows)]
    event: std::os::windows::io::OwnedHandle,
}

impl Wake {
    #[cfg(unix)]
    pub fn new() -> std::io::Result<Self> {
        let (r, w) = wake_pipe()?;
        Ok(Wake { r, w })
    }

    #[cfg(windows)]
    pub fn new() -> std::io::Result<Self> {
        use std::os::windows::io::FromRawHandle;
        // Manual reset: signalled until drained, however many wakes came in between.
        let h = unsafe { windows::Win32::System::Threading::CreateEventW(None, true, false, None) }
            .map_err(std::io::Error::other)?;
        Ok(Wake {
            event: unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(h.0) },
        })
    }

    pub fn signal(&self) {
        #[cfg(unix)]
        let _ = nix::unistd::write(&self.w, &[1u8]);
        #[cfg(windows)]
        unsafe {
            use std::os::windows::io::AsRawHandle;
            let _ = windows::Win32::System::Threading::SetEvent(
                windows::Win32::Foundation::HANDLE(self.event.as_raw_handle()),
            );
        }
    }

    pub fn drain(&self) {
        #[cfg(unix)]
        {
            let mut buf = [0u8; 64];
            while matches!(nix::unistd::read(&self.r, &mut buf), Ok(n) if n > 0) {}
        }
        #[cfg(windows)]
        unsafe {
            use std::os::windows::io::AsRawHandle;
            let _ = windows::Win32::System::Threading::ResetEvent(
                windows::Win32::Foundation::HANDLE(self.event.as_raw_handle()),
            );
        }
    }

    pub fn waitable(&self) -> Waitable<'_> {
        #[cfg(unix)]
        return std::os::fd::AsFd::as_fd(&self.r);
        #[cfg(windows)]
        return std::os::windows::io::AsHandle::as_handle(&self.event);
    }
}

/// Blocks until one of `w` is ready or `timeout_ms` passes (negative: no timeout).
pub fn wait_any(w: &[Waitable], timeout_ms: i32) {
    #[cfg(unix)]
    {
        use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
        let mut p: Vec<PollFd> = w
            .iter()
            .map(|&fd| PollFd::new(fd, PollFlags::POLLIN))
            .collect();
        let _ = poll(
            &mut p,
            PollTimeout::try_from(timeout_ms).unwrap_or(PollTimeout::NONE),
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        let hs: Vec<HANDLE> = w.iter().map(|h| HANDLE(h.as_raw_handle())).collect();
        let ms = if timeout_ms < 0 {
            windows::Win32::System::Threading::INFINITE
        } else {
            timeout_ms as u32
        };
        unsafe { windows::Win32::System::Threading::WaitForMultipleObjects(&hs, false, ms) };
    }
}

fn wrapping_le(a: u32, b: u32) -> bool {
    b.wrapping_sub(a) < 0x8000_0000
}

#[derive(Default)]
pub struct Stats {
    pub captured: AtomicU64,
    pub encoded: AtomicU64,
    pub bytes: AtomicU64,
    pub encode_us: AtomicU64,
    pub grab_us: AtomicU64,
    pub convert_us: AtomicU64,
    pub flow_blocked: AtomicU64,
    pub paintovers: AtomicU64,
    /// Frames of a burst that came out, and their bytes.
    pub paintover_frames: AtomicU64,
    pub paintover_bytes: AtomicU64,
    pub keyframes: AtomicU64,
    pub refines: AtomicU64,
    pub damage_wait_us: AtomicU64,
    pub send_lat_us: AtomicU64,
}

pub struct Hub {
    pub clients: Mutex<Vec<Arc<Client>>>,
    /// Set with `clients` locked once the server shuts down: a viewer that joins later is
    /// closed at once.
    closing: AtomicBool,
    /// Set when the shutdown stops waiting for viewers: no more upgrades.
    sealed: AtomicBool,
    pub next_id: AtomicU64,
    pub stats: Stats,
    pub width: AtomicU32,
    pub height: AtomicU32,
    /// Encoded stripes as (y, height).
    pub stripes: Mutex<Vec<(u32, u32)>>,
    /// The rate controller's target (kbit/s), not a rate any encoder read back. A capped
    /// stream asks its encoders for it; with `--max-kbps 0` they are asked for no cap, while
    /// congestion can still lift this target from 0 to `--min-kbps` (the next raise puts it
    /// back to 0).
    pub target_kbps: AtomicU32,
    /// Last cursor message, replayed to new clients.
    pub cursor: Mutex<Option<Bytes>>,
    /// Wakes the capture thread (acks, joins, keyframe requests).
    pub waker: Wake,
    pub input: Mutex<Option<std::sync::mpsc::Sender<crate::input::InputEvent>>>,
    /// When a key press, a click or the wheel last went to the desktop, after when the input
    /// without a break before it began, and when a key did.
    pub input_at: Mutex<Option<(Instant, Instant)>>,
    pub key_at: Mutex<Option<Instant>>,
    pub last_clipboard: Mutex<Option<String>>,
    /// Desktop size a client asked for (dynamic resolution), applied by the video thread.
    pub resize_req: Mutex<Option<(u32, u32)>>,
    /// Largest desktop size (Some when dynamic resolution is on).
    pub resize_max: Mutex<Option<(u32, u32)>>,
    /// Server settings sent in every `hello` besides the geometry (audio, files, ...).
    pub hello_extra: Mutex<serde_json::Map<String, serde_json::Value>>,
    /// Screenshot requests, answered by the capture thread with the current screen.
    pub snapshots: Mutex<Vec<crate::record::SnapshotRequest>>,
    /// When each part of the screen last changed (`/wait`).
    pub activity: crate::wait::Activity,
    /// What the server can stream at the current size (`videoOffers` in the hello), and
    /// its generation: capability hellos for an older one are ignored.
    pub offers: Mutex<Vec<Offer>>,
    pub offer_gen: AtomicU64,
    /// Orders a generation bump against a first hello's check (a leaf lock: held only
    /// around that one bump or read, never with another lock or across an enqueue).
    gen_order: Mutex<()>,
    /// Viewers changed: the video thread routes them again.
    pub replan: AtomicBool,
    /// Test hook: the video thread treats the H.264 encoder as failed.
    pub fail_h264: AtomicBool,
    pub next_cohort: AtomicU64,
    /// The running encoder cohorts, for /stats.
    pub cohorts: Mutex<serde_json::Value>,
    /// `--encoder` and the encoder each codec streams from, for /stats.
    pub encoder: Mutex<serde_json::Value>,
    /// The backends turned off for this process and why ([`crate::encoder::turned_off`]; a
    /// fake in tests). Read when a hello is built and each time the video thread routes
    /// viewers.
    pub off: Mutex<Off>,
    /// Recordings, beside the viewers: the encode thread hands them the H.264 cohort's frames.
    pub taps: crate::record::Taps,
}

/// Where the video thread reads which backends are turned off.
pub type Off = Arc<dyn Fn() -> Vec<(crate::encoder::Backend, String)> + Send + Sync>;

impl Hub {
    pub fn new() -> Arc<Self> {
        Arc::new(Hub {
            clients: Mutex::new(Vec::new()),
            closing: AtomicBool::new(false),
            sealed: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
            stats: Stats::default(),
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
            target_kbps: AtomicU32::new(0),
            stripes: Mutex::new(Vec::new()),
            cursor: Mutex::new(None),
            waker: Wake::new().expect("wake"),
            input: Mutex::new(None),
            input_at: Mutex::new(None),
            key_at: Mutex::new(None),
            last_clipboard: Mutex::new(None),
            resize_req: Mutex::new(None),
            resize_max: Mutex::new(None),
            hello_extra: Mutex::new(serde_json::Map::new()),
            snapshots: Mutex::new(Vec::new()),
            activity: Default::default(),
            offers: Mutex::new(Vec::new()),
            offer_gen: AtomicU64::new(0),
            gen_order: Mutex::new(()),
            replan: AtomicBool::new(false),
            fail_h264: AtomicBool::new(false),
            next_cohort: AtomicU64::new(1),
            cohorts: Mutex::new(serde_json::Value::Array(Vec::new())),
            encoder: Mutex::new(serde_json::Value::Null),
            off: Mutex::new(Arc::new(crate::encoder::turned_off)),
            taps: Default::default(),
        })
    }

    pub fn wake(&self) {
        self.waker.signal();
    }

    pub fn drain_wake(&self) {
        self.waker.drain();
    }

    pub fn note_input(&self, ev: &crate::input::InputEvent) {
        self.note_input_at(ev, Instant::now());
    }

    pub fn note_input_at(&self, ev: &crate::input::InputEvent, now: Instant) {
        use crate::input::InputEvent::*;
        if matches!(
            ev,
            Key { down: true, .. } | Button { down: true, .. } | Scroll { .. } | ScrollPx { .. }
        ) {
            let mut at = self.input_at.lock();
            let first = at.map_or(now, |(first, last)| {
                match now.saturating_duration_since(last) < crate::video::INPUT_GAP {
                    true => first,
                    false => now,
                }
            });
            *at = Some((first, now));
        }
        if matches!(ev, Key { .. }) {
            *self.key_at.lock() = Some(now);
        }
    }

    /// The backends turned off now, and why.
    pub fn off(&self) -> Vec<(crate::encoder::Backend, String)> {
        let f = self.off.lock().clone();
        f()
    }

    /// Asks the video thread to route viewers again.
    pub fn replan(&self) {
        self.replan.store(true, Ordering::Release);
        self.wake();
    }

    pub fn add_client(&self, tx: mpsc::UnboundedSender<Out>) -> Arc<Client> {
        let c = Arc::new(Client {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            tx,
            video: AtomicBool::new(false),
            audio: AtomicBool::new(false),
            inflight: Mutex::new(VecDeque::new()),
            acked_at: Mutex::new(Instant::now()),
            min_rtt_ms: AtomicU32::new(0),
            delivered: Mutex::new(RateEst {
                window_start: Instant::now(),
                bytes: 0,
                rate_bps: 0.0,
            }),
            needs_keyframe: AtomicBool::new(true),
            started: AtomicBool::new(false),
            delay: Mutex::new(DelayEst {
                base_ms: f64::MAX,
                base_at: Instant::now(),
                queue_ms: 0.0,
            }),
            route: Mutex::new(Route::default()),
            hz: AtomicU32::new(0),
            slow: AtomicBool::new(false),
            media: Mutex::new(Default::default()),
            media_offer: AtomicU64::new(0),
            media_asks: Default::default(),
            heard_at: Mutex::new(Instant::now()),
            quiet: AtomicBool::new(false),
            datagrams: Mutex::new(None),
        });
        let mut clients = self.clients.lock();
        if self.closing.load(Ordering::Relaxed) {
            c.send(Out::Close(RESTART_CLOSE, RESTART_REASON));
        }
        clients.push(c.clone());
        drop(clients);
        c
    }

    pub fn remove_client(&self, id: u64) {
        self.clients.lock().retain(|c| c.id != id);
        crate::trace::gone(id);
        self.replan();
    }

    /// Queues 1012 (service restart) for every viewer, after what is already queued for
    /// it, and for each one that joins from now on; their input is ignored from now on.
    /// Called again, it does nothing.
    pub fn begin_close(&self) {
        let clients = self.clients.lock();
        if self.closing.swap(true, Ordering::Relaxed) {
            return;
        }
        for c in clients.iter() {
            c.send(Out::Close(RESTART_CLOSE, RESTART_REASON));
        }
    }

    pub fn closing(&self) -> bool {
        self.closing.load(Ordering::Relaxed)
    }

    /// Waits until every viewer is gone or `until`, whichever is first.
    pub async fn wait_closed(&self, until: tokio::time::Instant) {
        while tokio::time::Instant::now() < until && !self.clients.lock().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// No more upgrades: the WebSocket route answers 503 from now on.
    pub fn seal(&self) {
        self.sealed.store(true, Ordering::Relaxed);
    }

    pub fn sealed(&self) -> bool {
        self.sealed.load(Ordering::Relaxed)
    }

    pub fn video_clients(&self) -> Vec<Arc<Client>> {
        self.clients
            .lock()
            .iter()
            .filter(|c| c.video.load(Ordering::Relaxed))
            .cloned()
            .collect()
    }

    /// The `hello` message: current geometry plus the server's settings, and for
    /// protocol 2 clients the codecs on offer, without the backends that are off as it is
    /// built. `stripes` is the H.264 stream's layout.
    pub fn hello(&self) -> String {
        self.hello_gen().1
    }

    /// [`Hub::hello`] and the offer generation it carries (read once, for both). The
    /// generation is read first, then the offers it names, minus the backends off now.
    pub fn hello_gen(&self) -> (u64, String) {
        let gen = self.offer_gen.load(Ordering::Relaxed);
        let off: Vec<crate::encoder::Backend> = self.off().into_iter().map(|(b, _)| b).collect();
        let offers: Vec<Offer> = self
            .offers
            .lock()
            .iter()
            .filter(|o| !off.contains(&o.cand.backend))
            .cloned()
            .collect();
        let mut m = self.hello_extra.lock().clone();
        m.insert("t".into(), "hello".into());
        m.insert("w".into(), self.width.load(Ordering::Relaxed).into());
        m.insert("h".into(), self.height.load(Ordering::Relaxed).into());
        m.insert("stripes".into(), serde_json::json!(*self.stripes.lock()));
        m.insert("protocol".into(), crate::negotiate::PROTOCOL.into());
        m.insert("offer".into(), gen.into());
        m.insert("videoOffers".into(), serde_json::json!(offers));
        (gen, serde_json::Value::Object(m).to_string())
    }

    /// Sends a client that just connected its first hello, ending on the newest offer
    /// generation: the offers can change (a new screen size) between its registration
    /// and this, and the browser answers only the last hello it got.
    pub fn send_first_hello(&self, c: &Client) {
        self.send_first_hello_with(c, |_| {});
    }

    /// [`Hub::send_first_hello`], calling `step` at each point a test needs to reach.
    ///
    /// The generation is read AFTER each hello is enqueued, and another hello follows if
    /// it moved. The read holds `gen_order`, as [`Hub::next_offer_gen`]'s bump does: if
    /// this read's section comes first, our enqueue happens before the bump and so before
    /// the restart hello's enqueue, which lands later in the channel; if the bump's section
    /// comes first, this read sees the new generation and another hello follows.
    pub fn send_first_hello_with(&self, c: &Client, mut step: impl FnMut(HelloStep)) {
        loop {
            let (gen, hello) = self.hello_gen();
            step(HelloStep::Built(gen));
            c.send(Out::Text(hello));
            step(HelloStep::Sent(gen));
            let now = {
                let _order = self.gen_order.lock();
                self.offer_gen.load(Ordering::Relaxed)
            };
            if now == gen {
                return;
            }
        }
    }

    /// The next offer generation, for offers about to be sent to every client. The bump
    /// holds `gen_order`, as the read in [`Hub::send_first_hello_with`] does (see there),
    /// and releases it before any hello is enqueued.
    pub fn next_offer_gen(&self) -> u64 {
        let _order = self.gen_order.lock();
        self.offer_gen.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Whether a viewer's answer to the offers of generation `offer` is for the offers in
    /// force at `gen` (an answer that names none is taken).
    pub fn answers(offer: Option<u64>, gen: u64) -> bool {
        offer.is_none_or(|o| o == gen)
    }

    /// Video clients on cohort `id` that get its frames. Early viewers still setting up
    /// their decoders are among them only while nobody else takes the cohort: beside a
    /// viewer or a recording they wait for their codec-ready, so they can't hold it up.
    pub fn cohort_clients(&self, id: u64) -> Vec<Arc<Client>> {
        let mut all = self.video_clients();
        all.retain(|c| {
            let r = c.route.lock();
            r.cohort == Some(id) && r.gets_frames()
        });
        let recorded = self.taps.any() && self.taps.cohort() == id;
        if recorded || all.iter().any(|c| !c.sets_up()) {
            all.retain(|c| !c.sets_up());
        }
        all
    }

    /// After the stream restarts (new size): every client needs the new geometry and
    /// a keyframe, acks for the old stream's frames no longer apply, and protocol 2
    /// clients answer the new offers before they are routed again.
    pub fn restart_clients(&self) {
        let hello = self.hello();
        for c in self.clients.lock().iter() {
            let mut r = c.route.lock();
            r.detach();
            c.inflight.lock().clear();
            c.started.store(false, Ordering::Relaxed);
            c.needs_keyframe
                .store(r.proto != Proto::V2, Ordering::Relaxed);
            c.send(Out::Text(hello.clone()));
        }
        self.replan();
    }

    pub fn broadcast(&self, m: impl Fn() -> Out) {
        for c in self.clients.lock().iter() {
            c.send(m());
        }
    }
}
