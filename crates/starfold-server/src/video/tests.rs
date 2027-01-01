use super::*;
use crate::encoder::{AccessUnit, Backend, BitstreamFormat, ColorInfo};
use crate::hub::{Link, PASS_PROBE};
use crate::input::InputEvent;
use crate::negotiate::Implementation;
use std::collections::HashMap;
use std::sync::{Condvar, Mutex as StdMutex};
use tokio::sync::mpsc::UnboundedReceiver;

const W: u32 = 640;
const H: u32 = 480;

const H264: Candidate = Candidate {
    codec: Codec::H264,
    backend: Backend::FakeH264,
    hardware: false,
};
const H264_HW: Candidate = Candidate {
    codec: Codec::H264,
    backend: Backend::VideoToolbox,
    hardware: true,
};
const HEVC: Candidate = Candidate {
    codec: Codec::Hevc,
    backend: Backend::VideoToolbox,
    hardware: true,
};
const AV1: Candidate = Candidate {
    codec: Codec::Av1,
    backend: Backend::Nvenc,
    hardware: true,
};

/// Holds every HEVC encode until opened.
#[derive(Default)]
struct Gate {
    open: StdMutex<bool>,
    cv: Condvar,
}

impl Gate {
    fn set(&self, open: bool) {
        *self.open.lock().unwrap() = open;
        self.cv.notify_all();
    }
    fn wait(&self) {
        let mut g = self.open.lock().unwrap();
        while !*g {
            g = self.cv.wait(g).unwrap();
        }
    }
}

/// Emits a keyframe on request (and first), else a delta, with the configuration of
/// its codec on its first unit and after `relevel` encodes a new level.
struct Fake {
    codec: Codec,
    /// Hardware H.264 streams High profile, software H.264 Constrained Baseline.
    high: bool,
    coded: (u32, u32),
    n: usize,
    relevel: Option<usize>,
    /// Every encode from this one on fails.
    fail_from: Option<usize>,
    /// Only this encode fails.
    fail_at: Option<usize>,
    gate: Option<Arc<Gate>>,
    /// Counts this encoder's requested keyframes: (all, at the keyframe budget).
    keys: Option<Arc<(AtomicUsize, AtomicUsize)>>,
    kbps: u32,
    /// Every encode's refine option and the rate it ran at.
    refines: Option<Refines>,
    /// A requested keyframe comes out as nothing at all.
    empty_keys: bool,
    /// Refining passes this encoder still has something to sharpen with (None: none).
    refinable: Option<Arc<AtomicUsize>>,
    /// Its picture is too coarse to read, if it knows that.
    coarse: Option<Arc<AtomicBool>>,
    /// A refining pass spends this much of its budget (None: a few bytes).
    fill: Option<f64>,
    /// The frame rate of every rate change.
    rates: Option<Arc<StdMutex<Vec<u32>>>>,
    /// Every encode takes this long.
    delay: Option<Duration>,
    /// Every n-th picture comes out a keyframe nobody asked for, taking this long.
    slow_keys: Option<(usize, Duration)>,
    /// Runs at its cap whatever the picture.
    holds: bool,
    /// Spends its cap on a picture that moves.
    spends: bool,
    /// Which open this encoder is (0 = the sample's), and every encode's (open, rate, keyframe).
    id: usize,
    encodes: Option<Encodes>,
    /// Every requested keyframe's (target rate, whole picture's pixels, rate it ran at).
    key_targets: Option<KeyTargets>,
    target: (u32, u64),
}

type KeyTargets = Arc<StdMutex<Vec<(u32, u64, u32)>>>;

type Encodes = Arc<StdMutex<Vec<(usize, u32, bool)>>>;

type Refines = Arc<StdMutex<Vec<(Option<Refine>, u32)>>>;

/// How many of the fake's refining passes only one finer than `qp` can take.
fn finer(qp: u8) -> usize {
    match qp > REFINE_FINEST {
        true => 3,
        false => 0,
    }
}

fn codec_string(c: Codec, high: bool, level: u32) -> String {
    match c {
        Codec::H264 if high => format!("avc1.6400{level:02x}"),
        Codec::H264 => format!("avc1.42c0{level:02x}"),
        Codec::Hevc => format!("hvc1.1.6.L{level}.B0"),
        Codec::Av1 => format!("av01.0.{level:02}M.08"),
        #[cfg(feature = "libvpx")]
        Codec::Vp8 | Codec::Vp9 => unreachable!("no bench arm in these tests"),
    }
}

fn sent(bytes: usize) -> Sent {
    Sent {
        bytes,
        pass: false,
        sharpens: false,
        legible: true,
    }
}

impl VideoEncoder for Fake {
    fn set_rate(&mut self, r: RateConfig) -> Result<(), EncodeError> {
        self.kbps = r.max_kbps;
        if let Some(rates) = &self.rates {
            rates.lock().unwrap().push(r.fps);
        }
        Ok(())
    }

    fn encode(
        &mut self,
        _: &FrameView<'_>,
        opts: EncodeOptions<'_>,
    ) -> Result<Vec<AccessUnit>, EncodeError> {
        if let Some(g) = &self.gate {
            g.wait();
        }
        if let Some(d) = self.delay {
            std::thread::sleep(d);
        }
        self.n += 1;
        let own_key = self
            .slow_keys
            .is_some_and(|(k, _)| self.n.is_multiple_of(k));
        if let (true, Some((_, d))) = (own_key, self.slow_keys) {
            std::thread::sleep(d);
        }
        if let Some(r) = &self.refines {
            r.lock().unwrap().push((opts.refine, self.kbps));
        }
        if let Some(e) = &self.encodes {
            e.lock()
                .unwrap()
                .push((self.id, self.kbps, opts.force_keyframe));
        }
        if let (Some(left), Some(r)) = (&self.refinable, opts.refine) {
            let _ = left.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n > finer(r.qp)).then(|| n - 1)
            });
        }
        if let (Some(k), true) = (&self.key_targets, opts.force_keyframe) {
            let (target, pixels) = self.target;
            k.lock().unwrap().push((target, pixels, self.kbps));
        }
        if let (Some(k), true) = (&self.keys, opts.force_keyframe) {
            k.0.fetch_add(1, Ordering::Relaxed);
            if self.kbps >= 16_000 {
                k.1.fetch_add(1, Ordering::Relaxed);
            }
        }
        if self.empty_keys && opts.force_keyframe {
            return Ok(Vec::new());
        }
        if self.fail_from.is_some_and(|f| self.n >= f) || self.fail_at == Some(self.n) {
            return Err(EncodeError("session lost".into()));
        }
        if let (Some(f), Some(r)) = (self.fill, opts.refine) {
            let mut data = vec![0; ((r.max_bytes.unwrap_or(0) as f64 * f) as usize).max(6)];
            data[..5].copy_from_slice(&[0, 0, 0, 1, 0x41]);
            return Ok(vec![AccessUnit {
                pts_ms: opts.pts_ms,
                keyframe: false,
                data,
                config: None,
            }]);
        }
        let relevel = self.relevel == Some(self.n);
        let key = opts.force_keyframe || self.n == 1 || relevel || own_key;
        let level = if self.relevel.is_some_and(|r| self.n >= r) {
            40
        } else {
            30
        };
        Ok(vec![AccessUnit {
            pts_ms: opts.pts_ms,
            keyframe: key,
            data: vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }, self.n as u8],
            config: (self.n == 1 || relevel).then(|| StreamConfig {
                codec: self.codec,
                codec_string: codec_string(self.codec, self.high, level),
                coded: self.coded,
                display: self.coded,
                format: BitstreamFormat::AnnexB,
                color: ColorInfo::SRGB_BT601_LIMITED,
            }),
        }])
    }

    fn drain(&mut self) -> Result<Vec<AccessUnit>, EncodeError> {
        Ok(Vec::new())
    }

    fn refinable(&self, qp: u8) -> bool {
        self.refinable
            .as_ref()
            .is_some_and(|n| n.load(Ordering::Relaxed) > finer(qp))
    }

    fn coarse(&self, _qp: u8) -> Option<bool> {
        self.coarse.as_ref().map(|c| c.load(Ordering::Relaxed))
    }

    fn legible(&self, qp: u8) -> bool {
        self.coarse(qp) != Some(true)
    }

    fn holds_cap(&self) -> bool {
        self.holds
    }

    fn spends_cap(&self) -> bool {
        self.spends
    }

    fn set_target(&mut self, kbps: u32, pixels: u64) {
        self.target = (kbps, pixels);
    }
}

#[derive(Default)]
struct Opts {
    gate: Option<Arc<Gate>>,
    /// HEVC cohorts fail to open (the offer's sample encode still works).
    hevc_fails: bool,
    /// The HEVC stream changes level on its 3rd picture.
    hevc_relevel: bool,
    /// HEVC cohorts' encoders fail from their 3rd picture on, and so do reopened ones.
    hevc_breaks: bool,
    /// The second HEVC stripe's encoder fails from its 2nd picture on, and so do
    /// reopened ones.
    hevc_second_stripe_breaks: bool,
    /// The first HEVC cohort encoder fails its 2nd picture only.
    hevc_fails_once: bool,
    /// The second H.264 stripe's session fails every picture, and so does every one
    /// opened after it (or, with `h264_reopen_heals`, only that first one).
    h264_second_stripe_dead: bool,
    h264_reopen_heals: bool,
    /// Keyframes requested from the first H.264 stripe's encoder.
    h264_keys: Option<Arc<(AtomicUsize, AtomicUsize)>>,
    /// Hardware H.264 cohorts fail to open (the offer's sample encode still works).
    h264_hw_fails: bool,
    /// Hardware H.264 opens nothing at this size, the offer's sample encode included.
    h264_hw_unsized: bool,
    /// Hardware H.264 cohorts' encoders fail from their 3rd picture on, and so do
    /// reopened ones.
    h264_hw_breaks: bool,
    refines: Option<Refines>,
    /// H.264 cohorts' encoders drop every keyframe (the offer's sample encode still works).
    h264_empty_keys: bool,
    /// Refining passes the first H.264 stripe's encoder has something to sharpen with.
    h264_refinable: Option<Arc<AtomicUsize>>,
    /// The first H.264 stripe's picture is too coarse to read.
    h264_coarse: Option<Arc<AtomicBool>>,
    /// H.264 refining passes spend this much of their budget.
    refine_fill: Option<f64>,
    /// The frame rate of every rate change of the first H.264 stripe's encoder.
    h264_rates: Option<Arc<StdMutex<Vec<u32>>>>,
    /// Every hardware H.264 encode takes this long.
    h264_hw_delay: Option<Duration>,
    /// Every n-th hardware H.264 picture is a slow keyframe nobody asked for.
    h264_hw_slow_keys: Option<(usize, Duration)>,
    /// Hardware H.264 encoders hold their cap.
    h264_hw_holds: bool,
    /// Hardware H.264 spends its cap on a picture that moves.
    h264_hw_spends: bool,
    /// The frame rate of every rate change of hardware H.264.
    h264_hw_rates: Option<Arc<StdMutex<Vec<u32>>>>,
    /// Which hardware H.264 opens (0 = the sample's) hold their cap, over `h264_hw_holds`.
    h264_hw_holding: Option<fn(usize) -> bool>,
    /// The hardware H.264 encoder of this open fails this one picture.
    h264_hw_fail_once: Option<(usize, usize)>,
    /// Every hardware H.264 encode's (open, rate, keyframe).
    h264_hw_encodes: Option<Encodes>,
    key_targets: Option<KeyTargets>,
}

fn fakes(o: Opts) -> Open {
    let opened = Arc::new(AtomicUsize::new(0));
    let h264_opened = Arc::new(AtomicUsize::new(0));
    let hw_opened = Arc::new(AtomicUsize::new(0));
    Arc::new(move |c: &EncoderConfig| {
        if c.codec == Codec::H264 && c.backend == Backend::VideoToolbox {
            let earlier = hw_opened.fetch_add(1, Ordering::Relaxed);
            if o.h264_hw_unsized {
                return Err(EncodeError("MFX_ERR_UNSUPPORTED at this size".into()));
            }
            if o.h264_hw_fails && earlier > 0 {
                return Err(EncodeError("no session".into()));
            }
            return Ok(Box::new(Fake {
                codec: c.codec,
                high: true,
                coded: (c.width, c.height),
                n: 0,
                relevel: None,
                fail_from: (o.h264_hw_breaks && earlier > 0).then_some(if earlier == 1 {
                    3
                } else {
                    1
                }),
                fail_at: o
                    .h264_hw_fail_once
                    .and_then(|(open, at)| (open == earlier).then_some(at)),
                gate: None,
                keys: None,
                kbps: 0,
                refines: o.refines.clone(),
                empty_keys: false,
                refinable: None,
                coarse: None,
                fill: None,
                rates: o.h264_hw_rates.clone(),
                delay: o.h264_hw_delay,
                slow_keys: o.h264_hw_slow_keys,
                holds: o.h264_hw_holding.map_or(o.h264_hw_holds, |f| f(earlier)),
                spends: o.h264_hw_spends,
                id: earlier,
                encodes: o.h264_hw_encodes.clone(),
                key_targets: None,
                target: (0, 0),
            }) as Box<dyn VideoEncoder>);
        }
        let hevc = c.codec == Codec::Hevc;
        let earlier = if hevc {
            opened.fetch_add(1, Ordering::Relaxed)
        } else {
            0
        };
        // The sample's is 0, the cohort's stripes 1 and 2, reopened ones after.
        let h264 = if hevc {
            0
        } else {
            h264_opened.fetch_add(1, Ordering::Relaxed)
        };
        let dead = o.h264_second_stripe_dead && (h264 == 2 || (h264 > 2 && !o.h264_reopen_heals));
        if o.hevc_fails && earlier > 0 {
            return Err(EncodeError("no session".into()));
        }
        Ok(Box::new(Fake {
            codec: c.codec,
            high: false,
            coded: (c.width, c.height),
            n: 0,
            relevel: (hevc && o.hevc_relevel).then_some(3),
            // A broken backend: the sessions reopened after a failure fail at once.
            fail_from: if hevc && o.hevc_breaks && earlier > 0 {
                Some(if earlier == 1 { 3 } else { 1 })
            } else if hevc && o.hevc_second_stripe_breaks && earlier >= 2 {
                Some(if earlier == 2 { 2 } else { 1 })
            } else if dead {
                Some(1)
            } else {
                None
            },
            fail_at: (hevc && o.hevc_fails_once && earlier == 1).then_some(2),
            gate: o.gate.clone().filter(|_| hevc),
            keys: o.h264_keys.clone().filter(|_| !hevc && h264 == 1),
            kbps: 0,
            refines: o.refines.clone().filter(|_| !hevc),
            empty_keys: o.h264_empty_keys && !hevc && h264 > 0,
            refinable: o.h264_refinable.clone().filter(|_| !hevc && h264 == 1),
            coarse: o.h264_coarse.clone().filter(|_| !hevc && h264 == 1),
            fill: o.refine_fill.filter(|_| !hevc),
            rates: o.h264_rates.clone().filter(|_| !hevc && h264 == 1),
            delay: None,
            slow_keys: None,
            holds: false,
            spends: false,
            id: 0,
            encodes: None,
            key_targets: o.key_targets.clone(),
            target: (0, 0),
        }) as Box<dyn VideoEncoder>)
    })
}

fn config() -> VideoConfig {
    VideoConfig {
        display: None,
        selection: encoder::Selection::Auto,
        fps: 30,
        preset: "ultrafast".into(),
        threads: 1,
        cpus: None,
        convert_threads: 1,
        crf: 24.0,
        max_kbps: 30000,
        paintover_crf: 16.0,
        paintover_qp: None,
        paintover_burst: 3,
        paintover_delay_ms: 150,
        min_kbps: 2000,
        coalesce: Duration::ZERO,
        stripes: 1,
        adaptive_threads: false,
        high_fps: false,
        source_fps: 0,
    }
}

fn engine(hub: &Arc<Hub>, cands: &[Candidate], o: Opts) -> Engine {
    Engine::new(config(), hub.clone(), W, H, cands, fakes(o)).unwrap()
}

/// An engine whose only encoder is a software AV1 one, as on a server without H.264,
/// replanning on its own thread until `stop` is set. Returns once the engine has published
/// its first offers, as the stream's start does.
pub(crate) fn av1_only_engine(hub: Arc<Hub>, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    let (started, ready) = std::sync::mpsc::channel();
    let t = std::thread::spawn(move || {
        let mut eng = engine(&hub, &[FAKE_AV1_SW], Opts::default());
        started.send(()).unwrap();
        while !stop.load(Ordering::Acquire) {
            eng.replan();
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    ready.recv().expect("the engine failed to start");
    t
}

/// An engine whose only encoder is a software AV1 one, replanned only when the caller
/// says, for tests that order its steps against a viewer's messages.
pub(crate) struct Av1Engine(Engine);

impl Av1Engine {
    /// Starts the stream: its first offers, at the next offer generation.
    pub(crate) fn new(hub: &Arc<Hub>) -> Self {
        Self(engine(hub, &[FAKE_AV1_SW], Opts::default()))
    }

    pub(crate) fn replan(&mut self) {
        self.0.hub.replan();
        self.0.replan();
    }
}

const FAKE_AV1_SW: Candidate = Candidate {
    codec: Codec::Av1,
    backend: Backend::FakeAv1,
    hardware: false,
};

#[test]
fn a_protocol_1_viewer_is_closed_once() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[FAKE_AV1_SW], Opts::default());
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    for _ in 0..5 {
        hub.replan();
        eng.replan();
    }
    let closes = drain(&mut rx)
        .into_iter()
        .filter(|m| matches!(m, Msg::Json(j) if j["t"] == "close"))
        .count();
    assert_eq!(closes, 1);
}

fn client(hub: &Hub) -> (Arc<Client>, UnboundedReceiver<Out>) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    (hub.add_client(tx), rx)
}

/// Answers the current offers with WebCodecs support for `codecs`, and turns video on.
fn join_v2(hub: &Hub, c: &Client, codecs: &[Codec]) {
    let caps = hub
        .offers
        .lock()
        .iter()
        .filter(|o| codecs.contains(&o.codec))
        .flat_map(|o| o.stripes.iter())
        .map(|s| DecodeCap {
            codec: s.config.codec.clone(),
            coded_width: s.config.coded_width,
            coded_height: s.config.coded_height,
            implementation: Implementation::WebCodecs,
            hardware_acceleration: Some("prefer-hardware".into()),
        })
        .collect();
    c.caps_hello(caps, hub.offer_gen.load(Ordering::Relaxed));
    c.set_video(true);
    hub.replan();
}

fn join_legacy(hub: &Hub, c: &Client) {
    c.set_video(true);
    hub.replan();
}

fn whole(w: u32, h: u32) -> Frame {
    Frame {
        buf: Arc::new(I420::new(w as usize, h as usize)),
        paintover: false,
        sharpens: false,
        paintover_final: false,
        refine_tail: false,
        refine_rough: false,
        refine_most: 0,
        held: false,
        run: None,
        refine_qp: None,
        band: Some(Band { y0: 0, y1: h }),
        mb_dirty: None,
        captured_at: Instant::now(),
        marker_ms: -1,
    }
}

/// One turn of the capture loop at `now`: `band` changed, or nothing did. Returns once the
/// cohorts are done with it.
fn capture(eng: &mut Engine, w: u32, h: u32, band: Option<Band>, now: Instant) {
    eng.replan();
    let views = eng.views();
    eng.update_rates(&views);
    let turn = eng.turn(&views, 33.0, now);
    let mut f = whole(w, h);
    f.band = band;
    if band.is_some() {
        eng.mark(&views, None);
    }
    eng.dispatch(&f, &views, &turn, now);
    settle(eng);
}

fn push_band(eng: &mut Engine, w: u32, h: u32, band: Option<Band>) {
    capture(eng, w, h, band, Instant::now())
}

/// A turn with nothing new on screen, long enough after the last for any gap to be over.
fn still(eng: &mut Engine, t: &mut Instant) {
    *t += Duration::from_secs(60);
    capture(eng, W, H, None, *t);
}

fn push_at(eng: &mut Engine, w: u32, h: u32) {
    push_band(eng, w, h, Some(Band { y0: 0, y1: h }))
}

fn push(eng: &mut Engine) {
    push_at(eng, W, H)
}

fn settle(eng: &Engine) {
    let t = Instant::now();
    while eng
        .cohorts
        .iter()
        .any(|c| c.shared.busy.load(Ordering::Acquire) > 0)
    {
        assert!(t.elapsed() < Duration::from_secs(10), "encoder stuck");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[derive(Debug)]
enum Msg {
    Json(serde_json::Value),
    /// Type byte, keyframe, frame id, epoch (protocol 2).
    Video(u8, bool, u32, Option<u32>),
}

fn drain(rx: &mut UnboundedReceiver<Out>) -> Vec<Msg> {
    let mut v = Vec::new();
    while let Ok(m) = rx.try_recv() {
        v.push(match m {
            Out::Text(t) => Msg::Json(serde_json::from_str(&t).unwrap()),
            Out::Bin(b) => {
                let id = u32::from_be_bytes([b[2], b[3], b[4], b[5]]);
                let epoch = (b[0] == negotiate::VIDEO_V2)
                    .then(|| u32::from_be_bytes([b[16], b[17], b[18], b[19]]));
                Msg::Video(b[0], b[1] & 1 == 1, id, epoch)
            }
            Out::Close(code, reason) => {
                Msg::Json(serde_json::json!({"t": "close", "code": code, "reason": reason}))
            }
        });
    }
    v
}

fn codec_msgs(m: &[Msg]) -> Vec<&serde_json::Value> {
    m.iter()
        .filter_map(|m| match m {
            Msg::Json(j) if j["t"] == "codec" => Some(j),
            _ => None,
        })
        .collect()
}

fn videos(m: &[Msg]) -> Vec<(u8, bool, u32, Option<u32>)> {
    m.iter()
        .filter_map(|m| match m {
            Msg::Video(t, k, id, e) => Some((*t, *k, *id, *e)),
            _ => None,
        })
        .collect()
}

fn ready(c: &Client, m: &[Msg]) -> u32 {
    let e = codec_msgs(m).last().expect("a codec message")["epoch"]
        .as_u64()
        .unwrap() as u32;
    assert!(c.codec_ready(e));
    e
}

fn cohort_of(c: &Client) -> Option<u64> {
    c.route.lock().cohort
}

#[test]
fn legacy_viewers_get_protocol_1_h264() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[HEVC, H264], Opts::default());
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    for _ in 0..3 {
        push(&mut eng);
    }
    let m = drain(&mut rx);
    assert!(codec_msgs(&m).is_empty());
    let v = videos(&m);
    assert_eq!(v.len(), 3);
    assert!(v
        .iter()
        .all(|f| f.0 == negotiate::VIDEO_V1 && f.3.is_none()));
    assert!(v[0].1, "starts with a keyframe");
    assert_eq!(
        eng.cohorts.len(),
        1,
        "no HEVC cohort without a viewer for it"
    );
    assert!(c.ack(None, v[2].2));
    assert!(
        !c.ack(Some(0), v[2].2),
        "no protocol 2 acks from a protocol 1 viewer"
    );
}

#[test]
fn hello_offers_every_candidate() {
    let hub = Hub::new();
    let _eng = engine(&hub, &[HEVC, H264], Opts::default());
    let h: serde_json::Value = serde_json::from_str(&hub.hello()).unwrap();
    assert_eq!(h["protocol"], 2);
    assert_eq!(h["offer"], 1);
    assert_eq!(h["stripes"], serde_json::json!([[0, H]]));
    let o = h["videoOffers"].as_array().unwrap();
    assert_eq!(o.len(), 2);
    assert_eq!(o[0]["codec"], "hevc");
    assert_eq!(o[0]["stripes"][0]["config"]["codec"], "hvc1.1.6.L30.B0");
    assert_eq!(o[1]["codec"], "h264");
    assert_eq!(o[1]["stripes"][0]["config"]["codedWidth"], W);
}

#[test]
fn v2_viewer_is_announced_then_gets_epoch_frames() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[HEVC, H264], Opts::default());
    let (c, mut rx) = client(&hub);
    join_v2(&hub, &c, &[Codec::Hevc, Codec::H264]);
    push(&mut eng);
    let m = drain(&mut rx);
    let cm = codec_msgs(&m);
    assert_eq!(cm.len(), 1);
    assert_eq!(cm[0]["codec"], "hevc");
    assert_eq!(cm[0]["epoch"], 1);
    assert_eq!(cm[0]["stripes"][0]["config"]["codec"], "hvc1.1.6.L30.B0");
    assert!(videos(&m).is_empty(), "no frames before codec-ready");
    assert!(!c.codec_ready(2), "a future epoch");
    assert!(c.codec_ready(1));
    assert!(!c.codec_ready(1), "twice");
    push(&mut eng);
    push(&mut eng);
    let v = videos(&drain(&mut rx));
    assert_eq!(v.len(), 2);
    assert!(v
        .iter()
        .all(|f| f.0 == negotiate::VIDEO_V2 && f.3 == Some(1)));
    assert!(v[0].1, "the first frame after ready is a keyframe");
    let s = route_codec(&c);
    assert_eq!(s, Some(Codec::Hevc));
}

fn route_codec(c: &Client) -> Option<Codec> {
    c.route.lock().choice.map(|c| c.cand.codec)
}

#[test]
fn stale_epochs_are_rejected() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[HEVC, H264], Opts::default());
    let (c, mut rx) = client(&hub);
    join_v2(&hub, &c, &[Codec::Hevc, Codec::H264]);
    push(&mut eng);
    ready(&c, &drain(&mut rx));
    push(&mut eng);
    let v = videos(&drain(&mut rx));
    let last = v.last().unwrap().2;
    assert!(c.ack(Some(1), last));
    // A switch (here: the test hook's renegotiation) makes epoch 1 stale.
    c.route.lock().detach();
    hub.replan();
    push(&mut eng);
    let m = drain(&mut rx);
    assert_eq!(codec_msgs(&m)[0]["epoch"], 2);
    assert!(videos(&m).is_empty());
    assert!(!c.ack(Some(1), last), "ack for the old epoch");
    assert!(
        !c.request_keyframe(Some(1)),
        "keyframe request for the old epoch"
    );
    assert!(!c.ack(Some(2), last), "ack before ready");
    assert!(c.codec_error(1).is_none(), "error for the old epoch");
    assert!(!c.codec_ready(1));
    assert!(c.codec_ready(2));
    assert!(!c.ack(None, last), "a protocol 1 ack");
    push(&mut eng);
    let v = videos(&drain(&mut rx));
    assert!(v[0].1 && v[0].3 == Some(2));
    assert!(c.ack(Some(2), v[0].2));
    assert!(c.request_keyframe(Some(2)));
}

#[test]
fn a_switch_mid_frame_sends_nothing_of_the_old_cohort() {
    let gate = Arc::new(Gate::default());
    gate.set(true);
    let hub = Hub::new();
    let mut eng = engine(
        &hub,
        &[HEVC, H264],
        Opts {
            gate: Some(gate.clone()),
            ..Default::default()
        },
    );
    let (c, mut rx) = client(&hub);
    join_v2(&hub, &c, &[Codec::Hevc, Codec::H264]);
    push(&mut eng);
    ready(&c, &drain(&mut rx));
    push(&mut eng);
    assert_eq!(videos(&drain(&mut rx)).len(), 1);
    let hevc = cohort_of(&c).unwrap();
    // The HEVC encoder is in the middle of a picture when the viewer reports a decoder
    // error and is moved to H.264.
    gate.set(false);
    eng.replan();
    let views = eng.views();
    let turn = eng.turn(&views, 33.0, Instant::now());
    eng.dispatch(&whole(W, H), &views, &turn, Instant::now());
    assert_eq!(c.codec_error(1).map(|c| c.cand.codec), Some(Codec::Hevc));
    // The picture finishes after the switch (closing the HEVC cohort waits for it).
    let g = gate.clone();
    let opener = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        g.set(true);
    });
    hub.replan();
    eng.replan();
    opener.join().unwrap();
    settle(&eng);
    let m = drain(&mut rx);
    assert!(
        videos(&m).is_empty(),
        "the old cohort's frame reached the viewer: {m:?}"
    );
    let cm = codec_msgs(&m);
    assert_eq!(cm.len(), 1);
    assert_eq!(
        (cm[0]["codec"].as_str(), cm[0]["epoch"].as_u64()),
        (Some("h264"), Some(2))
    );
    assert_ne!(cohort_of(&c), Some(hevc));
    assert!(c.codec_ready(2));
    push(&mut eng);
    let v = videos(&drain(&mut rx));
    assert!(v[0].1 && v[0].3 == Some(2));
    assert_eq!(
        eng.cohorts.len(),
        1,
        "the HEVC cohort closed with its last viewer"
    );
}

#[test]
fn two_viewers_two_cohorts_and_a_third_joins_the_closest() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[AV1, HEVC, H264], Opts::default());
    let (a, mut ra) = client(&hub);
    let (b, mut rb) = client(&hub);
    let (c, mut rc) = client(&hub);
    join_v2(&hub, &a, &[Codec::Hevc, Codec::H264]);
    join_v2(&hub, &b, &[Codec::H264]);
    push(&mut eng);
    assert_eq!(eng.cohorts.len(), 2);
    assert_eq!(route_codec(&a), Some(Codec::Hevc));
    assert_eq!(route_codec(&b), Some(Codec::H264));
    join_v2(&hub, &c, &[Codec::Av1, Codec::Hevc, Codec::H264]);
    push(&mut eng);
    assert_eq!(eng.cohorts.len(), 2, "never a third cohort");
    assert_eq!(route_codec(&c), Some(Codec::Hevc));
    assert_eq!(cohort_of(&c), cohort_of(&a));
    for (x, r) in [(&a, &mut ra), (&b, &mut rb), (&c, &mut rc)] {
        ready(x, &drain(r));
    }
    push(&mut eng);
    let (va, vb, vc) = (
        videos(&drain(&mut ra)),
        videos(&drain(&mut rb)),
        videos(&drain(&mut rc)),
    );
    assert_eq!((va.len(), vb.len(), vc.len()), (1, 1, 1));
    assert_eq!(va[0].2, vc[0].2, "A and C share the HEVC stream");
    let stats = hub.cohorts.lock().clone();
    assert_eq!(stats.as_array().unwrap().len(), 2);
    // A leaves: HEVC was only A's first choice, so C gets AV1 (a new epoch).
    hub.remove_client(a.id);
    push(&mut eng);
    assert_eq!(route_codec(&c), Some(Codec::Av1));
    let cm = drain(&mut rc);
    assert_eq!(codec_msgs(&cm)[0]["codec"], "av1");
    assert_eq!(eng.cohorts.len(), 2);
    assert!(eng.cohorts.iter().all(|k| k.shared.cand != HEVC));
}

#[test]
fn legacy_and_v2_share_the_h264_cohort() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264], Opts::default());
    let (l, mut rl) = client(&hub);
    let (n, mut rn) = client(&hub);
    join_legacy(&hub, &l);
    join_v2(&hub, &n, &[Codec::H264]);
    push(&mut eng);
    ready(&n, &drain(&mut rn));
    push(&mut eng);
    let (vl, vn) = (videos(&drain(&mut rl)), videos(&drain(&mut rn)));
    assert_eq!(cohort_of(&l), cohort_of(&n));
    assert_eq!(vl.last().unwrap().0, negotiate::VIDEO_V1);
    assert_eq!(vn.last().unwrap().0, negotiate::VIDEO_V2);
    assert_eq!(vl.last().unwrap().2, vn.last().unwrap().2);
}

#[test]
fn an_encoder_that_fails_to_open_falls_back() {
    let hub = Hub::new();
    let mut eng = engine(
        &hub,
        &[HEVC, H264],
        Opts {
            hevc_fails: true,
            ..Default::default()
        },
    );
    let (c, mut rx) = client(&hub);
    join_v2(&hub, &c, &[Codec::Hevc, Codec::H264]);
    push(&mut eng);
    let m = drain(&mut rx);
    let cm = codec_msgs(&m);
    assert_eq!(cm.len(), 1);
    assert_eq!(cm[0]["codec"], "h264");
    assert_eq!(eng.failed, vec![HEVC]);
    // A second viewer doesn't try HEVC again.
    let (d, _rd) = client(&hub);
    join_v2(&hub, &d, &[Codec::Hevc, Codec::H264]);
    push(&mut eng);
    assert_eq!(route_codec(&d), Some(Codec::H264));
}

fn offered_codecs(hub: &Hub) -> Vec<Codec> {
    hub.offers.lock().iter().map(|o| o.codec).collect()
}

fn hellos(m: &[Msg]) -> Vec<&serde_json::Value> {
    m.iter()
        .filter_map(|m| match m {
            Msg::Json(j) if j["t"] == "hello" => Some(j),
            _ => None,
        })
        .collect()
}

/// Makes `hub` read the turned-off backends from the returned list.
fn fake_off(hub: &Hub) -> Arc<StdMutex<Vec<(Backend, String)>>> {
    let off = Arc::new(StdMutex::new(Vec::new()));
    let read = off.clone();
    *hub.off.lock() = Arc::new(move || read.lock().unwrap().clone());
    off
}

const GIVEN_UP: &str = "videotoolbox given up: a second helper failed";

/// A candidate whose encoder failed to open at this size is out of use there, so a later
/// hello does not offer it.
#[test]
fn a_later_hello_does_not_offer_a_failed_candidate() {
    let hub = Hub::new();
    let mut eng = engine(
        &hub,
        &[HEVC, H264],
        Opts {
            hevc_fails: true,
            ..Default::default()
        },
    );
    assert_eq!(offered_codecs(&hub), vec![Codec::Hevc, Codec::H264]);
    let (c, _rx) = client(&hub);
    join_v2(&hub, &c, &[Codec::Hevc, Codec::H264]);
    push(&mut eng);
    assert_eq!(eng.failed, vec![HEVC]);
    assert_eq!(offered_codecs(&hub), vec![Codec::H264]);
}

/// A failed cohort changes only what later hellos offer: the viewers already connected
/// keep their stream and are sent no new hello.
#[test]
fn a_cohort_that_fails_sends_connected_viewers_no_new_hello() {
    let hub = Hub::new();
    let mut eng = engine(
        &hub,
        &[HEVC, H264],
        Opts {
            hevc_fails: true,
            ..Default::default()
        },
    );
    let (c, mut rx) = client(&hub);
    let (d, mut rd) = client(&hub);
    join_v2(&hub, &d, &[Codec::H264]);
    push(&mut eng);
    drain(&mut rd);
    let gen = hub.offer_gen.load(Ordering::Relaxed);
    join_v2(&hub, &c, &[Codec::Hevc, Codec::H264]);
    push(&mut eng);
    assert_eq!(eng.failed, vec![HEVC]);
    assert!(hellos(&drain(&mut rx)).is_empty());
    assert!(hellos(&drain(&mut rd)).is_empty());
    assert_eq!(hub.offer_gen.load(Ordering::Relaxed), gen);
    assert_eq!(route_codec(&d), Some(Codec::H264));
}

/// A backend turned off before the engine starts is not offered, and /stats says why.
#[test]
fn a_backend_that_is_off_is_not_offered() {
    let hub = Hub::new();
    let off = fake_off(&hub);
    off.lock()
        .unwrap()
        .push((Backend::VideoToolbox, GIVEN_UP.into()));
    let _eng = engine(&hub, &[HEVC, H264], Opts::default());
    assert_eq!(offered_codecs(&hub), vec![Codec::H264]);
    let enc = hub.encoder.lock();
    let failed = enc["failed"].as_array().cloned().unwrap_or_default();
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0]["backend"], "videotoolbox");
    assert_eq!(
        failed[0]["reason"],
        format!("not offered at {W}x{H}: {GIVEN_UP}")
    );
}

/// What a hello built now offers.
fn hello_offers(hub: &Hub) -> serde_json::Value {
    let h: serde_json::Value = serde_json::from_str(&hub.hello()).unwrap();
    h["videoOffers"].clone()
}

/// The offers of `cands` at this size, as a hello carries them (it does not name the
/// backend, so they are told apart by the offer itself).
fn offers_of(hub: &Hub, cands: &[Candidate]) -> serde_json::Value {
    let all = hub.offers.lock().clone();
    let v: Vec<_> = cands
        .iter()
        .filter_map(|c| all.iter().find(|o| o.cand == *c))
        .collect();
    serde_json::json!(v)
}

/// A backend turned off while a viewer streams from it: the next hello built leaves it out
/// at once, the plan moves the viewer to the next codec, and no viewer is sent a new
/// hello for it (connected viewers keep the offers they had).
#[test]
fn a_backend_turned_off_is_left_out_of_the_next_hello() {
    let hub = Hub::new();
    let off = fake_off(&hub);
    let mut eng = engine(&hub, &[HEVC, H264], Opts::default());
    let (c, mut rx) = client(&hub);
    join_v2(&hub, &c, &[Codec::Hevc, Codec::H264]);
    push(&mut eng);
    assert_eq!(route_codec(&c), Some(Codec::Hevc));
    drain(&mut rx);
    let gen = hub.offer_gen.load(Ordering::Relaxed);
    off.lock()
        .unwrap()
        .push((Backend::VideoToolbox, GIVEN_UP.into()));
    assert_eq!(hello_offers(&hub), offers_of(&hub, &[H264]));
    hub.replan();
    push(&mut eng);
    assert!(hellos(&drain(&mut rx)).is_empty(), "no new hello");
    assert_eq!(hub.offer_gen.load(Ordering::Relaxed), gen);
    assert_eq!(eng.failed, vec![HEVC]);
    assert!(eng.why.contains(&(HEVC, GIVEN_UP.to_string())));
    assert_eq!(route_codec(&c), Some(Codec::H264));
    assert_eq!(hello_offers(&hub), offers_of(&hub, &[H264]));
}

/// The H.264 stream's own backend turned off: a hello built before the engine routes again
/// already offers the H.264 encoder it falls back to, never the one that is off.
#[test]
fn a_hello_never_offers_an_h264_encoder_that_is_off() {
    let hub = Hub::new();
    let off = fake_off(&hub);
    let mut eng = engine(&hub, &[H264_HW, H264], Opts::default());
    assert_eq!(eng.base, H264_HW);
    assert_eq!(hello_offers(&hub), offers_of(&hub, &[H264_HW, H264]));
    off.lock()
        .unwrap()
        .push((Backend::VideoToolbox, GIVEN_UP.into()));
    assert_eq!(hello_offers(&hub), offers_of(&hub, &[H264]));
    hub.replan();
    push(&mut eng);
    assert_eq!(eng.base, H264);
    assert_eq!(hello_offers(&hub), offers_of(&hub, &[H264]));
}

/// A backend that goes off while the engine is being built (one of its own sample encodes
/// gives it up) is left out of every hello from the start.
#[test]
fn a_backend_that_goes_off_while_the_engine_starts_is_not_offered() {
    let hub = Hub::new();
    let off = fake_off(&hub);
    let base = fakes(Opts::default());
    let flip = off.clone();
    let open: Open = Arc::new(move |c: &EncoderConfig| {
        if c.codec == Codec::H264 && c.backend == Backend::VideoToolbox {
            flip.lock()
                .unwrap()
                .push((Backend::VideoToolbox, GIVEN_UP.into()));
        }
        base(c)
    });
    let mut eng = Engine::new(config(), hub.clone(), W, H, &[HEVC, H264_HW, H264], open).unwrap();
    assert_eq!(hello_offers(&hub), offers_of(&hub, &[H264]));
    hub.replan();
    push(&mut eng);
    assert_eq!(eng.base, H264);
    assert!(eng.failed.contains(&HEVC) && eng.failed.contains(&H264_HW));
}

/// A hello's offers are the ones of the generation it carries: after each new size, a
/// hello names that size's generation and offers coded at that size, with the backends
/// that are off left out.
#[test]
fn a_hellos_offers_match_its_generation() {
    let hub = Hub::new();
    let off = fake_off(&hub);
    let sized = |h: &serde_json::Value| -> Vec<(u64, u64)> {
        h["videoOffers"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|o| o["stripes"].as_array().cloned().unwrap_or_default())
            .map(|s| {
                let c = &s["config"];
                (
                    c["codedWidth"].as_u64().unwrap(),
                    c["codedHeight"].as_u64().unwrap(),
                )
            })
            .collect()
    };
    let parse = |s: &str| -> serde_json::Value { serde_json::from_str(s).unwrap() };
    let _a = engine(&hub, &[HEVC, H264], Opts::default());
    let (g1, h1) = hub.hello_gen();
    let h1 = parse(&h1);
    assert_eq!(h1["offer"], g1);
    assert!(sized(&h1).iter().all(|&(w, _)| w >= W as u64));
    assert_eq!(h1["videoOffers"], offers_of(&hub, &[HEVC, H264]));
    off.lock()
        .unwrap()
        .push((Backend::VideoToolbox, GIVEN_UP.into()));
    let (w2, h2) = (320, 240);
    let _b = Engine::new(
        config(),
        hub.clone(),
        w2,
        h2,
        &[HEVC, H264],
        fakes(Opts::default()),
    )
    .unwrap();
    let (g2, hello2) = hub.hello_gen();
    let hello2 = parse(&hello2);
    assert_eq!((g2, hello2["offer"].as_u64()), (g1 + 1, Some(g1 + 1)));
    assert_eq!(hello2["videoOffers"], offers_of(&hub, &[H264]));
    let s2 = sized(&hello2);
    assert!(!s2.is_empty());
    assert!(
        s2.iter().all(|&(w, h)| w < W as u64 && h < H as u64),
        "offers coded at {w2}x{h2}: {s2:?}"
    );
}

#[test]
fn errors_and_timeouts_walk_down_to_no_codec() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[HEVC, H264], Opts::default());
    let (c, mut rx) = client(&hub);
    join_v2(&hub, &c, &[Codec::Hevc, Codec::H264]);
    push(&mut eng);
    assert_eq!(codec_msgs(&drain(&mut rx))[0]["codec"], "hevc");
    assert!(c.codec_error(1).is_some());
    hub.replan();
    push(&mut eng);
    assert_eq!(codec_msgs(&drain(&mut rx))[0]["codec"], "h264");
    // No codec-ready in time.
    c.route.lock().phase = Phase::Announced(Instant::now() - READY_TIMEOUT);
    eng.last_tick = Instant::now() - TICK;
    push(&mut eng);
    let m = drain(&mut rx);
    let cm = codec_msgs(&m);
    assert_eq!(cm[0]["error"], "no-common-codec");
    assert_eq!(c.route.lock().phase, Phase::NoCodec);
    // Said once, not on every replan.
    hub.replan();
    push(&mut eng);
    assert!(codec_msgs(&drain(&mut rx)).is_empty());
    // A new capability hello starts over.
    join_v2(&hub, &c, &[Codec::Hevc, Codec::H264]);
    push(&mut eng);
    assert_eq!(codec_msgs(&drain(&mut rx))[0]["codec"], "hevc");
}

/// A viewer that keeps pictures that come before its codec-ready.
fn join_early(hub: &Hub, c: &Client, codecs: &[Codec]) {
    c.route.lock().early = true;
    join_v2(hub, c, codecs);
}

#[test]
fn an_early_viewer_gets_its_key_with_the_codec() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[HEVC, H264], Opts::default());
    let (c, mut rx) = client(&hub);
    join_early(&hub, &c, &[Codec::Hevc, Codec::H264]);
    push(&mut eng);
    let m = drain(&mut rx);
    let codec = m
        .iter()
        .position(|m| matches!(m, Msg::Json(j) if j["t"] == "codec"));
    let video = m.iter().position(|m| matches!(m, Msg::Video(..)));
    assert!(codec.is_some() && codec < video, "{m:?}");
    let v = videos(&m);
    assert!(v.len() == 1 && v[0].1 && v[0].3 == Some(1), "{v:?}");
    push(&mut eng);
    assert!(c.codec_ready(1));
    push(&mut eng);
    let v = videos(&drain(&mut rx));
    assert_eq!(v.len(), 2);
    assert!(v.iter().all(|f| !f.1), "one key is enough: {v:?}");
    assert!(c.ack(Some(1), v[1].2));
    c.set_video(false);
    let (d, mut rx) = client(&hub);
    join_early(&hub, &d, &[Codec::Hevc, Codec::H264]);
    push(&mut eng);
    let v = videos(&drain(&mut rx));
    assert!(v.len() == 1 && v[0].1, "of a running stream too: {v:?}");
}

#[test]
fn an_early_viewer_whose_decoder_fails_moves_on() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[HEVC, H264], Opts::default());
    let (c, mut rx) = client(&hub);
    join_early(&hub, &c, &[Codec::Hevc, Codec::H264]);
    push(&mut eng);
    drain(&mut rx);
    assert!(c.codec_error(1).is_some());
    push(&mut eng);
    assert!(
        videos(&drain(&mut rx)).is_empty(),
        "nothing until it is routed again"
    );
    hub.replan();
    push(&mut eng);
    let m = drain(&mut rx);
    assert_eq!(codec_msgs(&m)[0]["codec"], "h264");
    let v = videos(&m);
    assert!(v.len() == 1 && v[0].1 && v[0].3 == Some(2), "{v:?}");
    // No codec-ready in time.
    c.route.lock().phase = Phase::Announced(Instant::now() - READY_TIMEOUT);
    eng.last_tick = Instant::now() - TICK;
    push(&mut eng);
    let m = drain(&mut rx);
    assert_eq!(codec_msgs(&m)[0]["error"], "no-common-codec");
    assert!(videos(&m).is_empty());
}

#[test]
fn an_early_viewer_follows_a_changed_configuration() {
    let hub = Hub::new();
    let mut eng = engine(
        &hub,
        &[HEVC, H264],
        Opts {
            hevc_relevel: true,
            ..Default::default()
        },
    );
    let (c, mut rx) = client(&hub);
    join_early(&hub, &c, &[Codec::Hevc, Codec::H264]);
    for _ in 0..6 {
        push(&mut eng);
    }
    let (mut epoch, mut fresh) = (None, false);
    for m in drain(&mut rx) {
        match m {
            Msg::Json(j) if j["t"] == "codec" => {
                epoch = j["epoch"].as_u64().map(|e| e as u32);
                fresh = true;
            }
            Msg::Video(_, key, _, e) => {
                assert_eq!(e, epoch);
                assert!(key || !fresh, "an epoch starts with a key");
                fresh = false;
            }
            _ => {}
        }
    }
    assert_eq!((epoch, fresh), (Some(2), false));
}

#[test]
fn an_early_viewer_alone_is_sent_no_more_than_it_has_room_for() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264], Opts::default());
    let (c, mut rx) = client(&hub);
    join_early(&hub, &c, &[Codec::H264]);
    c.min_rtt_ms.store(1000, Ordering::Relaxed);
    for _ in 0..40 {
        push(&mut eng);
    }
    let held = videos(&drain(&mut rx));
    assert!(held[0].1 && held[1..].iter().all(|f| !f.1), "{held:?}");
    assert!(held.len() < 16, "the page's decoders take 16: {held:?}");
    let long = Duration::from_millis(STALL_MS as u64 + 500);
    c.inflight.lock().iter_mut().for_each(|f| f.sent -= long);
    *c.acked_at.lock() -= long;
    push(&mut eng);
    assert!(videos(&drain(&mut rx)).is_empty(), "slow, not stalled");
    assert!(c.codec_ready(1));
    for f in &held {
        assert!(c.ack(Some(1), f.2));
    }
    push(&mut eng);
    let v = videos(&drain(&mut rx));
    assert!(v.len() == 1 && !v[0].1, "it missed nothing: {v:?}");
}

#[test]
fn a_viewer_whose_quic_went_quiet_costs_the_others_no_pictures_and_no_bitrate() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264], Opts::default());
    let (a, mut ra) = client(&hub);
    let (b, mut rb) = client(&hub);
    for (c, rx) in [(&a, &mut ra), (&b, &mut rb)] {
        join_v2(&hub, c, &[Codec::H264]);
        push(&mut eng);
        ready(c, &drain(rx));
    }
    let epoch = a.route.lock().epoch;
    let mut seen = |eng: &mut Engine| {
        let mut n = 0;
        for _ in 0..40 {
            push(eng);
            for (_, _, id, _) in videos(&drain(&mut ra)) {
                assert!(a.ack(Some(epoch), id));
                n += 1;
            }
        }
        n
    };
    let held = seen(&mut eng);
    assert!(
        held < 40,
        "B, who acknowledges nothing, holds A back: {held}"
    );
    b.quiet.store(true, Ordering::Relaxed);
    assert_eq!(seen(&mut eng), 40);
    assert!(flow_ok(&[a.clone(), b.clone()], 16.0));
    assert!(!flow_ok(std::slice::from_ref(&b), 16.0), "nobody else");

    let second = Duration::from_secs(1);
    b.inflight.lock()[0].sent -= second;
    let rc = &mut eng.cohorts[0].rc;
    let mut after = |clients: &[Arc<Client>]| {
        rc.last_eval -= second;
        rc.last_dec -= second;
        rc.last_inc = Instant::now();
        let was = rc.target;
        rc.update(clients, Instant::now());
        rc.target / was
    };
    assert_eq!(after(&[a.clone(), b.clone()]), 1.0);
    b.quiet.store(false, Ordering::Relaxed);
    assert!(after(&[a, b]) < 1.0, "a slow link that answers counts");
}

#[test]
fn a_viewer_whose_quic_went_quiet_is_not_dropped_for_what_it_did_not_acknowledge() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264], Opts::default());
    let (c, mut rx) = client(&hub);
    join_v2(&hub, &c, &[Codec::H264]);
    push(&mut eng);
    ready(&c, &drain(&mut rx));
    push(&mut eng);
    assert_eq!(c.backlog().0, 1);
    let cohort = c.route.lock().cohort.unwrap();
    let mut id = 1000;
    let mut closed = |frames: usize| {
        for _ in 0..frames {
            id += 1;
            deliver(&hub, cohort, id, false, sent(1), &[]);
        }
        drain(&mut rx)
            .iter()
            .any(|m| matches!(m, Msg::Json(j) if j["t"] == "close"))
    };
    c.quiet.store(true, Ordering::Relaxed);
    assert!(!closed(3 * HOPELESS));
    c.quiet.store(false, Ordering::Relaxed);
    assert!(!closed(HOPELESS / 4), "it answers again");
    assert!(closed(HOPELESS), "nor does it acknowledge anything now");
}

#[test]
fn an_early_viewer_beside_another_waits_for_its_codec_ready() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264], Opts::default());
    let (a, mut ra) = client(&hub);
    join_v2(&hub, &a, &[Codec::H264]);
    push(&mut eng);
    let epoch = ready(&a, &drain(&mut ra));
    let (b, mut rb) = client(&hub);
    join_early(&hub, &b, &[Codec::H264]);
    let mut got = Vec::new();
    for _ in 0..40 {
        push(&mut eng);
        for (_, key, id, _) in videos(&drain(&mut ra)) {
            assert!(a.ack(Some(epoch), id));
            got.push(key);
        }
    }
    assert_eq!(cohort_of(&a), cohort_of(&b));
    assert_eq!(got.len(), 40, "A gets every picture");
    assert!(got[0] && !got[1..].contains(&true), "and one key: {got:?}");
    assert!(videos(&drain(&mut rb)).is_empty());
    assert!(b.codec_ready(1));
    push(&mut eng);
    let v = videos(&drain(&mut rb));
    assert!(v.len() == 1 && v[0].1, "{v:?}");
}

#[test]
fn an_early_viewer_starts_over_after_another_was_ready_first() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264], Opts::default());
    let (a, mut ra) = client(&hub);
    let (b, mut rb) = client(&hub);
    join_early(&hub, &a, &[Codec::H264]);
    join_early(&hub, &b, &[Codec::H264]);
    push(&mut eng);
    let key = |v: Vec<(u8, bool, u32, Option<u32>)>| v.len() == 1 && v[0].1;
    assert!(key(videos(&drain(&mut ra))) && key(videos(&drain(&mut rb))));
    assert!(a.codec_ready(1));
    push(&mut eng);
    let v = videos(&drain(&mut ra));
    assert!(v.len() == 1 && !v[0].1, "{v:?}");
    assert!(videos(&drain(&mut rb)).is_empty());
    assert!(b.codec_ready(1));
    // A picture that was already being encoded.
    let delta = [Bytes::from(vec![0; 24])];
    deliver(&hub, cohort_of(&b).unwrap(), 99, false, sent(24), &delta);
    assert!(videos(&drain(&mut rb)).is_empty());
    push(&mut eng);
    assert!(key(videos(&drain(&mut rb))));
}

#[test]
fn an_early_viewer_does_not_hold_a_recording_up() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264], Opts::default());
    let (c, mut rx) = client(&hub);
    join_early(&hub, &c, &[Codec::H264]);
    push(&mut eng);
    assert_eq!(videos(&drain(&mut rx)).len(), 1);
    let (tap, trx) = hub.taps.add();
    for _ in 0..40 {
        push(&mut eng);
    }
    let got = tapped(&trx);
    assert!(got.len() == 40 && got[0].1, "{got:?}");
    assert!(videos(&drain(&mut rx)).is_empty());
    hub.taps.remove(&tap, crate::record::End::Closed);
    drop(tap);
    push(&mut eng);
    let v = videos(&drain(&mut rx));
    assert!(v.len() == 1 && v[0].1, "alone again: {v:?}");
    assert!(c.codec_ready(1));
    push(&mut eng);
    let v = videos(&drain(&mut rx));
    assert!(v.len() == 1 && !v[0].1, "{v:?}");
}

/// However low the target falls, sharpening keeps the share it has at 2 Mbit/s, or at the cap if that
/// is lower.
#[test]
fn a_low_target_leaves_sharpening_its_share() {
    for (cap, share) in [(30_000, 250_000.0), (1000, 125_000.0)] {
        let hub = Hub::new();
        let cfg = VideoConfig {
            max_kbps: cap,
            ..config()
        };
        let offers = fakes(Opts::default());
        let mut eng = Engine::new(cfg, hub.clone(), W, H, &[H264], offers).unwrap();
        let (c, _rx) = client(&hub);
        join_legacy(&hub, &c);
        push(&mut eng);
        eng.cohorts[0].rc.target = 300.0;
        let views = eng.views();
        let later = Instant::now() + Duration::from_secs(60);
        eng.update_refinement(&views, later);
        assert_eq!(eng.cohorts[0].refine.burst.tokens, share);
    }
}

#[test]
fn a_floor_above_the_cap_warns_and_the_cap_holds() {
    let w = "--min-kbps 2000 is above --max-kbps, using 1000";
    assert_eq!(floor_warning(2000, 1000).as_deref(), Some(w));
    assert_eq!(floor_warning(1000, 1000), None);
    assert_eq!(floor_warning(2000, 0), None, "no cap");
    assert_eq!(RateCtl::new(1000.0, 2000.0).min, 1000.0);
    assert_eq!(RateCtl::new(0.0, 2000.0).min, 2000.0);
}

const SHARPENING: [f64; 12] = [
    42.0, 585.0, 1301.0, 2845.0, 2842.0, 4136.0, 1912.0, 903.0, 1767.0, 2107.0, 4156.0, 4175.0,
];

/// A minute of pictures on a link that changes: from second, kbit/s, ms away. Each picture alone may be
/// 14 ms late. `pages`: someone who turns one every 1.2 s, and what makes it sharp, as it was once
/// recorded, else a moving picture at 60 pictures/s that takes the target. Per picture when it was sent
/// (s), the target, and how long it took beyond the distance (ms).
fn driven(links: &[(f64, f64, f64)], pages: bool, floor: f64) -> Vec<(f64, f64, f64)> {
    let hub = Hub::new();
    let (c, _rx) = client(&hub);
    join_legacy(&hub, &c);
    c.started.store(true, Ordering::Relaxed);
    let start = Instant::now();
    let at = |s: f64| start + Duration::from_secs_f64(s);
    *c.acked_at.lock() = start;
    c.delay.lock().base_at = start;
    c.delivered.lock().window_start = start;
    let mut rc = RateCtl::new(30_000.0, floor);
    let (mut free, mut acks, mut seen) = (0.0f64, std::collections::VecDeque::new(), Vec::new());
    for n in 0..60 * 60 {
        let t = n as f64 / 60.0;
        while let Some(&(id, back)) = acks.front().filter(|a: &&(u32, f64)| a.1 <= t) {
            c.on_ack_at(id, at(back));
            acks.pop_front();
        }
        // The server knows the shortest way there and back of the last 10 s.
        let lately = links
            .iter()
            .enumerate()
            .filter(|&(n, l)| l.0 <= t && links.get(n + 1).is_none_or(|next| next.0 > t - 10.0));
        let rtt = lately.map(|(_, l)| l.2).fold(f64::MAX, f64::min);
        c.min_rtt_ms.store(rtt as u32, Ordering::Relaxed);
        rc.update(std::slice::from_ref(&c), at(t));
        // As `flow_ok` does.
        let q = c.inflight.lock();
        let age = q
            .front()
            .map_or(0.0, |f| (t - (f.sent - start).as_secs_f64()) * 1000.0);
        let full = q.len() >= ((rtt + 40.0) * 0.06).ceil() as usize + 2 || age > rtt + 120.0;
        drop(q);
        if full {
            continue;
        }
        let bytes = match (pages, n % 72) {
            (false, _) => rc.target / 60.0 * 125.0 * [0.7, 1.0, 0.8, 1.2][n % 4],
            (true, 0) => rc.target * 125.0 * 0.15,
            (true, k) if k % 3 == 0 => SHARPENING[n / 3 % SHARPENING.len()],
            _ => continue,
        };
        // Bit by bit over the pieces of the link.
        free = free.max(t);
        let mut left = bytes * 0.008;
        for (n, l) in links.iter().enumerate() {
            let end = links.get(n + 1).map_or(f64::MAX, |l| l.0);
            if left > 1e-9 && end > free {
                let took = (left / l.1).min(end - free);
                left -= took * l.1;
                free += took;
            }
        }
        let back = free + links.iter().rfind(|l| l.0 <= t).unwrap().2 / 1000.0;
        let back = back + 0.014 * (n as f64 * 0.382).fract();
        let back = back.max(acks.back().map_or(0.0, |a: &(u32, f64)| a.1));
        let id = n as u32 + 1;
        c.inflight.lock().push_back(Inflight {
            id,
            sent: at(t),
            bytes: bytes as usize,
            held: false,
            pass: false,
            sharpens: pages && n % 72 != 0,
        });
        acks.push_back((id, back));
        seen.push((t, rc.target, (free - t) * 1000.0));
    }
    seen
}

/// Encoders take a target of 0 for no cap.
#[test]
fn a_floor_of_nothing_still_leaves_a_target() {
    let mut a = Answers::new();
    a.rc = RateCtl::new(30_000.0, 0.0);
    a.late(30_000);
    assert_eq!(a.rc.target, 1.0);
    assert_eq!(RateCtl::new(0.0, 0.0).target, 0.0, "no cap");
}

#[test]
fn the_target_starts_within_its_bounds() {
    for (max, min, start) in [
        (30_000.0, 1500.0, 8000.0),
        (30_000.0, 10_000.0, 10_000.0),
        (1000.0, 1500.0, 1000.0),
        (9000.0, 10_000.0, 9000.0),
    ] {
        assert_eq!(RateCtl::new(max, min).target, start, "{max} {min}");
    }
    let seen = driven(&[(0.0, 1000.0, 30.0)], false, 10_000.0);
    assert!(
        seen.iter().all(|s| s.1 == 10_000.0),
        "late pictures raise it"
    );
}

/// On a slow link a moving picture goes to the floor: more of it comes, and it waits less.
#[test]
fn a_moving_picture_on_a_slow_link_waits_less_at_the_floor() {
    for (kbps, away) in [
        (300.0, 30.0),
        (500.0, 100.0),
        (1000.0, 30.0),
        (1000.0, 100.0),
    ] {
        for links in [
            vec![(0.0, kbps, away)],
            vec![(0.0, 8000.0, away), (15.0, kbps, away)],
        ] {
            let seen = |floor| {
                let mut seen = driven(&links, false, floor);
                seen.retain(|s| s.0 > 30.0);
                let highest = seen.iter().map(|s| s.1).fold(0.0, f64::max);
                let waited = seen.iter().map(|s| s.2).sum::<f64>() / seen.len() as f64;
                (seen.len() as f64, waited, highest)
            };
            let (before, now) = (seen(SLOW_KBPS as f64), seen(FLOOR_KBPS as f64));
            let how = (kbps, away, links.len(), before, now);
            assert!(
                now.0 > before.0 * 1.15 && now.1 < before.1 * 0.95,
                "{how:?}"
            );
            assert_eq!(now.2, 1500.0, "{how:?}");
        }
    }
}

/// Someone who reads gets the same as ever, to the last picture: a page they turn is late once.
#[test]
fn a_reader_stays_at_what_they_had() {
    for kbps in [1000.0, 1500.0, 2000.0, 3000.0, 8000.0, 30_000.0] {
        for away in [10.0, 30.0, 100.0] {
            let [now, before] = [FLOOR_KBPS, SLOW_KBPS]
                .map(|floor| driven(&[(0.0, kbps, away)], true, floor as f64));
            let first = now.iter().zip(&before).position(|(a, b)| a != b);
            assert_eq!(first.map(|n| (now[n], before[n])), None, "{kbps} {away}");
        }
    }
}

/// A viewer whose pictures are answered one after another, and what the target becomes, looked at
/// every 100 ms. Times in ms.
struct Answers {
    c: Arc<Client>,
    _rx: UnboundedReceiver<Out>,
    rc: RateCtl,
    start: Instant,
    now: u64,
    looked: u64,
    id: u32,
}

impl Answers {
    /// One late answer, and then a still screen: the target is where it was before for any of those.
    fn new() -> Answers {
        let hub = Hub::new();
        let (c, _rx) = client(&hub);
        join_legacy(&hub, &c);
        c.started.store(true, Ordering::Relaxed);
        let start = Instant::now();
        c.delivered.lock().window_start = start;
        let rc = RateCtl::new(30_000.0, FLOOR_KBPS as f64);
        let (now, looked, id) = (0, 0, 0);
        let mut a = Answers {
            c,
            _rx,
            rc,
            start,
            now,
            looked,
            id,
        };
        a.picture(20, 100);
        a.picture(400, 100);
        a.still(9000);
        assert_eq!(a.rc.target, 2000.0, "a still screen");
        a.picture(20, 100);
        a
    }
    fn still(&mut self, ms: u64) {
        self.now += ms;
        while self.looked + 100 <= self.now {
            self.looked += 100;
            let now = self.start + Duration::from_millis(self.looked);
            self.rc.update(std::slice::from_ref(&self.c), now);
        }
    }
    fn push(&mut self, bytes: usize, sharpens: bool) {
        self.id += 1;
        let (id, sent) = (self.id, self.start + Duration::from_millis(self.now));
        self.c.inflight.lock().push_back(Inflight {
            id,
            sent,
            bytes,
            held: false,
            pass: false,
            sharpens,
        });
    }
    fn send(&mut self, took: u64, bytes: usize, sharpens: bool) {
        self.push(bytes, sharpens);
        self.still(took);
        let now = self.start + Duration::from_millis(self.now);
        self.c.on_ack_at(self.id, now);
    }
    fn picture(&mut self, took: u64, bytes: usize) {
        self.send(took, bytes, false);
    }
    fn late(&mut self, ms: u64) {
        (0..ms / 180).for_each(|_| self.picture(180, 30_000));
    }
}

/// Large pages, however late, with quick answers to small changes behind them, and passes that make
/// them sharp, one behind the other.
#[test]
fn someone_who_reads_is_not_on_a_slow_link() {
    let mut a = Answers::new();
    for page in 0..40 {
        a.picture(500, 125_000);
        for _ in 0..4 {
            a.still(190);
            a.picture(20, 100);
        }
        assert_eq!(a.rc.target, 2000.0, "page {page}");
        (0..20).for_each(|_| a.send(180, 20_000, true));
        assert_eq!(a.rc.target, 2000.0, "passes over page {page}");
        a.picture(20, 100);
    }
    a.send(1500, 20_000, true);
    assert_eq!(a.rc.target, 2000.0, "one that takes long");
    a.picture(20, 100);
    a.picture(5000, 300_000);
    assert_eq!(a.rc.target, 2000.0, "a page that takes long");
    a.still(400);
    a.push(300_000, false);
    a.still(100);
    a.picture(4900, 5000);
    assert_eq!(a.rc.target, 2000.0, "a page in two pictures");
}

/// Pictures are late from 120 ms on, and that is looked at every 100 ms. The last of these is sent
/// 900 ms after the first.
#[test]
fn only_a_second_of_late_pictures_is_a_slow_link() {
    let mut a = Answers::new();
    a.late(1080);
    assert_eq!(a.rc.target, 2000.0, "not yet a second");
    a.still(400);
    a.late(1080);
    assert_eq!(a.rc.target, 2000.0, "a pause");
    (a.now, a.looked) = (a.now + 5000, a.looked + 5000);
    a.late(1080);
    assert_eq!(a.rc.target, 2000.0, "no video in between");
    a.picture(20, 100);
    a.late(540);
    assert_eq!(a.rc.target, 1500.0, "one that was in time");
    let mut a = Answers::new();
    a.late(1260);
    assert!(a.rc.target < 2000.0, "the last is sent after a second");
    for behind in [31, 79] {
        let mut a = Answers::new();
        a.still(1000);
        a.picture(20, 100);
        (0..40).for_each(|_| a.picture(20 + behind, 12_000));
        assert_eq!(a.rc.target, 2000.0, "{behind} ms behind the fastest");
    }
}

/// The target waits for a second of late pictures before it goes below 2000. This doesn't.
#[test]
fn a_link_is_slow_as_soon_as_a_picture_is_late() {
    let mut a = Answers::new();
    a.picture(80, 12_000);
    assert!(a.rc.low() && !a.rc.late, "in time");
    a.late(180);
    a.still(100);
    assert!(a.rc.target == 2000.0 && a.rc.late);
    a.picture(20, 100);
    a.still(600);
    assert!(a.rc.late, "not yet a second");
    a.still(400);
    assert!(!a.rc.late);
    for (from, low) in [(8000.0, false), (2200.0, true)] {
        let mut a = Answers::new();
        a.rc.target = from;
        a.late(180);
        a.still(100);
        assert!(a.rc.target < from, "{from}");
        assert_eq!((a.rc.low(), a.rc.late), (low, low), "{from}");
    }
}

/// A program that draws and uses what libaom gives it, on a link that is fast again but for one
/// late picture every two seconds. The target gets past that because libaom gets twice it, and
/// past the floor because it isn't budgeted for 30 pictures a second all the time.
#[test]
fn the_target_rises_in_spite_of_a_late_picture_now_and_then() {
    let after = |gap: u64, twice: bool, always: bool| {
        let mut a = Answers::new();
        a.late(540);
        assert!(a.rc.late);
        for n in 1..=60_000 / gap {
            let fps = match always || a.rc.late {
                true => (1000 / gap as u32).max(SPENT_FPS),
                false => 1000 / gap as u32,
            };
            let share = if twice && !a.rc.low() { 2.0 } else { 1.0 };
            let bytes = share * a.rc.target * 125.0 / fps as f64;
            let way = 20 + (bytes * 0.008 / 50.0) as u64;
            let took = way + if n % (2000 / gap) == 0 { 180 } else { 0 };
            a.picture(took, bytes as usize);
            a.still(gap.saturating_sub(took));
        }
        a.rc.target
    };
    for gap in [33, 100] {
        let (ours, once) = (after(gap, true, false), after(gap, false, false));
        assert!(ours > 6000.0 && once < 3000.0, "{gap}: {ours} {once}");
    }
    assert!(after(100, true, true) < 3000.0);
}

#[test]
fn after_the_late_pictures_the_target_comes_back() {
    let slow = || {
        let mut a = Answers::new();
        a.late(2520);
        assert_eq!(a.rc.target, 1500.0);
        a.picture(20, 100);
        a
    };
    let mut a = slow();
    a.still(1800);
    assert!(a.rc.target < 2000.0, "not yet two seconds");
    a.still(400);
    assert_eq!(a.rc.target, 2000.0, "a still screen");
    (0..40).for_each(|_| a.picture(80, 12_000));
    assert_eq!(
        a.rc.target, 2000.0,
        "slower pictures long after the late ones"
    );
    let mut a = slow();
    a.late(180);
    (a.now, a.looked) = (a.now + 2200, a.looked + 2200);
    a.still(100);
    assert_eq!(a.rc.target, 2000.0, "the last one was late, a single look");
    let mut a = slow();
    a.c.started.store(false, Ordering::Relaxed);
    a.still(500);
    assert!(a.rc.target < 2000.0, "a viewer who starts over");
    let mut a = Answers::new();
    (0..10).for_each(|_| a.picture(20, 100));
    a.rc = RateCtl::new(30_000.0, 10_000.0);
    a.still(2500);
    assert_eq!(a.rc.target, 10_000.0, "a higher floor");
    let mut a = slow();
    for _ in 0..6 {
        a.still(480);
        a.picture(20, 100);
    }
    assert_eq!(a.rc.target, 2000.0, "a cursor that blinks");
    let mut a = slow();
    for _ in 0..200 {
        a.picture(16, 3000);
        assert!(a.rc.target < 2000.0, "a picture that moves and uses it");
    }
}

/// Under 2000 one late picture is enough to go to the floor again.
#[test]
fn a_target_that_rises_too_early_falls_at_once() {
    let mut a = Answers::new();
    a.late(2520);
    a.rc.target = 1900.0;
    a.still(400);
    a.late(720);
    assert_eq!(a.rc.target, 1500.0);
}

/// A device that is slow answers as late as a slow link does. The floor holds whatever comes, and so
/// does the cap, also where that is lower.
#[test]
fn late_answers_keep_the_target_between_the_floor_and_the_cap() {
    for (seed, max) in (0..20u64).flat_map(|s| [30_000.0, 1750.0, 1000.0].map(|max| (s, max))) {
        let floor = 1500f64.min(max);
        let hub = Hub::new();
        let (c, _rx) = client(&hub);
        join_legacy(&hub, &c);
        c.started.store(true, Ordering::Relaxed);
        let start = Instant::now();
        let ms = |ms: u64| start + Duration::from_millis(ms);
        c.delivered.lock().window_start = start;
        let mut rc = RateCtl::new(max, FLOOR_KBPS as f64);
        let mut x = seed * 7919 + 1;
        let mut any = |most: u64| {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (x >> 33) % most
        };
        let longest = 200 + any(1300);
        let (mut wakes, mut answered, mut reached) = (0, 1, 0);
        for id in 1..2000u32 {
            let now = id as u64 * 16;
            c.inflight.lock().push_back(Inflight {
                id,
                sent: ms(now),
                bytes: 200 + any(9000) as usize,
                held: false,
                pass: false,
                sharpens: false,
            });
            if now >= wakes {
                let to = (answered + any(12) as u32).min(id);
                (answered..=to).for_each(|id| c.on_ack_at(id, ms(now)));
                answered = to + 1;
                wakes = now + any(longest);
            }
            rc.update(std::slice::from_ref(&c), ms(now));
            let how = (seed, max, rc.target);
            assert!(rc.target >= floor && rc.target <= max, "{how:?}");
            reached += (rc.target == floor) as u32;
        }
        assert!(reached > 100, "{seed} {max}: the floor was hardly reached");
    }
}

#[test]
fn a_slow_decoder_setup_is_not_a_slow_link() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264], Opts::default());
    let (c, mut rx) = client(&hub);
    join_early(&hub, &c, &[Codec::H264]);
    push(&mut eng);
    let id = videos(&drain(&mut rx))[0].2;
    let second = Duration::from_secs(1);
    c.inflight.lock()[0].sent -= second;
    c.delay.lock().base_ms = 5.0;
    c.delay.lock().base_at = Instant::now();
    let clients = hub.cohort_clients(eng.cohorts[0].shared.id);
    assert_eq!(clients.len(), 1);
    let target = eng.cohorts[0].rc.target;
    for step in ["setting up", "ready"] {
        eng.cohorts[0].rc.last_eval -= second;
        eng.cohorts[0].rc.update(&clients, Instant::now());
        assert_eq!(eng.cohorts[0].rc.target, target, "{step}");
        c.codec_ready(1);
    }
    assert!(flow_ok(&clients, 33.0));
    std::thread::sleep(Duration::from_millis(50));
    assert!(c.ack(Some(1), id));
    assert_eq!(c.delay.lock().queue_ms, 0.0);
}

#[test]
fn no_common_codec_and_stale_offers() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264], Opts::default());
    let (c, mut rx) = client(&hub);
    c.caps_hello(Vec::new(), hub.offer_gen.load(Ordering::Relaxed));
    c.set_video(true);
    hub.replan();
    push(&mut eng);
    assert_eq!(codec_msgs(&drain(&mut rx))[0]["error"], "no-common-codec");
    // Capabilities for an older offer generation wait for the answer to the new one.
    let (d, mut rd) = client(&hub);
    d.caps_hello(Vec::new(), 0);
    d.set_video(true);
    hub.replan();
    push(&mut eng);
    assert!(drain(&mut rd).is_empty());
    assert_eq!(d.route.lock().phase, Phase::Idle);
}

#[test]
fn a_changed_stream_configuration_is_a_new_epoch() {
    let hub = Hub::new();
    let mut eng = engine(
        &hub,
        &[HEVC, H264],
        Opts {
            hevc_relevel: true,
            ..Default::default()
        },
    );
    let (c, mut rx) = client(&hub);
    join_v2(&hub, &c, &[Codec::Hevc, Codec::H264]);
    push(&mut eng);
    ready(&c, &drain(&mut rx));
    push(&mut eng);
    push(&mut eng);
    push(&mut eng);
    let m = drain(&mut rx);
    let cm = codec_msgs(&m);
    assert_eq!(cm.len(), 1, "{m:?}");
    assert_eq!(cm[0]["epoch"], 2);
    assert_eq!(cm[0]["stripes"][0]["config"]["codec"], "hvc1.1.6.L40.B0");
    // Frames of the new configuration wait for the viewer to confirm it.
    let v = videos(&m);
    assert!(v.iter().all(|f| f.3 == Some(1)), "{v:?}");
    assert!(c.codec_ready(2));
    push(&mut eng);
    let v = videos(&drain(&mut rx));
    assert!(v[0].1 && v[0].3 == Some(2));
}

#[test]
fn a_slow_viewer_holds_back_only_its_cohort() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[HEVC, H264], Opts::default());
    let (slow, mut rs) = client(&hub);
    let (fast, mut rf) = client(&hub);
    join_v2(&hub, &slow, &[Codec::Hevc, Codec::H264]);
    join_legacy(&hub, &fast);
    push(&mut eng);
    ready(&slow, &drain(&mut rs));
    for v in videos(&drain(&mut rf)) {
        assert!(fast.ack(None, v.2));
    }
    let mut fast_frames = 0;
    for _ in 0..40 {
        push(&mut eng);
        for v in videos(&drain(&mut rf)) {
            assert!(fast.ack(None, v.2));
            fast_frames += 1;
        }
    }
    let slow_frames = videos(&drain(&mut rs)).len();
    assert_eq!(fast_frames, 40, "the acking viewer got every frame");
    assert!(
        (1..10).contains(&slow_frames),
        "the viewer that never acks got {slow_frames} frames"
    );
    let hevc = &eng.cohorts.iter().find(|k| k.shared.cand == HEVC).unwrap();
    assert!(
        hevc.skipped.is_some(),
        "its cohort keeps the damage it skipped"
    );
    // Once it catches up, the damage it skipped is due even if nothing else changes.
    assert!(!eng.catch_up_due(&eng.takes(&eng.views(), 33.0)));
    slow.inflight.lock().clear();
    assert!(eng.catch_up_due(&eng.takes(&eng.views(), 33.0)));
    let views = eng.views();
    let turn = eng.turn(&views, 33.0, Instant::now());
    let mut still = whole(W, H);
    still.band = None;
    eng.dispatch(&still, &views, &turn, Instant::now());
    settle(&eng);
    assert_eq!(
        videos(&drain(&mut rs)).len(),
        1,
        "the skipped damage was sent"
    );
    let hevc = &eng.cohorts.iter().find(|k| k.shared.cand == HEVC).unwrap();
    assert!(hevc.skipped.is_none());
    assert!(!eng.catch_up_due(&eng.takes(&eng.views(), 33.0)));
}

/// A viewer on H.264 (protocol 2 or 1) with its first keyframe acked.
fn watching(v2: bool) -> (Arc<Hub>, Engine, Arc<Client>, UnboundedReceiver<Out>) {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264], Opts::default());
    let (c, mut rx) = client(&hub);
    if v2 {
        join_v2(&hub, &c, &[Codec::H264]);
        push(&mut eng);
        ready(&c, &drain(&mut rx));
    } else {
        join_legacy(&hub, &c);
    }
    push(&mut eng);
    let first = videos(&acked(&c, &mut rx));
    assert!(first.len() == 1 && first[0].1, "{first:?}");
    (hub, eng, c, rx)
}

/// Lets `ms` pass for `c`'s frames in flight and its last ack.
fn wait(c: &Client, ms: u64) {
    let d = Duration::from_millis(ms);
    for f in c.inflight.lock().iter_mut() {
        f.sent = f.sent.checked_sub(d).unwrap();
    }
    let mut at = c.acked_at.lock();
    *at = at.checked_sub(d).unwrap();
}

fn ack_one(c: &Client, v: (u8, bool, u32, Option<u32>)) {
    assert!(c.ack(v.3, v.2));
}

fn keyframes(m: &[Msg]) -> usize {
    videos(m).iter().filter(|v| v.1).count()
}

#[test]
fn a_slow_link_that_keeps_acking_is_not_resynced() {
    for v2 in [true, false] {
        let (_hub, mut eng, c, mut rx) = watching(v2);
        for _ in 0..4 {
            push(&mut eng);
        }
        let mut sent = videos(&drain(&mut rx));
        assert!(sent.len() >= 3, "{sent:?}");
        // A frame acked every second until one is left: it is 5 s old, the last ack 2 s.
        for _ in 0..5 {
            wait(&c, 1000);
            if sent.len() > 1 {
                ack_one(&c, sent.remove(0));
            }
            push(&mut eng);
            push(&mut eng);
        }
        assert!(c.backlog().1 > 4000, "v2={v2}");
        assert!(!c.needs_keyframe.load(Ordering::Relaxed), "v2={v2}");
        assert_eq!(keyframes(&drain(&mut rx)), 0, "v2={v2}");
        assert!(!c.inflight.lock().is_empty(), "v2={v2}");
    }
}

#[test]
fn a_viewer_that_stops_acking_is_resynced() {
    for v2 in [true, false] {
        let (_hub, mut eng, c, mut rx) = watching(v2);
        push(&mut eng);
        assert_eq!(videos(&drain(&mut rx)).len(), 1);
        wait(&c, 4100);
        push(&mut eng);
        assert!(c.needs_keyframe.load(Ordering::Relaxed), "v2={v2}");
        push_band(&mut eng, W, H, None);
        let v = videos(&drain(&mut rx));
        assert!(v.len() == 1 && v[0].1, "v2={v2}: {v:?}");
    }
}

/// `deliver` holds a viewer's route while it hands it a picture.
#[test]
fn a_stall_waits_for_a_picture_being_delivered() {
    let (_hub, mut eng, c, mut rx) = watching(true);
    push(&mut eng);
    assert_eq!(videos(&drain(&mut rx)).len(), 1);
    wait(&c, 4100);
    let flags = || {
        let [started, key] = [&c.started, &c.needs_keyframe].map(|f| f.load(Ordering::Relaxed));
        (started, key, c.inflight.lock().len())
    };
    let clients = [c.clone()];
    let delivering = c.route.lock();
    let meanwhile = std::thread::scope(|s| {
        s.spawn(|| flow_ok(&clients, 33.0));
        std::thread::sleep(Duration::from_millis(100));
        let meanwhile = flags();
        drop(delivering);
        meanwhile
    });
    assert_eq!(meanwhile, (true, false, 1));
    assert_eq!(flags(), (false, true, 0));
}

/// The bound: a viewer whose acks stop while a keyframe is on its way is resynced in the
/// first capture turn more than STALL_MS after its last ack or that keyframe, whichever is later.
#[test]
fn acks_that_stop_during_a_keyframe_resync_within_the_bound() {
    for v2 in [true, false] {
        let (_hub, mut eng, c, mut rx) = watching(v2);
        push(&mut eng);
        let p = videos(&drain(&mut rx));
        wait(&c, 1000);
        ack_one(&c, p[0]);
        assert!(c.request_keyframe(v2.then(|| c.route.lock().epoch)));
        push_band(&mut eng, W, H, None);
        let k = videos(&drain(&mut rx));
        assert!(k.len() == 1 && k[0].1, "v2={v2}: {k:?}");
        wait(&c, STALL_MS as u64 - 100);
        push(&mut eng);
        push(&mut eng);
        assert!(!c.needs_keyframe.load(Ordering::Relaxed), "v2={v2}: early");
        assert_eq!(keyframes(&drain(&mut rx)), 0, "v2={v2}: early");
        wait(&c, 200);
        push(&mut eng);
        assert!(c.needs_keyframe.load(Ordering::Relaxed), "v2={v2}: late");
        push_band(&mut eng, W, H, None);
        assert_eq!(keyframes(&drain(&mut rx)), 1, "v2={v2}");
    }
}

#[test]
fn an_encoder_that_keeps_failing_falls_back() {
    let hub = Hub::new();
    let mut eng = engine(
        &hub,
        &[HEVC, H264],
        Opts {
            hevc_breaks: true,
            ..Default::default()
        },
    );
    let (c, mut rx) = client(&hub);
    join_v2(&hub, &c, &[Codec::Hevc, Codec::H264]);
    push(&mut eng);
    ready(&c, &drain(&mut rx));
    for _ in 0..(2 + FAIL_AFTER) {
        push(&mut eng);
    }
    push(&mut eng);
    let m = drain(&mut rx);
    let cm = codec_msgs(&m);
    assert_eq!(cm.len(), 1, "{m:?}");
    assert_eq!(cm[0]["codec"], "h264");
    assert_eq!(route_codec(&c), Some(Codec::H264));
    assert!(eng.failed.contains(&HEVC));
    assert!(eng.cohorts.iter().all(|k| k.shared.cand != HEVC));
    let enc = hub.encoder.lock();
    let failed = &enc["failed"];
    assert_eq!(failed[0]["codec"], "hevc", "{failed}");
    assert_eq!(
        failed[0]["reason"], "keeps failing to encode: session lost",
        "/stats says why the encoder was left: {failed}"
    );
}

/// `c`'s messages, with every frame in them acked.
fn acked(c: &Client, rx: &mut UnboundedReceiver<Out>) -> Vec<Msg> {
    let m = drain(rx);
    for v in videos(&m) {
        c.ack(v.3, v.2);
    }
    m
}

#[test]
fn a_hardware_h264_encoder_that_keeps_failing_falls_back_to_software_h264() {
    let hub = Hub::new();
    let mut eng = engine(
        &hub,
        &[H264_HW, H264],
        Opts {
            h264_hw_breaks: true,
            ..Default::default()
        },
    );
    assert_eq!(eng.base, H264_HW);
    assert_eq!(hub.encoder.lock()["chosen"][0]["backend"], "videotoolbox");
    let (l, mut rl) = client(&hub);
    let (n, mut rn) = client(&hub);
    join_legacy(&hub, &l);
    join_v2(&hub, &n, &[Codec::H264]);
    push(&mut eng);
    acked(&l, &mut rl);
    let m = acked(&n, &mut rn);
    assert_eq!(codec_msgs(&m)[0]["backend"], "videotoolbox");
    ready(&n, &m);
    let mut m = Vec::new();
    for _ in 0..(3 + FAIL_AFTER) {
        push(&mut eng);
        acked(&l, &mut rl);
        m.extend(acked(&n, &mut rn));
    }
    assert_eq!(eng.base, H264);
    assert!(eng.failed.contains(&H264_HW));
    assert!(eng.cohorts.iter().all(|k| k.shared.cand != H264_HW));
    assert_eq!(hub.encoder.lock()["mode"], "auto");
    assert_eq!(hub.encoder.lock()["chosen"][0]["backend"], "fake-h264");
    let cm = codec_msgs(&m);
    assert_eq!(cm.len(), 1, "{m:?}");
    assert_eq!(cm[0]["codec"], "h264");
    assert_eq!(cm[0]["backend"], "fake-h264");
    assert_eq!(cm[0]["hardware"], false);
    ready(&n, &m);
    assert_eq!(cohort_of(&l), cohort_of(&n));
    let (mut vl, mut vn) = (Vec::new(), Vec::new());
    for _ in 0..3 {
        push(&mut eng);
        vl.extend(videos(&acked(&l, &mut rl)));
        vn.extend(videos(&acked(&n, &mut rn)));
    }
    assert!(
        !vl.is_empty(),
        "the legacy viewer gets software H.264 frames"
    );
    assert!(vl.iter().all(|f| f.0 == negotiate::VIDEO_V1));
    assert!(
        !vn.is_empty() && vn[0].1,
        "the v2 viewer starts with a keyframe"
    );
}

#[test]
fn the_test_hook_fails_the_h264_encoder() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264_HW, H264], Opts::default());
    let (l, mut rl) = client(&hub);
    join_legacy(&hub, &l);
    push(&mut eng);
    assert!(videos(&acked(&l, &mut rl))[0].1);
    assert_eq!(eng.base, H264_HW);
    let before = cohort_of(&l);
    hub.fail_h264.store(true, Ordering::Release);
    hub.replan();
    push(&mut eng);
    assert_eq!(eng.base, H264);
    assert_ne!(cohort_of(&l), before);
    assert!(
        videos(&acked(&l, &mut rl))[0].1,
        "the new encoder starts with a keyframe"
    );
}

#[test]
fn a_base_falling_back_to_another_codec_sends_new_offers() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264_HW, FAKE_AV1_SW], Opts::default());
    let (n, mut rn) = client(&hub);
    join_v2(&hub, &n, &[Codec::H264]);
    push(&mut eng);
    ready(&n, &acked(&n, &mut rn));
    assert_eq!(eng.base, H264_HW);
    let gen = hub.offer_gen.load(Ordering::Relaxed);
    hub.fail_h264.store(true, Ordering::Release);
    hub.replan();
    push(&mut eng);
    assert_eq!(eng.base, FAKE_AV1_SW);
    let now = hub.offer_gen.load(Ordering::Relaxed);
    assert!(now > gen, "the offers changed but kept generation {gen}");
    let m = drain(&mut rn);
    assert!(
        m.iter()
            .any(|m| matches!(m, Msg::Json(j) if j["t"] == "hello" && j["offer"] == now)),
        "{m:?}"
    );
}

/// Answers the current offers with WebCodecs support for `backend`'s, and turns video on.
fn join_v2_from(hub: &Hub, c: &Client, backend: Backend) {
    let caps = hub
        .offers
        .lock()
        .iter()
        .filter(|o| o.cand.backend == backend)
        .flat_map(|o| o.stripes.iter())
        .map(|s| DecodeCap {
            codec: s.config.codec.clone(),
            coded_width: s.config.coded_width,
            coded_height: s.config.coded_height,
            implementation: Implementation::WebCodecs,
            hardware_acceleration: Some("prefer-hardware".into()),
        })
        .collect();
    c.caps_hello(caps, hub.offer_gen.load(Ordering::Relaxed));
    c.set_video(true);
    hub.replan();
}

#[test]
fn a_viewer_that_cant_decode_hardware_h264_gets_software_h264() {
    let hub = Hub::new();
    let mut eng = engine(
        &hub,
        &[H264_HW, H264],
        Opts {
            h264_hw_breaks: true,
            ..Default::default()
        },
    );
    let (l, mut rl) = client(&hub);
    let (n, mut rn) = client(&hub);
    join_legacy(&hub, &l);
    join_v2_from(&hub, &n, Backend::FakeH264);
    push(&mut eng);
    acked(&l, &mut rl);
    let m = acked(&n, &mut rn);
    let cm = codec_msgs(&m);
    assert_eq!(cm[0]["backend"], "fake-h264", "{m:?}");
    assert_eq!(cm[0]["stripes"][0]["config"]["codec"], "avc1.42c01e");
    ready(&n, &m);
    assert_eq!(eng.cohorts.len(), 2);
    assert_ne!(cohort_of(&l), cohort_of(&n));
    let software = cohort_of(&n);
    // The hardware one fails: its viewers join the software cohort already running.
    for _ in 0..(3 + FAIL_AFTER) {
        push(&mut eng);
        acked(&l, &mut rl);
        acked(&n, &mut rn);
    }
    assert_eq!(eng.base, H264);
    assert_eq!(eng.best, None);
    assert_eq!(eng.cohorts.len(), 1);
    assert_eq!(cohort_of(&l), software);
    assert_eq!(cohort_of(&n), software);
    let mut vl = Vec::new();
    for _ in 0..3 {
        push(&mut eng);
        vl.extend(videos(&acked(&l, &mut rl)));
        acked(&n, &mut rn);
    }
    assert!(!vl.is_empty());
}

/// A backend that gave up for good is not offered at the next size (a rebuild after a
/// resize); /stats still says why it's gone.
#[test]
fn stats_keep_the_reason_of_an_encoder_not_offered() {
    let hub = Hub::new();
    let o = Opts {
        h264_hw_unsized: true,
        ..Default::default()
    };
    let eng = Engine::new(config(), hub.clone(), W, H, &[H264_HW, H264], fakes(o)).unwrap();
    assert_eq!(eng.base, H264);
    let enc = hub.encoder.lock();
    let failed = enc["failed"].as_array().cloned().unwrap_or_default();
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0]["backend"], "videotoolbox");
    assert_eq!(
        failed[0]["reason"],
        "not offered at 640x480: MFX_ERR_UNSUPPORTED at this size"
    );
}

#[test]
fn a_pinned_hardware_encoder_that_cannot_start_stops_the_stream_with_the_reason() {
    let cands = [H264_HW, H264];
    let pinned = || VideoConfig {
        selection: encoder::Selection::Pinned(Backend::VideoToolbox),
        ..config()
    };
    let cases = [
        (
            Opts {
                h264_hw_fails: true,
                ..Default::default()
            },
            "failed to open: no session",
        ),
        (
            Opts {
                h264_hw_unsized: true,
                ..Default::default()
            },
            "not offered at 640x480: MFX_ERR_UNSUPPORTED at this size",
        ),
    ];
    for (o, said) in cases {
        let hub = Hub::new();
        let eng = Engine::new(pinned(), hub.clone(), W, H, &cands, fakes(o)).unwrap();
        assert_eq!(eng.base, H264, "the engine itself falls back");
        let e = eng.require_pin(&cands).unwrap_err();
        assert!(
            e.starts_with("--encoder videotoolbox: H.264 from videotoolbox did not start")
                && e.contains(said),
            "{e}"
        );
    }
    let hub = Hub::new();
    let eng = Engine::new(pinned(), hub.clone(), W, H, &cands, fakes(Opts::default())).unwrap();
    assert_eq!(eng.require_pin(&cands), Ok(()), "a pin that starts");
    let o = Opts {
        h264_hw_fails: true,
        ..Default::default()
    };
    let eng = Engine::new(config(), Hub::new(), W, H, &cands, fakes(o)).unwrap();
    assert_eq!(eng.require_pin(&cands), Ok(()), "auto may fall back");
}

#[test]
fn a_hardware_h264_encoder_that_fails_to_open_falls_back() {
    let hub = Hub::new();
    let mut eng = engine(
        &hub,
        &[H264_HW, H264],
        Opts {
            h264_hw_fails: true,
            ..Default::default()
        },
    );
    assert_eq!(eng.base, H264);
    assert_eq!(eng.failed, vec![H264_HW]);
    let (l, mut rl) = client(&hub);
    join_legacy(&hub, &l);
    push(&mut eng);
    assert!(!videos(&drain(&mut rl)).is_empty());
    assert_eq!(hub.encoder.lock()["chosen"][0]["backend"], "fake-h264");
    let enc = hub.encoder.lock();
    let failed = &enc["failed"];
    assert_eq!(failed[0]["backend"], "videotoolbox", "{failed}");
    assert!(
        failed[0]["reason"]
            .as_str()
            .is_some_and(|r| r.starts_with("failed to open: ")),
        "{failed}"
    );
}

#[test]
fn the_last_h264_encoder_stays() {
    let hub = Hub::new();
    let mut eng = engine(
        &hub,
        &[H264_HW],
        Opts {
            h264_hw_breaks: true,
            ..Default::default()
        },
    );
    let (l, mut rl) = client(&hub);
    join_legacy(&hub, &l);
    for _ in 0..(3 + FAIL_AFTER) {
        push(&mut eng);
        acked(&l, &mut rl);
    }
    assert!(eng.cohorts[0].shared.degraded());
    assert_eq!(eng.base, H264_HW);
    assert!(eng.failed.is_empty());
    assert_eq!(eng.cohorts.len(), 1);
    assert!(cohort_of(&l).is_some());
}

const HEVC_SW: Candidate = Candidate {
    codec: Codec::Hevc,
    backend: Backend::VideoToolbox,
    hardware: false,
};

#[test]
fn a_failing_stripe_is_not_hidden_by_the_others() {
    let hub = Hub::new();
    let cfg = VideoConfig {
        stripes: 2,
        ..config()
    };
    let o = Opts {
        hevc_second_stripe_breaks: true,
        ..Default::default()
    };
    let mut eng = Engine::new(cfg, hub.clone(), W, H, &[HEVC_SW, H264], fakes(o)).unwrap();
    assert_eq!(eng.offers[0].stripes.len(), 2);
    let (c, mut rx) = client(&hub);
    join_v2(&hub, &c, &[Codec::Hevc, Codec::H264]);
    push(&mut eng);
    ready(&c, &drain(&mut rx));
    push(&mut eng);
    assert!(videos(&drain(&mut rx))[0].1, "both stripes start");
    // The bottom stripe's session breaks; afterwards only the top one changes. Its
    // successes don't clear the bottom one's failures, and each failure asks for a
    // keyframe, which tries the bottom one again.
    push(&mut eng);
    let top = Some(Band { y0: 0, y1: H / 2 });
    for _ in 0..=FAIL_AFTER {
        push_band(&mut eng, W, H, top);
    }
    assert_eq!(route_codec(&c), Some(Codec::H264));
    assert!(eng.failed.contains(&HEVC_SW));
}

#[test]
fn a_failed_update_is_redone() {
    let hub = Hub::new();
    let mut eng = engine(
        &hub,
        &[HEVC, H264],
        Opts {
            hevc_fails_once: true,
            ..Default::default()
        },
    );
    let (c, mut rx) = client(&hub);
    join_v2(&hub, &c, &[Codec::Hevc, Codec::H264]);
    push(&mut eng);
    ready(&c, &drain(&mut rx));
    push(&mut eng);
    push(&mut eng);
    assert_eq!(
        videos(&drain(&mut rx)).len(),
        1,
        "the second picture failed"
    );
    // Nothing else changes on screen, yet the cohort owes a keyframe.
    assert!(eng.views().iter().any(|v| v.want_key));
    push_band(&mut eng, W, H, None);
    let v = videos(&drain(&mut rx));
    assert_eq!(v.len(), 1);
    assert!(v[0].1, "redone as a keyframe");
    assert_eq!(
        route_codec(&c),
        Some(Codec::Hevc),
        "one failure is not a fallback"
    );
}

fn two_stripes() -> VideoConfig {
    VideoConfig {
        stripes: 2,
        ..config()
    }
}

#[test]
fn a_dead_h264_stripe_gets_a_keyframe_a_second_at_most() {
    let keys = Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
    let o = Opts {
        h264_second_stripe_dead: true,
        h264_keys: Some(keys.clone()),
        ..Default::default()
    };
    let hub = Hub::new();
    let mut eng = Engine::new(two_stripes(), hub.clone(), W, H, &[H264], fakes(o)).unwrap();
    let (c, _rx) = client(&hub);
    join_legacy(&hub, &c);
    // An idle desktop: nothing changes for 2.5 s.
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(2500) {
        push_band(&mut eng, W, H, None);
        std::thread::sleep(Duration::from_millis(5));
    }
    let (all, boosted) = (
        keys.0.load(Ordering::Relaxed),
        keys.1.load(Ordering::Relaxed),
    );
    // FAIL_AFTER quick ones at the keyframe budget, then about one a second without it.
    assert_eq!(
        boosted as u32, FAIL_AFTER,
        "{all} keyframes, {boosted} boosted"
    );
    assert!(
        (FAIL_AFTER as usize + 1..=FAIL_AFTER as usize + 4).contains(&all),
        "{all} keyframes in 2.5 s"
    );
    assert!(eng.cohorts[0].shared.degraded());
}

#[test]
fn a_degraded_cohorts_keyframes_wait_for_flow_control() {
    let o = Opts {
        h264_second_stripe_dead: true,
        ..Default::default()
    };
    let hub = Hub::new();
    let mut eng = Engine::new(two_stripes(), hub.clone(), W, H, &[H264], fakes(o)).unwrap();
    let (c, _rx) = client(&hub);
    join_legacy(&hub, &c);
    for _ in 0..FAIL_AFTER {
        push_band(&mut eng, W, H, None);
    }
    assert!(eng.cohorts[0].shared.degraded());
    *eng.cohorts[0].shared.last_key.lock() = Instant::now() - RETRY_EVERY;
    for id in 0..40 {
        c.inflight.lock().push_back(crate::hub::Inflight {
            id,
            sent: Instant::now(),
            bytes: 1,
            held: false,
            pass: false,
            sharpens: false,
        });
    }
    let views = eng.views();
    assert!(views[0].want_key);
    assert_eq!(
        eng.takes(&views, 33.0),
        vec![false],
        "a viewer that is behind"
    );
    c.inflight.lock().clear();
    assert_eq!(eng.takes(&eng.views(), 33.0), vec![true]);
}

#[test]
fn a_failed_session_is_reopened() {
    let o = Opts {
        h264_second_stripe_dead: true,
        h264_reopen_heals: true,
        ..Default::default()
    };
    let hub = Hub::new();
    let mut eng = Engine::new(two_stripes(), hub.clone(), W, H, &[H264], fakes(o)).unwrap();
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    push(&mut eng);
    assert!(
        videos(&drain(&mut rx)).is_empty(),
        "the bottom stripe failed"
    );
    push_band(&mut eng, W, H, None);
    let v = videos(&drain(&mut rx));
    assert_eq!(v.len(), 2, "both stripes of one frame");
    assert!(
        v.iter().all(|f| f.1 && f.2 == v[0].2),
        "a keyframe on every stripe, the bottom one from its new session: {v:?}"
    );
    assert!(!eng.cohorts[0].shared.degraded());
}

/// An encoder holding one of the few sessions a backend has, as a GPU's encoder slots: it
/// gives its slot back when it is dropped.
struct Slot {
    inner: Box<dyn VideoEncoder>,
    live: Arc<AtomicUsize>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::SeqCst);
    }
}

impl VideoEncoder for Slot {
    fn set_rate(&mut self, r: RateConfig) -> Result<(), EncodeError> {
        self.inner.set_rate(r)
    }

    fn encode(
        &mut self,
        f: &FrameView<'_>,
        o: EncodeOptions<'_>,
    ) -> Result<Vec<AccessUnit>, EncodeError> {
        self.inner.encode(f, o)
    }

    fn drain(&mut self) -> Result<Vec<AccessUnit>, EncodeError> {
        self.inner.drain()
    }
}

/// `open` with `slots` sessions at most open at once, and `opens` opens in all: past
/// either, an open fails. `live` counts the sessions open.
fn slotted(open: Open, slots: usize, opens: usize, live: Arc<AtomicUsize>) -> Open {
    let opened = Arc::new(AtomicUsize::new(0));
    Arc::new(move |c: &EncoderConfig| {
        if live.load(Ordering::SeqCst) >= slots {
            return Err(EncodeError("no encoder slot free".into()));
        }
        if opened.fetch_add(1, Ordering::SeqCst) >= opens {
            return Err(EncodeError("the backend opens no more sessions".into()));
        }
        let inner = open(c)?;
        live.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Slot {
            inner,
            live: live.clone(),
        }) as Box<dyn VideoEncoder>)
    })
}

/// A failed session is closed before its replacement opens: on a backend with no slot to
/// spare, the replacement still opens.
#[test]
fn a_failed_session_is_closed_before_its_replacement_opens() {
    let o = Opts {
        h264_second_stripe_dead: true,
        h264_reopen_heals: true,
        ..Default::default()
    };
    let live = Arc::new(AtomicUsize::new(0));
    let open = slotted(fakes(o), 2, usize::MAX, live.clone());
    let hub = Hub::new();
    let mut eng = Engine::new(two_stripes(), hub.clone(), W, H, &[H264], open).unwrap();
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    push(&mut eng);
    assert!(
        videos(&drain(&mut rx)).is_empty(),
        "the bottom stripe failed"
    );
    push_band(&mut eng, W, H, None);
    let v = videos(&drain(&mut rx));
    assert_eq!(
        v.len(),
        2,
        "both stripes, the bottom one from its new session: {v:?}"
    );
    assert_eq!(live.load(Ordering::SeqCst), 2, "the two stripes' sessions");
}

/// A failed session is closed even when no replacement opens: it holds nothing on.
#[test]
fn a_failed_session_is_closed_when_no_replacement_opens() {
    let o = Opts {
        h264_second_stripe_dead: true,
        ..Default::default()
    };
    let live = Arc::new(AtomicUsize::new(0));
    // The sample's session and the two stripes' open; nothing after them.
    let open = slotted(fakes(o), 2, 3, live.clone());
    let hub = Hub::new();
    let mut eng = Engine::new(two_stripes(), hub.clone(), W, H, &[H264], open).unwrap();
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    push(&mut eng);
    drain(&mut rx);
    assert_eq!(
        live.load(Ordering::SeqCst),
        1,
        "only the stripe that works holds a session"
    );
    push_band(&mut eng, W, H, None);
    drain(&mut rx);
    assert_eq!(
        live.load(Ordering::SeqCst),
        1,
        "and no retry leaves one behind"
    );
}

/// A reopen, the governor's (another thread count) as a failed session's, closes the old
/// encoder before it opens the new one: on a backend with one slot the new one opens. If none
/// opens, the stripe holds no session.
#[test]
fn a_reopen_closes_the_old_encoder_before_opening_the_new_one() {
    let live = Arc::new(AtomicUsize::new(0));
    let open = slotted(fakes(Opts::default()), 1, 2, live.clone());
    let cfg = encoder_config(&config(), H264, W, H, H, 1);
    let enc = open(&cfg).unwrap();
    let mut s = Stripe {
        y: 0,
        h: H as usize,
        enc,
        cfg,
        max_threads: 4,
        applied_kbps: Some(1000),
        applied_crf: -1.0,
        applied_fps: 0,
        open: open.clone(),
    };
    assert_eq!(live.load(Ordering::SeqCst), 1);
    assert_eq!(
        reopen(&mut s, 4),
        None,
        "the one slot, which the old encoder held"
    );
    assert_eq!(live.load(Ordering::SeqCst), 1);
    assert_eq!(s.applied_kbps, None, "the new encoder gets its rate");
    let why = reopen(&mut s, 1).expect("the backend opens no more sessions");
    assert!(why.contains("no more sessions"), "{why}");
    assert_eq!(
        live.load(Ordering::SeqCst),
        0,
        "the old one is closed all the same"
    );
}

/// Only an encoder that codes with a thread count gets the governor: a hardware one would
/// be reopened, at a keyframe's cost, for a thread count it never receives.
#[test]
fn only_an_encoder_that_takes_a_thread_count_adapts_it() {
    assert!(Backend::FakeH264.takes_threads());
    for b in [
        Backend::VideoToolbox,
        Backend::Vaapi,
        Backend::Nvenc,
        Backend::MediaFoundation,
        Backend::Qsv,
    ] {
        assert!(!b.takes_threads(), "{b:?}");
    }
}

#[test]
fn announcements_carry_the_cohorts_current_configuration() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264], Opts::default());
    eng.cohorts[0].shared.offer.lock().stripes[0].config.codec = "avc1.42c034".into();
    let (c, mut rx) = client(&hub);
    join_v2(&hub, &c, &[Codec::H264]);
    push(&mut eng);
    let m = drain(&mut rx);
    assert_eq!(
        codec_msgs(&m)[0]["stripes"][0]["config"]["codec"],
        "avc1.42c034"
    );
}

#[test]
fn video_off_and_on_is_a_new_epoch() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264], Opts::default());
    let (c, mut rx) = client(&hub);
    join_v2(&hub, &c, &[Codec::H264]);
    push(&mut eng);
    ready(&c, &drain(&mut rx));
    push(&mut eng);
    assert_eq!(videos(&drain(&mut rx)).len(), 1);
    c.set_video(false);
    hub.replan();
    push(&mut eng);
    assert!(drain(&mut rx).is_empty());
    c.set_video(true);
    hub.replan();
    push(&mut eng);
    let m = drain(&mut rx);
    assert_eq!(codec_msgs(&m)[0]["epoch"], 2);
    assert!(videos(&m).is_empty());
}

#[test]
fn skipped_damage_is_caught_up() {
    let f = |band: Option<Band>, mb: Option<Vec<u8>>| Frame {
        buf: Arc::new(I420::new(32, 32)),
        paintover: false,
        sharpens: false,
        paintover_final: false,
        refine_tail: false,
        refine_rough: false,
        refine_most: 0,
        held: false,
        run: None,
        refine_qp: None,
        band,
        mb_dirty: mb.map(Arc::new),
        captured_at: Instant::now(),
        marker_ms: -1,
    };
    let s = skip(
        None,
        &f(Some(Band { y0: 0, y1: 16 }), Some(vec![1, 0, 0, 0])),
    );
    let s = skip(Some(s), &f(None, Some(vec![0, 0, 1, 0])));
    let out = catch_up(s, f(Some(Band { y0: 16, y1: 32 }), Some(vec![0, 1, 0, 0])));
    let b = out.band.unwrap();
    assert_eq!((b.y0, b.y1), (0, 32));
    assert_eq!(out.mb_dirty.as_deref().unwrap().as_slice(), &[1, 1, 1, 0]);
    let s = skip(None, &f(None, None));
    assert!(catch_up(s, f(None, Some(vec![0; 4]))).mb_dirty.is_none());
}

/// Takes the whole burst, as the capture loop does while `due`.
fn passes(b: &mut Burst, now: Instant) -> Vec<Option<u8>> {
    std::iter::from_fn(|| b.due(now).then(|| take(b, now))).collect()
}

fn take(b: &mut Burst, now: Instant) -> Option<u8> {
    let qp = b.qp(false);
    b.pass(now);
    qp
}

#[test]
fn a_qp_encoder_aims_for_the_finest_qp_at_once() {
    let now = Instant::now();
    let mut b = Burst::new(3, NO_DELAY, now);
    b.moved(now);
    assert_eq!(passes(&mut b, now), [Some(12), Some(12), Some(12)]);
}

/// An HEVC viewer on a plain cohort and an H.264 viewer on passes by QP, keyframes landed.
struct Pair {
    hub: Arc<Hub>,
    eng: Engine,
    seen: Refines,
    hevc: Arc<Client>,
    hevc_rx: UnboundedReceiver<Out>,
    h264: Arc<Client>,
    h264_rx: UnboundedReceiver<Out>,
    t: Instant,
}

fn pair() -> Pair {
    let seen = Refines::default();
    let hub = Hub::new();
    let opts = Opts {
        refines: Some(seen.clone()),
        ..Default::default()
    };
    let mut eng = engine(&hub, &[HEVC, H264], opts);
    let (hevc, mut hevc_rx) = client(&hub);
    let (h264, mut h264_rx) = client(&hub);
    join_v2(&hub, &hevc, &[Codec::Hevc]);
    join_legacy(&hub, &h264);
    push(&mut eng);
    ready(&hevc, &drain(&mut hevc_rx));
    acked(&h264, &mut h264_rx);
    push(&mut eng);
    acked(&hevc, &mut hevc_rx);
    acked(&h264, &mut h264_rx);
    let t = Instant::now();
    seen.lock().unwrap().clear();
    Pair {
        hub,
        eng,
        seen,
        hevc,
        hevc_rx,
        h264,
        h264_rx,
        t,
    }
}

impl Pair {
    fn cohort(&self, codec: Codec) -> &Cohort {
        let c = self.eng.cohorts.iter();
        c.into_iter()
            .find(|c| c.shared.cand.codec == codec)
            .unwrap()
    }
    fn left(&self, codec: Codec) -> u32 {
        self.cohort(codec).refine.burst.left
    }
    fn qps(&self) -> Vec<Option<u8>> {
        let s = self.seen.lock().unwrap();
        s.iter().map(|(r, _)| r.map(|r| r.qp)).collect()
    }
    fn still(&mut self) {
        still(&mut self.eng, &mut self.t);
    }
    fn ack_hevc(&mut self) {
        acked(&self.hevc, &mut self.hevc_rx);
    }
    fn ack_h264(&mut self) {
        acked(&self.h264, &mut self.h264_rx);
    }
    /// Turns with both viewers answering, until neither cohort has a pass left.
    fn finish(&mut self) {
        for _ in 0..8 {
            self.still();
            self.ack_hevc();
            self.ack_h264();
        }
    }
    /// The H.264 viewer falls far enough behind for flow control to stop its cohort.
    fn stall_h264(&mut self) {
        let mut q = self.h264.inflight.lock();
        q.front_mut().unwrap().sent -= Duration::from_millis(500);
    }
}

#[test]
fn each_cohort_refines_its_own_way() {
    let mut p = pair();
    p.finish();
    assert_eq!(p.qps(), [Some(12), Some(12), Some(12)]);
    assert_eq!((p.left(Codec::Hevc), p.left(Codec::H264)), (0, 0));
    let bytes = |c: &Cohort| c.shared.paintover_bytes.load(Ordering::Relaxed);
    assert_eq!(
        bytes(p.cohort(Codec::Hevc)),
        0,
        "plain passes have no budget"
    );
    assert!(bytes(p.cohort(Codec::H264)) > 0);
}

#[test]
fn an_idle_desktop_returns_to_zero_bits() {
    let mut p = pair();
    p.finish();
    let bytes = p.hub.stats.bytes.load(Ordering::Relaxed);
    let encoded = p.hub.stats.encoded.load(Ordering::Relaxed);
    p.finish();
    assert_eq!(p.hub.stats.bytes.load(Ordering::Relaxed), bytes);
    assert_eq!(p.hub.stats.encoded.load(Ordering::Relaxed), encoded);
    let views = p.eng.views();
    let later = p.t + Duration::from_secs(3600);
    assert!(!p.eng.turn(&views, 33.0, later).work(), "no capture either");
}

#[test]
fn a_cohort_that_joins_mid_burst_changes_nothing_for_the_other() {
    let seen = Refines::default();
    let hub = Hub::new();
    let opts = Opts {
        refines: Some(seen.clone()),
        ..Default::default()
    };
    let mut eng = engine(&hub, &[HEVC, H264], opts);
    let (b, mut rb) = client(&hub);
    join_legacy(&hub, &b);
    push(&mut eng);
    acked(&b, &mut rb);
    let mut t = Instant::now();
    seen.lock().unwrap().clear();
    still(&mut eng, &mut t);
    acked(&b, &mut rb);
    let (a, mut ra) = client(&hub);
    join_v2(&hub, &a, &[Codec::Hevc]);
    still(&mut eng, &mut t);
    acked(&b, &mut rb);
    ready(&a, &drain(&mut ra));
    still(&mut eng, &mut t);
    acked(&b, &mut rb);
    let qps: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|s| s.0.unwrap().qp)
        .collect();
    assert_eq!(qps, [12, 12, 12]);
    let plain = eng.cohorts.iter().find(|c| !c.refine.burst.by_qp).unwrap();
    assert_eq!(plain.shared.keyframes.load(Ordering::Relaxed), 1);
}

#[test]
fn a_slow_viewer_holds_back_only_its_own_burst() {
    let mut p = pair();
    p.still();
    assert_eq!(p.qps(), [Some(12)]);
    for _ in 0..4 {
        p.still();
        p.ack_hevc();
    }
    assert_eq!(p.qps(), [Some(12)], "not acknowledged yet");
    assert_eq!(p.left(Codec::H264), 2);
    assert_eq!(p.left(Codec::Hevc), 0, "the other cohort finished");
    p.ack_h264();
    p.finish();
    assert_eq!(p.qps(), [Some(12), Some(12), Some(12)]);
}

#[test]
fn a_viewer_that_stopped_answering_holds_back_no_pass() {
    let mut p = pair();
    p.still();
    p.still();
    assert_eq!(p.qps(), [Some(12)]);
    let mut q = p.h264.inflight.lock();
    q.front_mut().unwrap().sent -= Duration::from_millis(REFINE_DRAIN_MS as u64);
    drop(q);
    let views = p.eng.views();
    let i = p
        .eng
        .cohorts
        .iter()
        .position(|c| c.refine.burst.by_qp)
        .unwrap();
    assert!(p.eng.cohorts[i].drained(&views[i], Instant::now()));
}

/// Flow control has it, and it's old enough for the drain gate to let it by: no capture for it.
#[test]
fn a_blocked_cohort_has_no_pass_to_take() {
    let mut p = pair();
    p.still();
    let mut q = p.h264.inflight.lock();
    q.front_mut().unwrap().sent -= Duration::from_millis(REFINE_DRAIN_MS as u64 + 500);
    drop(q);
    let views = p.eng.views();
    let i = p
        .eng
        .cohorts
        .iter()
        .position(|c| c.refine.burst.by_qp)
        .unwrap();
    let later = p.t + Duration::from_secs(60);
    assert!(p.eng.cohorts[i].pass_due(&views[i], later));
    let takes = p.eng.takes(&views, 33.0);
    assert!(!takes[i]);
    assert!(!p.eng.passes(&views, &takes, later)[i]);
    p.ack_h264();
    let turn = p.eng.turn(&views, 33.0, later);
    assert!(turn.passes[i], "its viewer answered");
}

#[test]
fn a_pass_is_work_for_the_capture_loop() {
    let turn = |pass| Turn {
        takes: vec![true],
        passes: vec![pass],
        keys: vec![false],
        want_key: false,
        catch_up: false,
        paced: false,
        pass_paced: false,
        at: Instant::now(),
    };
    assert!(turn(true).work());
    assert!(!turn(false).work());
}

#[test]
fn a_pass_waits_for_the_encoder_too() {
    let mut p = pair();
    p.still();
    p.ack_h264();
    let views = p.eng.views();
    let i = p
        .eng
        .cohorts
        .iter()
        .position(|c| c.refine.burst.by_qp)
        .unwrap();
    let c = &p.eng.cohorts[i];
    assert!(c.drained(&views[i], Instant::now()));
    c.shared.busy.fetch_add(1, Ordering::AcqRel);
    assert!(
        !c.drained(&views[i], Instant::now()),
        "a pass is still being encoded"
    );
    c.shared.busy.fetch_sub(1, Ordering::AcqRel);
}

/// Motion it couldn't take: once its viewer answers it gets that first, under rate control,
/// and then the whole burst, once. The desktop stays still, so nothing starts it again.
#[test]
fn a_recovered_cohort_catches_up_then_refines_once() {
    let mut p = pair();
    p.finish();
    p.seen.lock().unwrap().clear();
    push(&mut p.eng);
    p.ack_hevc();
    p.stall_h264();
    push(&mut p.eng);
    p.ack_hevc();
    assert!(p.cohort(Codec::H264).skipped.is_some());
    assert_eq!(p.left(Codec::H264), 3);
    let done = p.qps().len();
    p.still();
    p.ack_hevc();
    assert_eq!(p.left(Codec::Hevc), 2, "the other cohort doesn't wait");
    assert_eq!(p.left(Codec::H264), 3);
    p.ack_h264();
    p.still();
    assert!(p.cohort(Codec::H264).skipped.is_none());
    assert_eq!(p.left(Codec::H264), 3, "a catch-up is no pass");
    assert_eq!(p.qps()[done..], [None]);
    p.finish();
    assert_eq!(p.qps()[done..], [None, Some(12), Some(12), Some(12)]);
    let bytes = p.hub.stats.bytes.load(Ordering::Relaxed);
    p.finish();
    assert_eq!(p.hub.stats.bytes.load(Ordering::Relaxed), bytes);
}

/// A catch-up due exactly when the only pass of a burst is.
#[test]
fn a_catch_up_takes_no_pass_of_a_one_pass_burst() {
    let mut cfg = config();
    cfg.paintover_burst = 1;
    let seen = Refines::default();
    let hub = Hub::new();
    let opts = Opts {
        refines: Some(seen.clone()),
        ..Default::default()
    };
    let mut eng = Engine::new(cfg, hub.clone(), W, H, &[H264], fakes(opts)).unwrap();
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    push(&mut eng);
    acked(&c, &mut rx);
    let mut t = Instant::now();
    eng.cohorts[0].skipped = Some(skip(None, &whole(W, H)));
    seen.lock().unwrap().clear();
    still(&mut eng, &mut t);
    acked(&c, &mut rx);
    assert_eq!(eng.cohorts[0].refine.burst.left, 1);
    still(&mut eng, &mut t);
    let qps: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|s| s.0.map(|r| r.qp))
        .collect();
    assert_eq!(qps, [None, Some(12)]);
}

#[test]
fn a_job_that_found_no_room_changes_no_refinement() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264], Opts::default());
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    push(&mut eng);
    acked(&c, &mut rx);
    let mut t = Instant::now();
    let (tx, _) = mpsc::sync_channel::<Job>(1);
    let queue = eng.cohorts[0].tx.replace(tx);
    still(&mut eng, &mut t);
    let r = &eng.cohorts[0].refine;
    assert_eq!(r.burst.left, 3);
    assert!(r.refiner.any_pending());
    assert!(eng.cohorts[0].skipped.is_none(), "a pass is no damage");
    eng.cohorts[0].tx = queue;
    still(&mut eng, &mut t);
    assert_eq!(eng.cohorts[0].refine.burst.left, 2);
}

/// The last pass went out, then its viewer fell behind and the picture moved: the burst is
/// on again, though the cohort took none of that motion.
#[test]
fn motion_a_blocked_cohort_missed_rearms_a_finished_burst() {
    let mut p = pair();
    for _ in 0..2 {
        p.still();
        p.ack_h264();
        p.ack_hevc();
    }
    p.still();
    p.ack_hevc();
    assert_eq!(p.left(Codec::H264), 0);
    p.stall_h264();
    push(&mut p.eng);
    p.ack_hevc();
    assert!(p.cohort(Codec::H264).skipped.is_some());
    assert_eq!(p.left(Codec::H264), 3);
    p.ack_h264();
    p.finish();
    let qps = p.qps();
    assert_eq!(qps[3..], [None, Some(12), Some(12), Some(12)]);
}

/// The last viewer left and the next joined between two looks: no sample ever saw it empty.
#[test]
fn a_viewer_that_replaces_the_last_inherits_nothing() {
    let mut p = pair();
    p.eng.cohorts.iter_mut().for_each(|c| {
        c.refine.burst.backoff = REFINE_MAX_BACKOFF;
        c.refine.burst.tokens = -1.0;
        c.refine.burst.last_burst = Some(Instant::now());
    });
    let id = p.h264.id;
    p.hub.remove_client(id);
    let (next, mut rx) = client(&p.hub);
    join_legacy(&p.hub, &next);
    p.still();
    let r = &p.cohort(Codec::H264).refine;
    assert_eq!((r.burst.backoff, r.burst.left), (0, 3));
    assert!(r.burst.tokens > 0.0);
    assert!(r.refiner.any_pending());
    let other = &p.cohort(Codec::Hevc).refine.burst;
    assert_eq!(other.backoff, REFINE_MAX_BACKOFF, "its own stays");
    acked(&next, &mut rx);
}

/// Blocks gone still ride on one cohort's motion frame; the other's stay as they are.
#[test]
fn a_cohort_piggybacks_only_its_own_blocks() {
    let mut p = pair();
    p.finish();
    push(&mut p.eng);
    p.ack_hevc();
    p.ack_h264();
    let i = p
        .eng
        .cohorts
        .iter()
        .position(|c| c.refine.burst.by_qp)
        .unwrap();
    let old = Duration::from_secs(1);
    let r = &mut p.eng.cohorts[i].refine.refiner;
    r.epoch -= old;
    r.last_refine -= old;
    let views = p.eng.views();
    let turn = p.eng.turn(&views, 33.0, Instant::now());
    let mut f = whole(W, H);
    let blocks = (W.div_ceil(16) * H.div_ceil(16)) as usize;
    f.band = Some(Band { y0: 0, y1: 16 });
    f.mb_dirty = Some(Arc::new(vec![0; blocks]));
    p.eng.dispatch(&f, &views, &turn, Instant::now());
    settle(&p.eng);
    assert_eq!(p.hub.stats.refines.load(Ordering::Relaxed), 1);
    let last = p.h264.inflight.lock().back().map(|f| f.sharpens);
    assert_eq!(last, Some(false), "it is a picture all the same");
    assert!(!p.cohort(Codec::H264).refine.refiner.any_pending());
    assert!(p.cohort(Codec::Hevc).refine.refiner.any_pending());
}

/// Its keyframe may have landed before the look that saw the cohort empty, and been absorbed.
#[test]
fn a_viewer_joining_an_empty_cohort_gets_a_burst() {
    let mut p = pair();
    p.finish();
    let id = p.h264.id;
    p.hub.remove_client(id);
    p.still();
    assert_eq!(p.left(Codec::H264), 0);
    let (next, _rx) = client(&p.hub);
    join_legacy(&p.hub, &next);
    p.eng.replan();
    let views = p.eng.views();
    p.eng.update_rates(&views);
    assert_eq!(p.left(Codec::H264), 3);
    let r = &p.cohort(Codec::H264).refine;
    assert!(r.refiner.any_pending());
    // It counts from the last change on screen, not from when the viewer came.
    assert_eq!(r.burst.last_motion, p.hub.activity.changed_at());
}

#[test]
fn a_cohort_that_leaves_changes_nothing_for_the_other() {
    let mut p = pair();
    p.still();
    p.ack_h264();
    p.ack_hevc();
    assert_eq!(p.left(Codec::H264), 2);
    let id = p.hevc.id;
    p.hub.remove_client(id);
    p.finish();
    assert_eq!(p.qps(), [Some(12), Some(12), Some(12)]);
}

#[test]
fn another_cohorts_keyframe_starts_no_burst() {
    let mut p = pair();
    p.finish();
    p.seen.lock().unwrap().clear();
    let keys = |p: &Pair| {
        p.cohort(Codec::Hevc)
            .shared
            .keyframes
            .load(Ordering::Relaxed)
    };
    let before = keys(&p);
    p.hevc.needs_keyframe.store(true, Ordering::Relaxed);
    p.still();
    assert_eq!(keys(&p), before + 1);
    let id = p.hevc.id;
    p.hub.remove_client(id);
    p.finish();
    assert_eq!(p.left(Codec::H264), 0);
    assert_eq!(p.qps(), [] as [Option<u8>; 0]);
}

#[test]
fn a_cohorts_own_keyframe_starts_its_burst_over_and_only_a_landed_one() {
    let hub = Hub::new();
    let opts = Opts {
        h264_empty_keys: true,
        ..Default::default()
    };
    let mut eng = engine(&hub, &[H264], opts);
    let (c, _rx) = client(&hub);
    join_legacy(&hub, &c);
    for _ in 0..3 {
        push(&mut eng);
    }
    assert_eq!(hub.stats.keyframes.load(Ordering::Relaxed), 0, "dropped");
    assert!(eng.views()[0].want_key, "and asked for again");
    let motion = eng.cohorts[0].refine.burst.last_motion;
    let mut t = Instant::now();
    still(&mut eng, &mut t);
    still(&mut eng, &mut t);
    assert_eq!(eng.cohorts[0].refine.burst.last_motion, motion);
    eng.cohorts[0].refine.burst.left = 1;
    let sh = eng.cohorts[0].shared.clone();
    sh.keyframes.fetch_add(1, Ordering::Release);
    let views = eng.views();
    eng.turn(&views, 33.0, t);
    let burst = &eng.cohorts[0].refine.burst;
    assert_eq!((burst.left, burst.last_motion), (burst.len, motion));
}

/// The frames a new QUIC link of `c` gets, and whether each was a keyframe.
fn on_quic(rx: &mut UnboundedReceiver<bytes::Bytes>) -> Vec<(u32, bool)> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .map(|b| (u32::from_be_bytes([b[2], b[3], b[4], b[5]]), b[1] & 1 == 1))
        .collect()
}

#[test]
fn a_page_still_sharpening_moves_to_quic_between_two_passes() {
    let left = Arc::new(AtomicUsize::new(100));
    let (hub, mut eng, c, mut rx, mut t) = refining(config(), &left);
    drain(&mut rx);
    let mut ws = Vec::new();
    while ws.is_empty() {
        still(&mut eng, &mut t);
        ws = frames_of(&mut rx);
    }
    assert!(crate::media::try_next(&hub, &c).is_none());
    assert!(matches!(*c.media.lock(), crate::media::Slot::Ws));
    let last = ws.last().unwrap().0;
    c.on_ack(last);
    let mut quic = crate::media::try_next(&hub, &c).expect("everything was shown");
    for _ in 0..3 {
        still(&mut eng, &mut t);
    }
    let after = on_quic(&mut quic);
    assert!(!after.is_empty());
    assert_eq!(frames_of(&mut rx), []);
    assert!(after.iter().all(|f| !f.1), "{after:?}");
    let ids: Vec<u32> = after.iter().map(|f| f.0).collect();
    let want: Vec<u32> = (last + 1..).take(ids.len()).collect();
    assert_eq!(ids, want);
}

#[test]
fn a_second_viewer_s_move_to_quic_costs_the_first_nothing() {
    let (hub, mut eng, a, mut on_ws) = watching(true);
    let mut first = crate::media::try_next(&hub, &a).expect("everything was shown");
    push(&mut eng);
    let seen = on_quic(&mut first);
    assert!(seen.len() == 1 && !seen[0].1, "{seen:?}");
    a.on_ack(seen[0].0);

    let (b, mut rx) = client(&hub);
    join_v2(&hub, &b, &[Codec::H264]);
    push(&mut eng);
    ready(&b, &drain(&mut rx));
    push(&mut eng);
    let joined = frames_of(&mut rx);
    assert!(joined.last().is_some_and(|f| f.1), "{joined:?}");
    assert!(crate::media::try_next(&hub, &b).is_none());
    let last = joined.last().unwrap().0;
    a.on_ack(last);
    b.on_ack(last);
    on_quic(&mut first);

    let mut second = crate::media::try_next(&hub, &b).expect("everything was shown");
    push(&mut eng);
    push(&mut eng);
    let (one, two) = (on_quic(&mut first), on_quic(&mut second));
    assert_eq!(one, two);
    assert!(two.len() == 2 && two.iter().all(|f| !f.1), "{two:?}");
    assert_eq!(frames_of(&mut on_ws), []);
}

/// What the server knows of a viewer's picture follows its encoder's last one.
#[test]
fn a_viewer_s_picture_can_be_read_when_its_encoder_says_so() {
    let coarse = Arc::new(AtomicBool::new(true));
    let hub = Hub::new();
    let opts = Opts {
        h264_coarse: Some(coarse.clone()),
        ..Default::default()
    };
    let mut eng = Engine::new(config(), hub.clone(), W, H, &[H264], fakes(opts)).unwrap();
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    for now in [true, false, true] {
        coarse.store(now, Ordering::Relaxed);
        push(&mut eng);
        acked(&c, &mut rx);
        assert_eq!(c.legible.load(Ordering::Relaxed), !now);
    }
}

/// Whether a viewer can read its picture comes with the picture: one that gets none keeps the
/// answer for the one it has.
#[test]
fn a_viewer_that_misses_a_picture_keeps_the_answer_for_its_own() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264], Opts::default());
    let (a, mut ra) = client(&hub);
    let (b, mut rb) = client(&hub);
    join_early(&hub, &a, &[Codec::H264]);
    join_early(&hub, &b, &[Codec::H264]);
    push(&mut eng);
    assert!(a.codec_ready(1));
    push(&mut eng);
    assert!(b.codec_ready(1));
    drain(&mut ra);
    drain(&mut rb);
    let readable = |c: &Client| c.legible.load(Ordering::Relaxed);
    assert!(readable(&a) && readable(&b));
    let coarse = Sent {
        legible: false,
        ..sent(24)
    };
    let delta = [Bytes::from(vec![0; 24])];
    deliver(&hub, cohort_of(&a).unwrap(), 99, false, coarse, &delta);
    assert_eq!(videos(&drain(&mut ra)).len(), 1);
    assert!(videos(&drain(&mut rb)).is_empty());
    assert!(!readable(&a) && readable(&b));
}

/// A connection that waits for its viewer to show everything needn't once that can't be read.
#[test]
fn a_picture_that_can_t_be_read_is_news_for_a_waiting_connection() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264], Opts::default());
    let (c, _rx) = client(&hub);
    join_legacy(&hub, &c);
    push(&mut eng);
    let told = || std::pin::pin!(c.waiting.notified()).enable();
    for (id, legible) in [(1000, true), (1001, false), (1002, true)] {
        let picture = Sent { legible, ..sent(1) };
        deliver(&hub, cohort_of(&c).unwrap(), id, false, picture, &[]);
        assert_eq!(told(), !legible);
    }
}

/// Whoever holds the route sees the last picture sent and the answer for that one.
#[test]
fn a_picture_and_whether_it_can_be_read_are_seen_together() {
    const LOOKS: usize = 20_000;
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264], Opts::default());
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    push(&mut eng);
    drain(&mut rx);
    let cohort = cohort_of(&c).unwrap();
    let even = |id: u32| id.is_multiple_of(2);
    let done = AtomicBool::new(false);
    let (mut seen, mut wrong) = (Vec::new(), Vec::new());
    std::thread::scope(|s| {
        let sending = s.spawn(|| {
            for id in (1000..).take_while(|_| !done.load(Ordering::Relaxed)) {
                let picture = Sent {
                    legible: even(id),
                    ..sent(1)
                };
                deliver(&hub, cohort, id, false, picture, &[]);
                c.on_ack(id - 1);
                std::thread::yield_now();
            }
        });
        while seen.len() < LOOKS && !sending.is_finished() {
            let route = c.route.lock();
            let last = c.inflight.lock().back().map(|f| f.id);
            if let Some(id) = last.filter(|id| *id >= 1000 && seen.last() != Some(id)) {
                seen.push(id);
                if c.legible.load(Ordering::Relaxed) != even(id) {
                    wrong.push(id);
                }
            }
            drop(route);
            std::thread::yield_now();
        }
        done.store(true, Ordering::Relaxed);
    });
    assert_eq!((seen.len(), wrong), (LOOKS, vec![]));
}

/// The governor replaces an encoder right after a picture: whether that one can be read, the
/// encoder that made it says.
#[test]
fn a_change_of_threads_leaves_the_answer_to_the_encoder_that_made_the_picture() {
    let open = fakes(Opts {
        h264_coarse: Some(Arc::new(AtomicBool::new(true))),
        ..Default::default()
    });
    let cfg = encoder_config(&config(), H264, W, H, H, 1);
    // only the second one opened is coarse
    drop(open(&cfg).unwrap());
    let stripe = Stripe {
        y: 0,
        h: H as usize,
        enc: open(&cfg).unwrap(),
        cfg,
        max_threads: 4,
        applied_kbps: None,
        applied_crf: -1.0,
        applied_fps: 0,
        open,
    };
    let (jobs, rx) = mpsc::channel();
    let (done, results) = mpsc::channel();
    let worker = std::thread::spawn(move || stripe_worker(0, stripe, rx, done, false));
    let buf = Arc::new(I420::new(W as usize, H as usize));
    let pictures: Vec<(bool, bool)> = (0..40)
        .map(|ts| {
            let job = StripeJob {
                buf: buf.clone(),
                ts,
                force_idr: false,
                boost: false,
                crf: 23.0,
                target: 0,
                stripes: 1,
                roomy: false,
                low: false,
                late: false,
                paintover: false,
                refine: None,
                readable: REFINE_READABLE,
                answer: false,
                fps: 30,
                // no encode is quick enough for this, so the governor wants more threads
                max_fps: u32::MAX,
                mb_dirty: None,
                mb_cols: (W as usize).div_ceil(16),
            };
            jobs.send(job).unwrap();
            let r = results.recv().unwrap();
            (r.out.unwrap().0, r.legible)
        })
        .collect();
    drop(jobs);
    worker.join().unwrap();
    // an encoder's first picture is a keyframe
    let fresh = 1 + pictures[1..].iter().position(|p| p.0).unwrap();
    assert!(pictures[..fresh].iter().all(|p| !p.1), "{pictures:?}");
    assert!(pictures[fresh..].iter().all(|p| p.1), "{pictures:?}");
}

/// A letter's picture that takes the still page along, coarse as it is, leaves it readable. One
/// that changes the whole page doesn't.
#[cfg(feature = "libaom")]
#[test]
fn a_page_taken_along_with_a_letter_can_still_be_read() {
    let aom = Candidate {
        codec: Codec::Av1,
        backend: Backend::Libaom,
        hardware: false,
    };
    let cfg = encoder_config(&config(), aom, W, H, H, 1);
    let open: Open = Arc::new(|c: &EncoderConfig| encoder::open(c));
    let stripe = Stripe {
        y: 0,
        h: H as usize,
        enc: open(&cfg).unwrap(),
        cfg,
        max_threads: 1,
        applied_kbps: None,
        applied_crf: -1.0,
        applied_fps: 0,
        open,
    };
    let (jobs, rx) = mpsc::channel();
    let (done, results) = mpsc::channel();
    let worker = std::thread::spawn(move || stripe_worker(0, stripe, rx, done, false));
    let blocks = (W.div_ceil(16) * H.div_ceil(16)) as usize;
    let mut legible = Vec::new();
    for (n, rest) in [None, Some(ALONG), Some(1)].into_iter().enumerate() {
        let mut buf = I420::new(W as usize, H as usize);
        let seed = if rest == Some(1) { 7 } else { 3 };
        for (i, y) in buf.y.iter_mut().enumerate() {
            *y = 40 + (i * seed / 5 % 160) as u8;
        }
        if rest.is_some() {
            buf.y[..8].fill(235);
        }
        let job = StripeJob {
            buf: Arc::new(buf),
            ts: 100 * n as i64,
            force_idr: false,
            boost: false,
            crf: if rest.is_some() { 50.0 } else { 20.0 },
            target: 20_000,
            stripes: 1,
            roomy: false,
            low: false,
            late: false,
            paintover: rest == Some(ALONG),
            refine: None,
            readable: REFINE_READABLE,
            answer: false,
            fps: 30,
            max_fps: 30,
            mb_dirty: rest.map(|r| {
                let mut m = vec![r; blocks];
                m[0] = 1;
                Arc::new(m)
            }),
            mb_cols: W.div_ceil(16) as usize,
        };
        jobs.send(job).unwrap();
        let r = results.recv().unwrap();
        assert!(!r.failed && r.out.is_some());
        legible.push(r.legible);
    }
    drop(jobs);
    worker.join().unwrap();
    assert_eq!(legible, [true, true, false]);
}

/// A keyframe is no motion: on a screen that stands still its passes wait only until it has
/// landed, after a change as long as after any other.
#[test]
fn a_keyframe_on_a_still_screen_is_sharpened_once_it_has_landed() {
    let left = Arc::new(AtomicUsize::new(100));
    let (hub, mut eng, c, mut rx, t) = refining(config(), &left);
    let t = t + Duration::from_secs(60);
    let delay = Duration::from_millis(config().paintover_delay_ms);
    let ms = Duration::from_millis;
    let keys = || hub.stats.keyframes.load(Ordering::Relaxed);
    let before = keys();
    let mut run = |at: Instant, band: Option<Band>, key: bool, ack: bool| {
        c.needs_keyframe.store(key, Ordering::Relaxed);
        capture(&mut eng, W, H, band, at);
        if ack {
            acked(&c, &mut rx);
        }
        eng.cohorts[0].refine.passed == at
    };
    assert!(!run(t, None, true, false));
    assert_eq!(keys(), before + 1);
    assert!(!run(t + ms(33), None, false, true));
    assert!(run(t + ms(66), None, false, true));

    let t = t + ms(1000);
    assert!(!run(t, Some(Band { y0: 0, y1: 16 }), false, true));
    assert!(!run(t + ms(33), None, true, true));
    assert_eq!(keys(), before + 2);
    assert!(!run(t + ms(66), None, false, true));
    assert!(run(t + delay, None, false, true));
}

/// The whole capture for a viewer that came says nothing about when the screen last changed.
/// Passes that don't wait for the keyframe to land keep their distance to it.
#[test]
fn a_first_capture_counts_from_the_last_change_on_screen() {
    let ms = Duration::from_millis;
    let delay = config().paintover_delay_ms;
    for (by_qp, still, waits) in [
        (true, 1000, 0),
        (true, 50, delay - 50),
        (true, 0, delay),
        (false, 1000, delay),
    ] {
        let left = Arc::new(AtomicUsize::new(100));
        let (_hub, mut eng, _c, _rx, t) = refining(config(), &left);
        eng.cohorts[0].refine.burst.by_qp = by_qp;
        let t = t + Duration::from_secs(60);
        capture(&mut eng, W, H, Some(Band { y0: 0, y1: H }), t);
        let views = eng.views();
        eng.unmoved(&views, t - ms(still));
        let b = &eng.cohorts[0].refine.burst;
        assert_eq!(b.due(t), waits == 0, "{by_qp} {still}");
        assert!(b.due(t + ms(waits)), "{by_qp} {still}");
        assert!(waits == 0 || !b.due(t + ms(waits - 1)), "{by_qp} {still}");
    }
}

#[test]
fn a_keyframe_not_yet_looked_at_holds_back_a_pass() {
    let mut p = pair();
    let views = p.eng.views();
    let i = p
        .eng
        .cohorts
        .iter()
        .position(|c| c.refine.burst.by_qp)
        .unwrap();
    p.ack_h264();
    let later = p.t + Duration::from_secs(60);
    assert!(p.eng.cohorts[i].pass_due(&views[i], later));
    let sh = &p.eng.cohorts[i].shared;
    sh.keyframes.fetch_add(1, Ordering::Release);
    assert!(!p.eng.cohorts[i].pass_due(&views[i], later));
}

/// What the encoder finished for viewers now gone is nobody's: not the next viewer's budget,
/// nor a keyframe it never saw.
#[test]
fn a_cohort_starts_over_when_its_viewers_left() {
    let mut p = pair();
    p.still();
    p.ack_h264();
    p.still();
    let id = p.h264.id;
    p.hub.remove_client(id);
    let sh = p.cohort(Codec::H264).shared.clone();
    sh.keyframes.fetch_add(1, Ordering::Release);
    sh.paintover_bytes.fetch_add(1_000_000, Ordering::Release);
    p.still();
    p.still();
    let r = &p.cohort(Codec::H264).refine;
    assert_eq!((r.burst.left, r.burst.backoff), (0, 0));
    assert_eq!(r.keyframes, sh.keyframes.load(Ordering::Relaxed));
    assert_eq!(r.burst.spent, sh.paintover_bytes.load(Ordering::Relaxed));
    assert!(!r.refiner.any_pending());
}

/// None of what bounds passes by QP touches plain ones: they wait for the shortest gap, whatever
/// was spent and however often, and for nobody's acknowledgement.
#[test]
fn plain_passes_have_no_budget_and_no_backoff() {
    let now = Instant::now();
    let mut b = Burst::new(3, GAP, now);
    b.account(now, 2000, 0);
    for i in 1..5 {
        b.account(now, 2000, 500_000 * i);
        b.moved(now);
        for _ in 0..3 {
            b.pass(now);
        }
    }
    b.moved(now);
    assert!(b.gap(now) > GAP, "backed off");
    assert!(!b.funded(), "and over budget");
    b.by_qp = false;
    for i in 0..8 {
        let t = now + Duration::from_secs(i);
        assert_eq!(b.gap(t), GAP);
        b.moved(t);
        assert!(b.due(t + GAP));
        assert_eq!(passes(&mut b, t + GAP), [None, None, None]);
    }
}

/// Damage goes to whoever can take it; a capture made for another cohort sends this one nothing.
#[test]
fn a_cohort_gets_no_job_for_anothers_pass() {
    let mut p = pair();
    p.finish();
    let plain = p.cohort(Codec::Hevc).shared.clone();
    let done = p.hub.stats.encoded.load(Ordering::Relaxed);
    p.eng.cohorts.iter_mut().for_each(|c| {
        if c.refine.burst.by_qp {
            c.refine.burst.moved(Instant::now());
            c.refine.refiner.mark_all();
        }
    });
    let before = plain.busy.load(Ordering::Relaxed);
    p.still();
    assert_eq!(plain.busy.load(Ordering::Relaxed), before);
    assert_eq!(p.hub.stats.encoded.load(Ordering::Relaxed), done + 1);
}

#[test]
fn buffers_are_reused_once_the_encoders_let_go() {
    let full = Band { y0: 0, y1: 32 };
    let mut pool = Pool::new(32, 32, full);
    let mut converted = Vec::new();
    let i = pool.free().unwrap();
    let a = pool.fill(i, Some(Band { y0: 0, y1: 16 }), |_, b| {
        converted.push((b.y0, b.y1))
    });
    let j = pool.free().unwrap();
    assert_ne!(i, j, "a buffer an encoder holds is not free");
    let b = pool.fill(j, Some(Band { y0: 16, y1: 32 }), |_, b| {
        converted.push((b.y0, b.y1))
    });
    let mut held = vec![a, b];
    while let Some(k) = pool.free() {
        held.push(pool.fill(k, None, |_, _| {}));
    }
    assert_eq!(
        held.len(),
        MAX_BUFS,
        "the pool grows to its cap, no further"
    );
    drop(held);
    let k = pool.free().unwrap();
    assert!(k < 2);
    let _ = pool.fill(k, None, |_, b| converted.push((b.y0, b.y1)));
    // Each buffer converts what it missed: the whole screen at first, then the other's band.
    assert_eq!(converted[0], (0, 32));
    assert_eq!(converted[1], (0, 32));
    assert_eq!(converted[2], if k == 0 { (16, 32) } else { (0, 16) });
}

/// NAL unit types of an HEVC Annex-B access unit.
#[cfg(target_os = "macos")]
fn hevc_nal_types(d: &[u8]) -> Vec<u8> {
    (0..d.len().saturating_sub(3))
        .filter(|&i| d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1)
        .map(|i| (d[i + 3] >> 1) & 0x3f)
        .collect()
}

/// The kyora-macos runner: VideoToolbox HEVC is offered, a viewer that decodes it gets
/// an HEVC cohort, and its frames are HEVC (parameter sets and an IRAP picture first).
#[cfg(target_os = "macos")]
#[test]
fn videotoolbox_hevc_negotiated() {
    use crate::encoder::caps::{host_providers, Registry, PROBE_TIMEOUT};
    let reg = Registry::probe(host_providers(true, false, true), PROBE_TIMEOUT);
    let base = negotiate::base_backend(&reg, encoder::Selection::Auto).unwrap();
    let cands = negotiate::candidates(&reg, base);
    if !cands.iter().any(|c| c.codec == Codec::Hevc) {
        assert!(
            std::env::var_os("STARFOLD_EXPECT_HEVC").is_none(),
            "no eligible HEVC encoder: {:?}",
            reg.encoders
        );
        eprintln!("no eligible HEVC encoder on this Mac; skipped");
        return;
    }
    let hub = Hub::new();
    let open: Open = Arc::new(|c: &EncoderConfig| encoder::open(c));
    let mut eng = Engine::new(config(), hub.clone(), 1280, 720, &cands, open).unwrap();
    let (c, mut rx) = client(&hub);
    join_v2(&hub, &c, &[Codec::Hevc, Codec::H264]);
    push_at(&mut eng, 1280, 720);
    let m = drain(&mut rx);
    let cm = codec_msgs(&m);
    assert_eq!(cm[0]["codec"], "hevc", "{m:?}");
    let s = cm[0]["stripes"][0]["config"]["codec"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(s.starts_with("hvc1."), "{s}");
    assert_eq!(
        c.route.lock().choice.unwrap().cand.backend,
        Backend::VideoToolbox
    );
    assert!(c.codec_ready(1));
    // The first real picture may tell a configuration other than the sample's: that is
    // announced as a new epoch, which a viewer confirms like the first.
    let mut got = Vec::new();
    let mut epoch = 1;
    for _ in 0..20 {
        push_at(&mut eng, 1280, 720);
        while let Ok(m) = rx.try_recv() {
            match m {
                Out::Bin(b) => got.push(b),
                Out::Text(t) => {
                    let j: serde_json::Value = serde_json::from_str(&t).unwrap();
                    if j["t"] == "codec" {
                        println!("re-announced: {j}");
                        assert_eq!(j["codec"], "hevc");
                        epoch = j["epoch"].as_u64().unwrap() as u32;
                        assert!(c.codec_ready(epoch));
                    }
                }
                Out::Close(code, reason) => panic!("closed: {code} {reason}"),
            }
        }
    }
    let got: Vec<_> = got
        .into_iter()
        .filter(|b| b[16..20] == epoch.to_be_bytes())
        .collect();
    assert!(
        !got.is_empty(),
        "no frames in epoch {epoch}: encoded {}, keyframes {}, route {:?}",
        hub.stats.encoded.load(Ordering::Relaxed),
        hub.stats.keyframes.load(Ordering::Relaxed),
        c.route.lock().phase
    );
    let first = &got[0];
    assert_eq!(first[0], negotiate::VIDEO_V2);
    assert_eq!(first[1] & 1, 1, "starts with a keyframe");
    let types = hevc_nal_types(&first[20..]);
    assert!(
        types.contains(&32) && types.contains(&33) && types.contains(&34),
        "{types:?}"
    );
    assert!(types.iter().any(|t| (16..=21).contains(t)), "{types:?}");
    println!(
        "hevc negotiated: {s} from videotoolbox, {} frames, first NAL types {types:?}",
        got.len()
    );
}

const NO_DELAY: Duration = Duration::ZERO;
const GAP: Duration = Duration::from_millis(150);

/// One whole burst at `now`; bytes sent count towards the next one.
fn burst_of(b: &mut Burst, now: Instant, spent: u64) -> Vec<u8> {
    b.account(now, 0, spent);
    b.moved(now);
    std::iter::from_fn(|| b.due(now).then(|| take(b, now).unwrap())).collect()
}

#[test]
fn motion_stopping_refines_once_then_goes_quiet() {
    let now = Instant::now();
    let mut b = Burst::new(3, NO_DELAY, now);
    assert!(!b.due(now), "nothing to refine before any motion");
    assert_eq!(burst_of(&mut b, now, 0), [12, 12, 12]);
    assert!(!b.due(now));
}

#[test]
fn a_burst_waits_for_the_picture_to_stay_still() {
    let now = Instant::now();
    let mut b = Burst::new(3, GAP, now);
    b.moved(now);
    assert!(!b.due(now));
    assert!(!b.due(now + GAP / 2));
    assert!(b.due(now + GAP));
    b.moved(now + GAP / 2);
    assert!(!b.due(now + GAP), "motion starts the wait over");
}

#[test]
fn new_damage_cancels_the_rest_and_starts_over() {
    let now = Instant::now();
    let mut b = Burst::new(3, NO_DELAY, now);
    b.moved(now);
    take(&mut b, now);
    b.moved(now);
    assert_eq!(passes(&mut b, now).len(), 3);
    assert!(!b.due(now));
}

/// A cursor blinks: damage, a still moment, damage. Each blink refines only its own
/// blocks, a burst at most, then nothing is pending until the next one.
#[test]
fn a_blinking_cursor_does_not_storm() {
    let now = Instant::now();
    let mut b = Burst::new(3, NO_DELAY, now);
    let mut r = Refiner::new(100, 10);
    r.clear_all();
    let mut passes = 0;
    for _ in 0..10 {
        let mut dirty = vec![0u8; 100];
        dirty[42] = 1;
        r.mark(&dirty);
        b.moved(now);
        while b.due(now) {
            let Some((map, band)) = r.pending_map() else {
                b.stop();
                break;
            };
            assert_eq!(map.iter().filter(|&&m| m != 0).count(), 1);
            assert_eq!((band.y0, band.y1), (64, 80));
            b.pass(now);
            passes += 1;
            if b.left == 0 {
                r.clear_all();
            }
        }
        assert!(r.pending_map().is_none());
    }
    assert_eq!(passes, 30);
}

#[test]
fn a_constantly_changing_region_gets_no_burst() {
    let now = Instant::now();
    let mut b = Burst::new(3, GAP, now);
    for i in 0..5 {
        let t = now + GAP / 3 * i;
        b.moved(t);
        assert!(!b.due(t + GAP / 4));
    }
}

/// Stops `step` apart, each costing `cost`: the gap each next burst has to wait for.
fn gaps(cost: u64, step: Duration, n: u32) -> Vec<u128> {
    let start = Instant::now();
    let mut b = Burst::new(3, GAP, start);
    let mut out = Vec::new();
    for i in 0..n {
        let now = start + step * i;
        out.push(b.gap(now).as_millis());
        b.account(now, 0, cost * i as u64);
        b.moved(now);
        for _ in 0..3 {
            b.pass(now);
        }
    }
    out
}

#[test]
fn a_single_stop_refines_after_the_shortest_gap() {
    assert_eq!(gaps(500_000, Duration::from_secs(1), 1), [150]);
    let now = Instant::now();
    let mut b = Burst::new(3, GAP, now);
    b.account(now, 2000, 0);
    b.moved(now);
    assert!(b.due(now + GAP), "even at the lowest cap");
}

#[test]
fn repeated_costly_stops_back_off() {
    assert_eq!(
        gaps(500_000, Duration::from_secs(1), 8),
        [150, 150, 300, 600, 1200, 2400, 2400, 2400]
    );
}

#[test]
fn cheap_stops_do_not_back_off() {
    assert_eq!(
        gaps(2_000, Duration::from_secs(1), 6),
        [150, 150, 150, 150, 150, 150]
    );
}

#[test]
fn a_quiet_spell_ends_the_backoff() {
    let g = gaps(500_000, REFINE_QUIET, 6);
    assert_eq!(g, [150; 6], "stops this far apart aren't repeated");
    let start = Instant::now();
    let mut b = Burst::new(3, GAP, start);
    for i in 0..6 {
        let now = start + Duration::from_secs(i);
        b.account(now, 0, 500_000 * i as u32 as u64);
        b.moved(now);
        for _ in 0..3 {
            b.pass(now);
        }
    }
    let last = start + Duration::from_secs(5);
    let gap = |after: Duration| b.gap(last + after).as_millis();
    assert_eq!(gap(Duration::from_secs(1)), 2400);
    assert_eq!(gap(REFINE_QUIET), 1200);
    assert_eq!(gap(REFINE_QUIET * 3), 300);
    assert_eq!(gap(REFINE_QUIET * 4), 150);
}

const NEVER: u64 = 9999;

/// Costly pages that stand for `stand` ms, each sharp `took` ms after its burst starts, if it
/// stands that long: how long each one waits for its burst.
fn page_waits(stand: &[u64], took: u64, in_time: Option<u32>) -> Vec<u64> {
    let mut turned = Instant::now();
    let mut b = Burst {
        in_time,
        ..Burst::new(3, GAP, turned)
    };
    let mut spent = 0;
    let mut out = Vec::new();
    for &stand in stand {
        b.moved(turned);
        let mut wait = None;
        for ms in (0..stand).step_by(10) {
            let now = turned + Duration::from_millis(ms);
            b.account(now, 0, spent);
            if wait.is_none() && b.due(now) {
                wait = Some(ms);
                for _ in 0..3 {
                    b.pass(now);
                }
                spent += 500_000;
            }
            if wait.is_some_and(|w| ms >= w + took) {
                b.done.get_or_insert(now);
            }
        }
        out.push(wait.unwrap_or(NEVER));
        turned += Duration::from_millis(stand);
    }
    out
}

/// A reader turns a page every three seconds, and each is sharp before the next even after the
/// longest wait: waiting would save nothing.
#[test]
fn av1_pages_that_get_sharp_in_time_are_not_kept_waiting() {
    let backs_off = [150, 150, 300, 600, 1200, 2400, 2400, 2400];
    let av1 = |stand, took| page_waits(&[stand; 8], took, Some(0));
    assert_eq!(av1(3000, 300), [150, 150, 300, 150, 150, 150, 150, 150]);
    assert_eq!(page_waits(&[3000; 8], 300, None), backs_off, "x264");
    assert_eq!(av1(3000, 700), backs_off, "the longest wait leaves no time");
    assert_eq!(av1(2500, 300), backs_off);
    let short = av1(1500, 300);
    assert_eq!(short, [150, 150, 300, 600, 1200, NEVER, NEVER, NEVER]);
    let painted_in_two = page_waits(&[20, 2980].repeat(6), 300, Some(0));
    let pages: Vec<u64> = painted_in_two.into_iter().skip(1).step_by(2).collect();
    assert_eq!(pages, [150, 150, 300, 150, 150, 150]);
}

/// The first page that comes too soon ends the pace. The waits go on from where they were, worn
/// off by the time since: sharpening at a steady pace neither lengthens them nor holds them up.
#[test]
fn a_steady_pace_leaves_the_waits_after_it_alone() {
    let uneven = [3000, 3000, 3000, 3000, 3000, 1000, 3000, 3000, 3000, 3000];
    assert_eq!(
        page_waits(&uneven, 300, Some(0)),
        [150, 150, 300, 150, 150, 150, 300, 300, 600, 150]
    );
    let slow = [1500, 1500, 1500, 1500, 1500, 1500, 3000, 3000, 3000];
    let then = [&slow[..], &[4800, 1500, 2300, 3000]].concat();
    let waits = page_waits(&then, 300, Some(0));
    assert_eq!(waits[9..], [150, 150, 1200, 2400]);
    let without = page_waits(&then, 300, None);
    assert_eq!(without[9..], [2400, NEVER, 1200, 2400]);
    assert_eq!(waits[..9], without[..9]);
}

/// A burst costs what the one before it did, also if that was at a steady pace.
#[test]
fn a_cheap_steady_burst_ends_what_costly_ones_before_it_cost() {
    let start = Instant::now();
    let level = |last: u64| {
        let mut b = Burst::new(1, GAP, start);
        let bursts = [(0, 500_000), (STEADY, 500_000), (STEADY, last), (0, 0)];
        for (s, (in_time, cost)) in (1..).zip(bursts) {
            b.in_time = Some(in_time);
            b.restart();
            b.pass(start + Duration::from_secs(s));
            b.spent += cost;
        }
        b.backoff
    };
    assert_eq!((level(0), level(500_000)), (0, 1));
}

/// Only a picture that was sharpened counts, with all the time it took: a keyframe that starts
/// the burst over doesn't make that shorter.
#[test]
fn a_page_counts_with_all_its_sharpening() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let counts = |bursts: &[(u64, u64)], stood: u64| {
        let mut b = Burst {
            in_time: Some(0),
            ..Burst::new(3, GAP, start)
        };
        b.moved(start);
        for &(from, to) in bursts {
            b.restart();
            b.pass(at(from));
            b.done = Some(at(to));
        }
        b.moved(at(stood));
        b.in_time == Some(1)
    };
    assert!(counts(&[(150, 950)], 3300));
    assert!(!counts(&[(150, 950)], 3200));
    assert!(!counts(&[(150, 950), (2000, 2100)], 3300));
    assert!(counts(&[(150, 950), (2000, 2100)], 4400));
    let mut idle = Burst {
        in_time: Some(0),
        ..Burst::new(3, GAP, start)
    };
    idle.done = Some(start);
    idle.moved(at(60_000));
    assert_eq!(idle.in_time, Some(0), "nothing was sharpened");
}

/// A page whose last pass is still with the encoder isn't done.
#[test]
fn a_page_is_done_once_its_last_pass_is_coded() {
    let left = Arc::new(AtomicUsize::new(3));
    let (_hub, mut eng, c, mut rx, mut t) = refining(config(), &left);
    while eng.cohorts[0].refine.burst.left > 0 {
        still(&mut eng, &mut t);
        acked(&c, &mut rx);
    }
    let Cohort { shared, refine, .. } = &mut eng.cohorts[0];
    for (busy, done) in [(1, None), (0, Some(t))] {
        shared.busy.store(busy, Ordering::Release);
        refine.update(shared, 30_000, t, false, false);
        assert_eq!(refine.burst.done, done);
    }
}

#[test]
fn the_next_viewer_starts_without_a_steady_pace() {
    let mut r = Refinement::new(&config(), true, (0, REFINE_FINEST), W, H);
    for n in [Some(STEADY), None] {
        r.burst.in_time = n;
        r.reset();
        assert_eq!(r.burst.in_time, n.map(|_| 0));
    }
}

/// Eight costly pages, one every three seconds, and eight more after a reset. The viewer's keys
/// change the picture `keys` ms after each page is due, the first one turning it; with none the
/// program turns it. How long each change waits for its first pass, and all the encoder is asked
/// for and when.
#[cfg(any(feature = "libaom", feature = "x264"))]
fn turned(
    (codec, backend): (Codec, Backend),
    keys: impl Fn(u64) -> Vec<u64>,
    prepare: impl Fn(&mut Burst),
) -> (Vec<u64>, Vec<(u64, Option<Refine>)>) {
    let hub = Hub::new();
    let left = Arc::new(AtomicUsize::new(0));
    let seen = Refines::default();
    let encoder = Candidate {
        codec,
        backend,
        hardware: false,
    };
    let opts = Opts {
        h264_refinable: Some(left.clone()),
        refines: Some(seen.clone()),
        ..Default::default()
    };
    let mut eng = engine(&hub, &[encoder], opts);
    let (c, mut rx) = client(&hub);
    join_v2(&hub, &c, &[codec]);
    push(&mut eng);
    ready(&c, &drain(&mut rx));
    push(&mut eng);
    acked(&c, &mut rx);
    prepare(&mut eng.cohorts[0].refine.burst);
    seen.lock().unwrap().clear();
    let key = InputEvent::Key {
        keysym: 0xff56,
        down: true,
    };
    let start = Instant::now();
    let (mut waits, mut asked) = (Vec::new(), Vec::new());
    for page in 0..16 {
        let due = 60_000 * (1 + page / 8) + 3000 * page;
        if page % 8 == 0 {
            let cohort = &mut eng.cohorts[0];
            cohort.refine.reset();
            cohort.refine.baseline(&cohort.shared);
        }
        let keys = keys(page);
        let mut changed = None;
        for ms in (0..3000).step_by(50) {
            let at = start + Duration::from_millis(due + ms);
            let pressed = keys.contains(&ms);
            if pressed {
                hub.note_input_at(&key, at);
            }
            let change = pressed || ms == 0;
            if change {
                left.store(3, Ordering::Relaxed);
                changed = Some(ms);
                waits.push(NEVER);
            }
            let band = change.then_some(Band { y0: 0, y1: H });
            capture(&mut eng, W, H, band, at);
            acked(&c, &mut rx);
            asked.extend(seen.lock().unwrap().drain(..).map(|(r, _)| (due + ms, r)));
            let cohort = &eng.cohorts[0];
            if cohort.refine.passed != at {
                continue;
            }
            if let Some(changed) = changed.take() {
                *waits.last_mut().unwrap() = ms - changed;
                let sent = &cohort.shared.paintover_bytes;
                sent.fetch_add(40_000, Ordering::Release);
            }
        }
    }
    (waits, asked)
}

#[cfg(feature = "libaom")]
const AOM: (Codec, Backend) = (Codec::Av1, Backend::Libaom);

#[cfg(feature = "libaom")]
#[test]
fn av1_pages_turned_at_a_steady_pace_are_sharpened_at_once() {
    for keys in [vec![], vec![0]] {
        let (waits, _) = turned(AOM, |_| keys.clone(), |_| ());
        assert_eq!(waits[..8], [150, 150, 300, 150, 150, 150, 150, 150]);
        assert_eq!(waits[8..], waits[..8], "keys: {keys:?}");
    }
}

/// Another key 0.3 to 1.1 s after the one that turned the page: no two pictures in a row stand
/// long, and the encoder is asked for the same at the same times as without the rule.
#[cfg(feature = "libaom")]
#[test]
fn av1_pages_that_change_again_are_sharpened_as_ever() {
    let again = |page| vec![0, 300 + 50 * (page * 7 % 17)];
    let without = |b: &mut Burst| b.in_time = None;
    let ruled = turned(AOM, again, |_| ());
    assert!(ruled.0.contains(&2400), "{:?}", ruled.0);
    assert_eq!(ruled, turned(AOM, again, without));
    let steady = |_| vec![0];
    assert_ne!(turned(AOM, steady, |_| ()), turned(AOM, steady, without));
}

#[cfg(feature = "x264")]
#[test]
fn x264_keeps_its_waits() {
    let x264 = (Codec::H264, Backend::X264);
    let (waits, _) = turned(x264, |_| vec![], |b| assert_eq!(b.in_time, None));
    assert_eq!(waits[..8], [150, 150, 300, 600, 1200, 2400, 2400, 2400]);
    assert_eq!(waits[8..], waits[..8]);
}

/// A page is done when the encoder has nothing left that it may sharpen now: the finest passes
/// wait for whoever turned it with a key. The next change starts over.
#[test]
fn a_page_is_done_before_the_finest_passes() {
    let left = Arc::new(AtomicUsize::new(30));
    let (hub, mut eng, c, mut rx, t) = refining(config(), &left);
    eng.cohorts[0].refine.burst.first = 20;
    let key = crate::input::InputEvent::Key {
        keysym: 0xff56,
        down: true,
    };
    let t = t + Duration::from_secs(60);
    let at = |ms| t + Duration::from_millis(ms);
    hub.note_input_at(&key, t);
    capture(&mut eng, W, H, Some(Band { y0: 0, y1: H }), t);
    acked(&c, &mut rx);
    assert_eq!(eng.cohorts[0].refine.burst.done, None);
    for ms in (20..1500).step_by(20) {
        capture(&mut eng, W, H, None, at(ms));
        acked(&c, &mut rx);
    }
    assert_eq!(left.load(Ordering::Relaxed), 3, "the finest are to come");
    let done = eng.cohorts[0].refine.burst.done.expect("done for now");
    assert!(done < at(1500));
    for ms in (1500..4000).step_by(20) {
        capture(&mut eng, W, H, None, at(ms));
        acked(&c, &mut rx);
    }
    assert_eq!(left.load(Ordering::Relaxed), 0);
    assert_eq!(eng.cohorts[0].refine.burst.done, Some(done));
    capture(&mut eng, W, H, Some(Band { y0: 0, y1: H }), at(4000));
    assert_eq!(eng.cohorts[0].refine.burst.done, None);
}

/// The picture keeps stopping for less than the gap: a burst every `REFINE_QUIET` or so
/// goes through anyway, and once the stops end the picture converges within the longest
/// gap, however much was spent.
#[test]
fn repeated_stops_keep_refining_now_and_then_and_converge_after() {
    let start = Instant::now();
    let mut b = Burst::new(3, GAP, start);
    let still = Duration::from_millis(450);
    let (mut bursts, mut spent) = (Vec::new(), 0);
    for i in 0..300u32 {
        let stop = start + Duration::from_millis(900) * i;
        b.account(stop, 2000, spent);
        b.moved(stop);
        if b.due(stop + still) {
            bursts.push(stop);
            spent += 100_000;
            for _ in 0..3 {
                b.pass(stop + still);
            }
        } else {
            b.stop();
        }
    }
    let spacing = |w: &[Instant]| (w[1] - w[0]).as_secs_f64();
    let late: Vec<f64> = bursts[bursts.len() / 2..].windows(2).map(spacing).collect();
    assert!(late.len() >= 15, "{} bursts", bursts.len());
    assert!(
        late.iter().all(|&s| s < 2.0 * REFINE_QUIET.as_secs_f64()),
        "{late:?}"
    );
    let last = start + Duration::from_millis(900) * 300;
    b.moved(last);
    let settled = last + GAP * (1 << REFINE_MAX_BACKOFF) + Duration::from_secs(5);
    b.account(settled, 2000, spent);
    assert!(b.due(settled));
}

#[test]
fn spending_the_share_holds_a_burst_until_it_refills() {
    let now = Instant::now();
    let mut b = Burst::new(3, NO_DELAY, now);
    // 2 Mbit/s: 25 KB/s, 250 KB over the window.
    b.account(now, 2000, 0);
    assert_eq!(b.tokens, 250_000.0);
    b.moved(now);
    assert!(b.due(now), "a full window pays for a burst");
    b.pass(now);
    b.account(now, 2000, 300_000);
    assert!(b.due(now), "one under way finishes");
    b.pass(now);
    b.pass(now);
    b.moved(now);
    assert!(!b.due(now), "over budget");
    assert_eq!(b.wait_ms(now), 100);
    let later = now + Duration::from_millis(1900);
    b.account(later, 2000, 300_000);
    assert!(!b.due(later));
    let later = now + Duration::from_millis(2100);
    b.account(later, 2000, 300_000);
    assert!(b.due(later), "refilled: the picture still converges");
}

#[test]
fn an_uncapped_stream_has_no_byte_budget() {
    let now = Instant::now();
    let mut b = Burst::new(3, NO_DELAY, now);
    b.account(now, 0, u32::MAX as u64);
    b.moved(now);
    assert!(b.due(now));
}

#[test]
fn what_an_uncapped_stream_spent_is_no_debt_under_a_cap() {
    let now = Instant::now();
    let mut b = Burst::new(3, NO_DELAY, now);
    b.account(now, 0, 0);
    b.account(now, 0, 1_000_000);
    b.account(now, 0, 2_000_000);
    b.account(now, 2000, 2_000_000);
    b.moved(now);
    assert!(b.due(now));
}

fn refines_through(cand: Candidate) -> Vec<(Option<Refine>, u32)> {
    refines_through_holding(cand, false)
}

/// Every encode's refine option and rate, on encoders that do or don't `hold` their cap.
fn refines_through_holding(cand: Candidate, holds: bool) -> Vec<(Option<Refine>, u32)> {
    let seen = Refines::default();
    let hub = Hub::new();
    let cands = [cand];
    let mut eng = engine(
        &hub,
        &cands,
        Opts {
            refines: Some(seen.clone()),
            h264_hw_holds: holds,
            ..Default::default()
        },
    );
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    push(&mut eng);
    acked(&c, &mut rx);
    let mut t = Instant::now();
    seen.lock().unwrap().clear();
    still(&mut eng, &mut t);
    let got = seen.lock().unwrap().clone();
    got
}

#[test]
fn a_pass_reaches_software_h264_with_its_budget_and_no_rate_change() {
    let seen = refines_through(H264);
    let (refine, kbps) = seen.last().copied().unwrap();
    let start = START_KBPS as usize;
    assert_eq!(
        refine,
        Some(Refine {
            qp: 12,
            max_bytes: Some(start * REFINE_PASS_MS / 8 * REFINE_PLAN_PCT / 100),
        })
    );
    assert_ne!(
        kbps,
        stripe_share(START_KBPS as u32, 1, false) * 2,
        "paint-over rate applied"
    );
}

/// A capped x264 stream that may run at CRF 0 keeps its plain paint-over; every other one
/// refines by QP as its backend does.
#[test]
fn qp_refinement_needs_a_crf_above_0_on_a_capped_x264_stream() {
    let at = |crf: f32, paintover_crf: f32, max_kbps: u32| VideoConfig {
        crf,
        paintover_crf,
        max_kbps,
        ..config()
    };
    assert!(qp_refinement(&at(0.0, 0.0, 30000), Backend::FakeH264));
    #[cfg(feature = "x264")]
    {
        assert!(qp_refinement(&config(), Backend::X264));
        assert!(!qp_refinement(&at(24.0, 0.0, 30000), Backend::X264));
        assert!(!qp_refinement(&at(0.0, 16.0, 30000), Backend::X264));
        assert!(qp_refinement(&at(24.0, 0.0, 0), Backend::X264));
    }
}

#[test]
fn only_x264_refines_to_an_explicit_paintover_crf() {
    let cfg = VideoConfig {
        paintover_qp: Some(0),
        ..config()
    };
    assert_eq!(finest_qp(&cfg, Backend::FakeH264), 12, "x264's setting");
    assert_eq!(finest_qp(&config(), Backend::FakeH264), 12);
}

/// An explicit --paintover-crf on x264 is where its passes end, and what the encoder is
/// asked whether it can still sharpen to.
#[cfg(feature = "x264")]
#[test]
fn x264_refines_down_to_an_explicit_paintover_crf() {
    let x264 = Candidate {
        backend: Backend::X264,
        ..H264
    };
    assert_eq!(finest_qp(&config(), Backend::X264), 12);
    let cfg = VideoConfig {
        paintover_qp: Some(0),
        ..config()
    };
    assert_eq!(finest_qp(&cfg, Backend::X264), 0);
    let mut b = Burst {
        finest: finest_qp(&cfg, x264.backend),
        ..Burst::new(3, NO_DELAY, Instant::now())
    };
    let now = Instant::now();
    b.moved(now);
    assert_eq!(passes(&mut b, now), [Some(0), Some(0), Some(0)]);
}

#[cfg(feature = "x264")]
#[test]
fn x264_takes_the_same_passes_and_budget() {
    let x264 = Candidate {
        backend: Backend::X264,
        ..H264
    };
    assert_eq!(refines_through(x264), refines_through(H264));
    assert!(refines_through(x264)
        .iter()
        .any(|(r, _)| r.is_some_and(|r| r.max_bytes.is_some())));
}

/// A legacy viewer on software H.264 whose encoder has `left` refining passes' worth to sharpen:
/// the QP of every pass over `turns` still turns, each acked.
fn tail(left: usize, turns: usize, motion_at: Option<usize>) -> Vec<u8> {
    let seen = Refines::default();
    let hub = Hub::new();
    let opts = Opts {
        refines: Some(seen.clone()),
        h264_refinable: Some(Arc::new(AtomicUsize::new(left))),
        ..Default::default()
    };
    let mut eng = engine(&hub, &[H264], opts);
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    push(&mut eng);
    acked(&c, &mut rx);
    let mut t = Instant::now();
    seen.lock().unwrap().clear();
    for i in 0..turns {
        if motion_at == Some(i) {
            t += Duration::from_secs(60);
            capture(&mut eng, W, H, Some(Band { y0: 0, y1: H }), t);
        } else {
            still(&mut eng, &mut t);
        }
        acked(&c, &mut rx);
    }
    let got = seen.lock().unwrap();
    got.iter().filter_map(|(r, _)| r.map(|r| r.qp)).collect()
}

#[test]
fn a_still_picture_is_refined_until_the_encoder_has_nothing_left() {
    assert_eq!(tail(6, 20, None), [12; 6]);
    assert_eq!(tail(0, 20, None), [12; 3], "the burst still runs");
}

#[test]
fn new_damage_starts_a_burst_over() {
    let left = Arc::new(AtomicUsize::new(100));
    let (_hub, mut eng, c, mut rx, mut t) = refining(config(), &left);
    for _ in 0..5 {
        still(&mut eng, &mut t);
        acked(&c, &mut rx);
    }
    assert!(eng.cohorts[0].refine.burst.tail);
    t += Duration::from_secs(60);
    capture(&mut eng, W, H, Some(Band { y0: 0, y1: H }), t);
    let burst = &eng.cohorts[0].refine.burst;
    assert_eq!((burst.tail, burst.left), (false, 3));
}

/// A legacy viewer on software H.264 over `cfg`, its first stripe's encoder with `left` refining
/// passes' worth to sharpen, the keyframe acked and its burst started.
fn refining(
    cfg: VideoConfig,
    left: &Arc<AtomicUsize>,
) -> (
    Arc<Hub>,
    Engine,
    Arc<Client>,
    UnboundedReceiver<Out>,
    Instant,
) {
    let hub = Hub::new();
    let opts = Opts {
        h264_refinable: Some(left.clone()),
        ..Default::default()
    };
    let mut eng = Engine::new(cfg, hub.clone(), W, H, &[H264], fakes(opts)).unwrap();
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    push(&mut eng);
    acked(&c, &mut rx);
    let mut t = Instant::now();
    still(&mut eng, &mut t);
    acked(&c, &mut rx);
    (hub, eng, c, rx, t)
}

/// A reader who turned page after page has made the burst wait for long. The new page is made
/// readable all the same, at no cost to the burst. What is finer than that waits.
#[test]
fn a_page_too_coarse_to_read_does_not_wait_for_the_burst() {
    let (seen, coarse) = (Refines::default(), Arc::new(AtomicBool::new(false)));
    let hub = Hub::new();
    let opts = Opts {
        refines: Some(seen.clone()),
        h264_refinable: Some(Arc::new(AtomicUsize::new(100))),
        h264_coarse: Some(coarse.clone()),
        ..Default::default()
    };
    let mut eng = Engine::new(config(), hub.clone(), W, H, &[H264], fakes(opts)).unwrap();
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    push(&mut eng);
    acked(&c, &mut rx);
    let turned = Instant::now() + Duration::from_secs(60);
    let mut passes = |eng: &mut Engine, at: Duration, band| -> Vec<(u8, usize)> {
        seen.lock().unwrap().clear();
        knows(&c, turned + at, 9000, 5.0);
        capture(eng, W, H, band, turned + at);
        let free = c.inflight.lock().back().is_some_and(|f| f.pass);
        acked(&c, &mut rx);
        let seen = seen.lock().unwrap();
        let passes = seen.iter().filter_map(|r| r.0);
        let passes: Vec<_> = passes.map(|r| (r.qp, r.max_bytes.unwrap())).collect();
        let rough = passes.first().is_some_and(|p| p.0 == REFINE_READABLE);
        assert_eq!(free, rough, "only those leave the bitrate target alone");
        passes
    };
    let waits = |eng: &mut Engine| {
        let b = &mut eng.cohorts[0].refine.burst;
        (b.backoff, b.last_burst) = (REFINE_MAX_BACKOFF, Some(turned));
        b.tokens = -1e9;
    };
    let ms = Duration::from_millis;
    let none: [(u8, usize); 0] = [];
    let rough = [(REFINE_READABLE, 9000)];
    waits(&mut eng);
    coarse.store(true, Ordering::Relaxed);
    let page = Some(Band { y0: 0, y1: H });
    assert_eq!(passes(&mut eng, Duration::ZERO, page), none);
    assert_eq!(passes(&mut eng, ms(49), None), none);
    assert_eq!(passes(&mut eng, ms(50), None), rough);
    let typed = |at| {
        let key = |down| crate::input::InputEvent::Key { keysym: 0x61, down };
        hub.note_input_at(&key(true), turned + at);
    };
    typed(Duration::ZERO);
    typed(ms(1));
    assert_eq!(passes(&mut eng, ms(149), None), none, "while keys go on");
    assert_eq!(passes(&mut eng, ms(150), None), rough);
    *hub.input_at.lock() = None;
    coarse.store(false, Ordering::Relaxed);
    assert_eq!(passes(&mut eng, ms(160), None), rough);
    assert_eq!(passes(&mut eng, ms(200), None), none, "it can be read");
    let c = &eng.cohorts[0];
    let (b, charged) = (&c.refine.burst, &c.shared.paintover_bytes);
    assert_eq!((b.left, b.backoff), (3, REFINE_MAX_BACKOFF));
    assert_eq!(charged.load(Ordering::Acquire), 0);
    assert_eq!(passes(&mut eng, ms(2399), None), none);
    eng.cohorts[0].refine.burst.tokens = 1e9;
    let whole = (REFINE_FINEST, 9000);
    assert_eq!(passes(&mut eng, ms(2400), None), [whole]);
    coarse.store(true, Ordering::Relaxed);
    let b = &mut eng.cohorts[0].refine.burst;
    assert_eq!(b.left, 0, "the others came early");
    (b.backoff, b.last_burst) = (0, None);
    let next = ms(10_000);
    assert_eq!(passes(&mut eng, next, page), none);
    assert_eq!(passes(&mut eng, next + ms(150), None), [whole], "it is due");
    assert_eq!(eng.cohorts[0].refine.burst.left, 2);
}

/// No pass takes more than the link carries in [`PASS_MS`], if the encoder can keep to that. For any
/// other the target alone counts.
#[test]
fn a_pass_takes_no_more_than_the_link_carries() {
    let planned = pass_bytes(8000, 1, false);
    let first = |coarse: Option<bool>, fits: usize| {
        let seen = Refines::default();
        let hub = Hub::new();
        let opts = Opts {
            refines: Some(seen.clone()),
            h264_refinable: Some(Arc::new(AtomicUsize::new(100))),
            h264_coarse: coarse.map(|c| Arc::new(AtomicBool::new(c))),
            ..Default::default()
        };
        let mut eng = Engine::new(config(), hub.clone(), W, H, &[H264], fakes(opts)).unwrap();
        let (c, mut rx) = client(&hub);
        join_legacy(&hub, &c);
        push(&mut eng);
        acked(&c, &mut rx);
        seen.lock().unwrap().clear();
        let later = Instant::now() + Duration::from_secs(1);
        *c.link.lock() = Link::default();
        if fits > 0 {
            knows(&c, later, fits, 5.0);
        }
        capture(&mut eng, W, H, None, later);
        acked(&c, &mut rx);
        let seen = seen.lock().unwrap();
        seen.iter().find_map(|r| r.0).unwrap().max_bytes.unwrap()
    };
    assert_eq!(first(Some(false), 9000), 9000);
    assert_eq!(first(Some(false), 2 * planned), planned);
    assert_eq!(first(Some(false), 1000), PASS_LEAST);
    assert_eq!(first(Some(false), 0), PASS_PROBE, "nothing known yet");
    assert_eq!(first(None, 9000), planned);
}

/// The first pass on an unknown link is tiny. Even one that brings nothing is a frame that comes back,
/// so the next one isn't.
#[test]
fn one_small_pass_is_enough() {
    let seen = Refines::default();
    let hub = Hub::new();
    let opts = Opts {
        refines: Some(seen.clone()),
        h264_refinable: Some(Arc::new(AtomicUsize::new(100))),
        h264_coarse: Some(Arc::new(AtomicBool::new(false))),
        ..Default::default()
    };
    let mut eng = Engine::new(config(), hub.clone(), W, H, &[H264], fakes(opts)).unwrap();
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    push(&mut eng);
    acked(&c, &mut rx);
    seen.lock().unwrap().clear();
    *c.link.lock() = Link::default();
    let later = Instant::now() + Duration::from_secs(1);
    for n in 0..3 {
        capture(&mut eng, W, H, None, later + Duration::from_millis(400) * n);
        acked(&c, &mut rx);
    }
    let sizes: Vec<_> = (seen.lock().unwrap().iter())
        .filter_map(|r| r.0.and_then(|r| r.max_bytes))
        .collect();
    assert_eq!(sizes, [PASS_PROBE, PASS_LEAST, PASS_LEAST]);
}

/// Tells the server that `fits` bytes take the client's link [`PASS_MS`], and that it is `away` ms away.
fn knows(c: &Client, now: Instant, fits: usize, away: f64) {
    let mut link = c.link.lock();
    *link = Link::default();
    link.acked(now, 100, away, true);
    link.acked(now, 2 * fits + 100, away + 2.0 * PASS_MS, true);
}

/// A link takes a larger first picture if a large frame of the last seconds came about as soon as a
/// small one, for its size. One late frame doesn't change that, one that tells a slow link does.
#[test]
fn a_link_is_roomy_if_a_large_frame_came_soon() {
    let now = Instant::now();
    let after = |frames: &[(usize, f64)], rtt: f64, secs: u64| {
        let mut link = Link::default();
        for &(bytes, ms) in frames {
            link.acked(now, bytes, ms, true);
        }
        link.roomy(now + Duration::from_secs(secs), 50_000, rtt)
    };
    let roomy = |frames: &[(usize, f64)]| after(frames, 2.0, 3);
    let (small, large) = ((300, 4.0), (60_000, 9.0));
    assert!(roomy(&[small, large]));
    assert!(roomy(&[small, (140_000, 28.0)]), "as fast for its size");
    assert!(roomy(&[small, large, (60_000, 20.0)]), "one was late");
    assert!(!after(&[small, large], 2.0, 11), "too long ago");
    assert!(!roomy(&[]), "nothing known");
    assert!(!roomy(&[small, (40_000, 5.0)]), "none was large");
    assert!(!roomy(&[large]), "nothing to compare with");
    assert!(!roomy(&[small, (60_000, 28.0)]), "20 Mbit/s");
    assert!(!roomy(&[small, large, (60_000, 28.0)]), "20 Mbit/s by now");
    assert!(
        !roomy(&[small, large, (300_000, 124.0)]),
        "the same, by more"
    );
    assert!(!roomy(&[small, large, (60_000, 244.0)]), "2 Mbit/s by now");
    assert!(
        !roomy(&[(300, 22.0), (60_000, 28.0)]),
        "the small one waited"
    );
    assert!(!roomy(&[(300, 32.0), (60_000, 28.0)]), "and longer");
    assert!(!roomy(&[(300, 10.0), (60_000, 8.0)]), "and a little");
    assert!(after(&[(300, 44.0), (60_000, 49.0)], 40.0, 3), "far away");
    let without_small = [(16_000, 4.0), (80_000, 10.0), (60_000, 244.0)];
    assert!(roomy(&without_small[..2]));
    assert!(
        !roomy(&without_small),
        "slow by now, with none small enough"
    );
}

/// A viewer that got a later frame instead answers for both: that tells nothing of the first.
#[test]
fn a_frame_that_was_not_answered_itself_shows_no_room() {
    let now = Instant::now();
    let roomy = |alone: bool| {
        let mut link = Link::default();
        link.acked(now, 300, 4.0, true);
        link.acked(now, 200_000, 30.0, alone);
        link.roomy(now, 50_000, 2.0)
    };
    assert!(roomy(true) && !roomy(false));
}

/// Another connection may take another way: what the last one carried says nothing.
#[test]
fn a_link_is_measured_again_after_a_move() {
    let now = Instant::now();
    let later = |secs| now + Duration::from_secs(secs);
    let mut link = Link::default();
    let large = |link: &mut Link, secs| {
        link.acked(later(secs), 300, 4.0, true);
        link.acked(later(secs), 60_000, 9.0, true);
        link.roomy(later(secs), 50_000, 2.0)
    };
    assert!(large(&mut link, 0));
    link.moved(later(1));
    assert!(!link.roomy(later(2), 50_000, 2.0));
    link.acked(later(2), 60_000, 9.0, true);
    assert!(!link.roomy(later(2), 50_000, 2.0), "the small one is older");
    assert!(large(&mut link, 3));
}

/// The first picture after a still screen may be larger only if every viewer's link has room for it.
/// One that doesn't answer may have become slow.
#[test]
fn a_larger_first_picture_needs_room_everywhere() {
    let roomy = |fits: &[usize], waits: bool| {
        let hub = Hub::new();
        let opts = Opts::default();
        let mut eng = Engine::new(config(), hub.clone(), W, H, &[H264], fakes(opts)).unwrap();
        let viewers: Vec<_> = fits.iter().map(|_| client(&hub)).collect();
        for (c, _) in &viewers {
            join_legacy(&hub, c);
        }
        push(&mut eng);
        let now = Instant::now();
        for ((c, _), &fits) in viewers.iter().zip(fits) {
            knows(c, now, fits, 5.0);
            let mut sent = c.inflight.lock();
            sent.truncate(waits as usize);
            for f in sent.iter_mut() {
                f.sent = now - Duration::from_secs(2);
            }
        }
        let views = eng.views();
        eng.update_refinement(&views, now);
        eng.cohorts[0].shared.roomy.load(Ordering::Relaxed)
    };
    let more = sharper(W, H);
    let (fast, slow) = (5 * more, 3 * more);
    assert!(roomy(&[fast], false));
    assert!(roomy(&[fast, fast], false));
    assert!(!roomy(&[slow], false));
    assert!(!roomy(&[fast, slow], false));
    assert!(!roomy(&[fast], true), "no answer for 2 s");
    let opts = Opts::default();
    let eng = Engine::new(config(), Hub::new(), W, H, &[H264], fakes(opts)).unwrap();
    let recording = &eng.views()[0];
    assert!(!recording.roomy(Instant::now(), more), "nobody to ask");
}

/// At 1080p a larger first picture needs 4.2 Mbit/s of target rate.
#[test]
fn a_low_target_rate_has_no_room_for_a_larger_picture() {
    let more = sharper(1920, 1080);
    assert!(affords(8000, more) && affords(4200, more) && affords(0, more));
    assert!(!affords(4100, more) && !affords(1000, more));
    assert!(affords(u32::MAX, sharper(15360, 8640)));
}

/// Where passes are sized by the link the next one goes out when the last should be through, not a
/// round trip later. Never behind two, and never on a guess without a cap or for other encoders.
#[test]
fn a_pass_follows_once_the_link_should_be_free() {
    for (coarse, max_kbps) in [(Some(false), 8000), (None, 8000), (Some(false), 0)] {
        let hub = Hub::new();
        let opts = Opts {
            h264_refinable: Some(Arc::new(AtomicUsize::new(100))),
            h264_coarse: coarse.map(|c| Arc::new(AtomicBool::new(c))),
            ..Default::default()
        };
        let cfg = VideoConfig {
            max_kbps,
            ..config()
        };
        let mut eng = Engine::new(cfg, hub.clone(), W, H, &[H264], fakes(opts)).unwrap();
        let (c, mut rx) = client(&hub);
        join_legacy(&hub, &c);
        push(&mut eng);
        acked(&c, &mut rx);
        let views = eng.views();
        let free = |fits: usize, sent: &[u64]| {
            let now = Instant::now();
            *c.link.lock() = Link::default();
            if fits > 0 {
                knows(&c, now, fits, 5.0);
            }
            *c.inflight.lock() = (sent.iter())
                .map(|&ms| Inflight {
                    id: 9,
                    sent: now - Duration::from_millis(ms),
                    bytes: 10_000,
                    held: false,
                    pass: false,
                    sharpens: false,
                })
                .collect();
            *c.acked_at.lock() = now - Duration::from_millis(500);
            let co = &eng.cohorts[0];
            (
                co.drained(&views[0], now),
                co.drains_ms(&views[0], now) < 100,
            )
        };
        let sized = coarse.is_some() && max_kbps > 0;
        assert_eq!(free(10_000, &[]), (true, false));
        assert_eq!(free(10_000, &[80]), (sized, false));
        assert_eq!(free(10_000, &[20]), (false, sized), "still on the link");
        assert_eq!(free(10_000, &[80, 70]), (false, false), "two");
        assert_eq!(free(0, &[80]), (false, false), "nothing known yet");
    }
}

/// A frame sent behind another starts when that one is through, which its ack tells.
#[test]
fn a_frame_behind_another_is_through_later() {
    let hub = Hub::new();
    let (c, _rx) = client(&hub);
    let now = Instant::now();
    knows(&c, now, 10_000, 20.0);
    c.inflight.lock().push_back(Inflight {
        id: 1,
        sent: now - Duration::from_millis(100),
        bytes: 10_000,
        held: false,
        pass: false,
        sharpens: false,
    });
    for (acked, begun) in [(500, 100.0), (50, 70.0)] {
        *c.acked_at.lock() = now - Duration::from_millis(acked);
        let at = c.through(now).unwrap();
        let late = (now - at).as_secs_f64() * 1000.0;
        assert!((late + PASS_MS - begun).abs() < 0.1, "{acked}: {late}");
    }
    let later = now + Duration::from_secs(6);
    assert_eq!(c.link.lock().pass(later), PASS_PROBE);
    assert!(c.through(later).is_none(), "a small one goes alone");
    *c.link.lock() = Link::default();
    c.link.lock().acked(now, 0, 20.0, true);
    assert!(c.through(now).is_none(), "a frame of no bytes says nothing");
}

/// A link and the passes on it, one after the other: `kbps`, and `away` ms to the viewer. Each pass is
/// planned by [`Link::pass`] and ends somewhere below that, as x264's do.
struct Passes {
    link: Link,
    now: Instant,
    sent: usize,
    /// Bytes of the picture that answers a key, one each second. 0: nobody types.
    answer: usize,
    typed: Instant,
}

impl Passes {
    fn new(answer: usize) -> Self {
        let now = Instant::now();
        Passes {
            link: Link::default(),
            now,
            sent: 0,
            answer,
            typed: now,
        }
    }

    /// 0 to 10 ms, the same in every run.
    fn jitter(&self) -> f64 {
        [0.0, 4.0, 1.0, 10.0, 2.0, 0.0, 5.0, 3.0, 1.0, 7.0, 2.0][self.sent % 11]
    }

    fn send(&mut self, bytes: usize, (kbps, away): (f64, f64)) -> f64 {
        let own = bytes as f64 * 8.0 / kbps;
        let ms = away + own + self.jitter();
        self.now += Duration::from_secs_f64(ms / 1000.0);
        self.sent += 1;
        self.link.acked(self.now, bytes, ms, true);
        own
    }

    /// For `secs` on this link: the longest pass, and the median plan of the last ones.
    fn run(&mut self, secs: u64, link: (f64, f64)) -> (f64, usize) {
        let end = self.now + Duration::from_secs(secs);
        let (mut longest, mut sizes) = (0.0, Vec::new());
        while self.now < end {
            if self.answer > 0 && self.now - self.typed >= Duration::from_secs(1) {
                self.typed = self.now;
                self.send(self.answer, link);
            }
            let plan = self.link.pass(self.now);
            let ends = [10, 5, 8, 3, 9, 6, 10][self.sent % 7];
            longest = f64::max(longest, self.send(plan * ends / 10, link));
            sizes.push(plan);
        }
        let mut last = sizes.split_off(sizes.len().saturating_sub(9));
        last.sort();
        (longest, last[last.len() / 2])
    }
}

/// Passes one after the other, each alone on the link, whatever the pictures between them weigh. From a
/// second after the link has changed none takes much longer than planned, and some seconds after it has
/// forgotten the old one they have the right size again.
#[test]
fn passes_fit_the_link_whatever_it_does() {
    let links = [
        (500.0, 81.0),
        (2000.0, 200.0),
        (5000.0, 40.0),
        (20_000.0, 40.0),
        (100_000.0, 200.0),
    ];
    for answer in [0, 500, 1000, 1500, 4000] {
        for before in links {
            for after in links {
                let mut p = Passes::new(answer);
                p.send(58_000, before);
                let least = |(kbps, _): (f64, f64)| PASS_MS.max(PASS_LEAST as f64 * 8.0 / kbps);
                let (longest, _) = p.run(5, before);
                assert!(longest < 1.5 * least(before), "{before:?}: {longest}");
                p.run(1, after);
                let (longest, _) = p.run(25, after);
                assert!(
                    longest < 1.5 * least(after),
                    "{answer} {before:?} {after:?}: {longest}"
                );
                let (_, bytes) = p.run(2, after);
                let right = (after.0 * PASS_MS / 8.0).max(PASS_LEAST as f64);
                assert!(
                    bytes as f64 > 0.6 * right,
                    "{answer} {before:?} {after:?}: {bytes}"
                );
            }
        }
    }
}

#[test]
fn the_link_is_known_by_its_last_frames() {
    let start = Instant::now();
    let after = |link: &mut Link, secs: u64, bytes, ms, alone| {
        let now = start + Duration::from_secs(secs);
        link.acked(now, bytes, ms, alone);
        link.pass(now)
    };
    let mut l = Link::default();
    assert_eq!(l.pass(start), PASS_PROBE, "nothing known");
    for (secs, bytes, ms, alone, size, why) in [
        (0, 100_000, 445.0, true, PASS_PROBE, "distance or speed?"),
        (0, 500, 47.0, true, 10_000, "that tells"),
        (1, 20_500, 87.0, true, 20_000, "twice as fast"),
        (1, 20_500, 207.0, true, 5000, "slower"),
        (1, 100, 27.0, false, 5000, "it wasn't alone"),
        (1, 6600, 47.0, true, 8800, "at least that fast"),
        (1, 3000, 47.0, true, 8800, "it needn't be slower"),
        (1, 12_000, 45.0, true, 8800, "the small one waited, or this"),
        (1, 4000, 46.0, true, 8800, "as good as a small one"),
        (1, 8000, 87.0, true, 7500, "but not beside this"),
        (6, 9000, 87.0, true, PASS_PROBE, "no small frame lately"),
    ] {
        assert_eq!(after(&mut l, secs, bytes, ms, alone), size, "{why}");
    }
    let later = start + Duration::from_secs(17);
    assert_eq!(l.pass(later), PASS_PROBE, "forgotten");
    let mut l = Link::default();
    l.acked(start, 900, 47.0, true);
    let why = "too large beside a pass that ends early";
    assert_eq!(l.pass(start), PASS_PROBE, "{why}");
}

/// What the link was before a change never comes back, whichever of the old frames is forgotten first.
#[test]
fn a_link_that_changed_is_not_what_it_was() {
    let start = Instant::now();
    let at = |secs: u64| start + Duration::from_secs(secs);
    let mut nearer = Link::default();
    nearer.acked(at(0), 500, 47.0, true);
    nearer.acked(at(1), 9000, 20.0, true);
    assert_eq!(nearer.pass(at(1)), PASS_PROBE);
    nearer.acked(at(1), 500, 20.0, true);
    assert_eq!(nearer.pass(at(1)), 12_000);

    let mut slower = Link::default();
    slower.acked(at(0), 500, 20.0, true);
    slower.acked(at(1), 400_000, 70.0, true);
    assert_eq!(slower.pass(at(1)), 319_600);
    slower.acked(at(2), 20_000, 121.0, true);
    assert_eq!(slower.pass(at(2)), 7722);
    slower.acked(at(9), 5500, 62.0, true);
    assert_eq!(slower.pass(at(10)), PASS_PROBE);
}

/// Its time counts only if the frame had the link to itself, and a pass says as much as any other.
#[test]
fn an_ack_tells_the_link_whether_the_frame_was_alone() {
    for (frames, behind, pass, size) in [
        (1, false, false, 10_000),
        (1, false, true, 10_000),
        (1, true, false, PASS_PROBE),
        (2, false, false, PASS_PROBE),
    ] {
        let hub = Hub::new();
        let (c, _rx) = client(&hub);
        let now = Instant::now();
        let sent = now - Duration::from_millis(47);
        c.link.lock().acked(now, 100_000, 445.0, true);
        *c.acked_at.lock() = match behind {
            true => now - Duration::from_millis(9),
            false => now - Duration::from_millis(60),
        };
        for id in 1..=frames {
            c.inflight.lock().push_back(Inflight {
                id,
                sent,
                bytes: 500,
                held: false,
                pass,
                sharpens: false,
            });
        }
        c.on_ack_at(frames, now);
        assert_eq!(c.link.lock().pass(now), size, "{frames} {behind}");
    }
}

/// An ack got lost and the next frame's stands for both: that the first one took long still counts, but
/// not as a queue.
#[test]
fn an_ack_tells_about_the_frames_before_it() {
    for held in [false, true] {
        let hub = Hub::new();
        let (c, _rx) = client(&hub);
        let now = Instant::now();
        knows(&c, now, 10_000, 5.0);
        let base = c.delay.lock().base_ms;
        for (id, bytes, ms) in [(1, 10_000, 205), (2, 300, 190)] {
            c.inflight.lock().push_back(Inflight {
                id,
                sent: now - Duration::from_millis(ms),
                bytes,
                held: held && id == 2,
                pass: false,
                sharpens: false,
            });
        }
        c.on_ack_at(2, now);
        assert_eq!(c.link.lock().pass(now), PASS_LEAST);
        let own = if held { base } else { 190.0 };
        assert_eq!(c.delay.lock().base_ms, own);
    }
}

/// To the bitrate control it is as if the passes that make a page readable had never been sent, bit for
/// bit, while its base expires, its windows close, acks are skipped or come twice and frames wait for
/// decoders.
#[test]
fn the_bitrate_control_never_sees_these_passes() {
    let judged = |passes: u64| {
        let hub = Hub::new();
        let (c, _rx) = client(&hub);
        let start = Instant::now();
        let ms = |ms: u64| start + Duration::from_millis(ms);
        c.delay.lock().base_at = start;
        c.delivered.lock().window_start = start;
        let mut id = 0;
        let mut send = |at: u64, bytes, held, pass| {
            id += 1;
            c.inflight.lock().push_back(Inflight {
                id,
                sent: ms(at),
                bytes,
                held,
                pass,
                sharpens: false,
            });
            id
        };
        let mut seen = Vec::new();
        for n in 0..60 {
            let (took, bytes) =
                [(440, 100_000), (52, 3000), (45, 500), (300, 58_000)][n as usize % 4];
            let at = n * 1000;
            let mut last = send(at, bytes, n % 5 == 3, false);
            if n % 3 == 2 {
                if passes > 0 {
                    send(at + 5, 4000, false, true);
                }
                last = send(at + 10, 800, false, false);
            }
            c.on_ack_at(last, ms(at + took));
            for p in 0..passes {
                let sent = at + 460 + p * 50;
                let pass = send(sent, 500 + 900 * p as usize, p % 4 == 1, true);
                c.on_ack_at(pass, ms(sent + 41 + p % 7));
                c.on_ack_at(pass, ms(sent + 48));
                c.on_ack_at(pass - p.min(1) as u32, ms(sent + 49));
            }
            let (e, d) = (c.delay.lock(), c.delivered.lock());
            seen.push((e.base_ms, e.base_at - start, e.queue_ms));
            seen.push((d.rate_bps, d.window_start - start, d.bytes as f64));
        }
        seen
    };
    assert_eq!(judged(0), judged(10));
}

/// A pass that takes long doesn't lower the target, not even while it is on its way. A frame that
/// takes as long does, also behind a pass.
#[test]
fn a_slow_pass_leaves_the_target_alone() {
    for (passes, falls) in [
        (&[true][..], false),
        (&[false], true),
        (&[true, false], true),
    ] {
        let hub = Hub::new();
        let mut eng = engine(&hub, &[H264], Opts::default());
        let (c, mut rx) = client(&hub);
        join_early(&hub, &c, &[Codec::H264]);
        push(&mut eng);
        assert!(c.codec_ready(1));
        acked(&c, &mut rx);
        for &pass in passes {
            c.inflight.lock().push_back(Inflight {
                id: 9,
                sent: Instant::now() - Duration::from_secs(1),
                bytes: 5000,
                held: false,
                pass,
                sharpens: false,
            });
        }
        let clients = hub.cohort_clients(eng.cohorts[0].shared.id);
        let rc = &mut eng.cohorts[0].rc;
        let target = rc.target;
        rc.last_eval -= Duration::from_secs(1);
        rc.update(&clients, Instant::now());
        assert_eq!(rc.target < target, falls, "{passes:?}");
    }
}

/// An ack for a pass that also answers for the frame before it: its bytes count, a time nobody knows.
#[test]
fn a_pass_answers_for_the_frame_before_it() {
    let hub = Hub::new();
    let (c, _rx) = client(&hub);
    let now = Instant::now();
    c.delay.lock().base_ms = 5.0;
    c.delivered.lock().window_start = now;
    for (id, pass) in [(1, false), (2, true)] {
        c.inflight.lock().push_back(Inflight {
            id,
            sent: now,
            bytes: 5000,
            held: false,
            pass,
            sharpens: false,
        });
    }
    c.on_ack_at(2, now + Duration::from_millis(400));
    assert_eq!(c.delay.lock().queue_ms, 0.0);
    assert_eq!(c.delivered.lock().bytes, 5000);
}

/// The link asks for passes of its size, unless others watch along who answer: then a viewer that
/// hasn't for a while doesn't count. The smallest wins.
#[test]
fn the_slowest_viewer_that_answers_sizes_the_passes() {
    let hub = Hub::new();
    let mut eng =
        Engine::new(config(), hub.clone(), W, H, &[H264], fakes(Opts::default())).unwrap();
    let viewers: Vec<_> = (0..2).map(|_| client(&hub)).collect();
    let silent = |c: &Client| {
        c.inflight.lock().clear();
        c.inflight.lock().push_back(Inflight {
            id: 1,
            sent: Instant::now() - Duration::from_millis(REFINE_DRAIN_MS as u64 + 500),
            bytes: 5000,
            held: false,
            pass: false,
            sharpens: false,
        });
    };
    for (c, _) in &viewers {
        join_legacy(&hub, c);
    }
    eng.replan();
    let now = Instant::now();
    let pass = |eng: &Engine| eng.views()[0].pass(now).unwrap();
    knows(&viewers[0].0, now, 5000, 5.0);
    assert_eq!(pass(&eng), PASS_PROBE, "nobody knows the other");
    knows(&viewers[1].0, now, 9000, 5.0);
    assert_eq!(pass(&eng), 5000);
    silent(&viewers[0].0);
    assert_eq!(pass(&eng), 9000);
    silent(&viewers[1].0);
    assert_eq!(pass(&eng), 5000);
}

#[test]
fn tail_bytes_cost_the_next_burst_nothing() {
    let left = Arc::new(AtomicUsize::new(10));
    let (hub, mut eng, c, mut rx, mut t) = refining(config(), &left);
    for _ in 0..3 {
        still(&mut eng, &mut t);
        acked(&c, &mut rx);
    }
    let charged = eng.cohorts[0]
        .shared
        .paintover_bytes
        .load(Ordering::Acquire);
    let sent = hub.stats.paintover_bytes.load(Ordering::Relaxed);
    assert!(charged > 0, "the burst is charged");
    for _ in 0..20 {
        still(&mut eng, &mut t);
        acked(&c, &mut rx);
    }
    assert_eq!(left.load(Ordering::Relaxed), 0, "the tail ran");
    assert!(hub.stats.paintover_bytes.load(Ordering::Relaxed) > sent);
    assert_eq!(
        eng.cohorts[0]
            .shared
            .paintover_bytes
            .load(Ordering::Acquire),
        charged,
        "the tail is not"
    );
}

/// The top stripe's blocks were sharpened on a motion frame (no longer pending), yet its
/// encoder can still sharpen: the tail keeps reaching it until it can't.
#[test]
fn the_tail_reaches_every_stripe_that_can_still_sharpen() {
    let left = Arc::new(AtomicUsize::new(8));
    let (_hub, mut eng, c, mut rx, mut t) = refining(two_stripes(), &left);
    let (cols, rows) = (W.div_ceil(16) as usize, H.div_ceil(16) as usize);
    let r = &mut eng.cohorts[0].refine.refiner;
    for (i, p) in r.pending.iter_mut().enumerate() {
        *p &= i / cols >= rows / 2;
    }
    for _ in 0..30 {
        still(&mut eng, &mut t);
        acked(&c, &mut rx);
    }
    assert_eq!(left.load(Ordering::Relaxed), 0);
    assert!(
        !eng.cohorts[0].refine.refiner.any_pending(),
        "then it stops"
    );
}

/// The same where the passes while someone types had left that stripe nothing to sharpen.
#[test]
fn the_finest_passes_reach_every_stripe_that_can_still_sharpen() {
    let left = Arc::new(AtomicUsize::new(8));
    let (hub, mut eng, c, mut rx, mut t) = refining(two_stripes(), &left);
    let cols = W.div_ceil(16) as usize;
    let r = &mut eng.cohorts[0].refine;
    r.burst.first = 20;
    let half = r.refiner.pending.len() / cols / 2;
    for (i, p) in r.refiner.pending.iter_mut().enumerate() {
        *p &= i / cols >= half;
    }
    let click = crate::input::InputEvent::Button {
        button: 1,
        down: true,
    };
    for _ in 0..20 {
        hub.note_input_at(&click, t + Duration::from_millis(59_500));
        still(&mut eng, &mut t);
        acked(&c, &mut rx);
    }
    assert_eq!(left.load(Ordering::Relaxed), 3);
    for _ in 0..20 {
        still(&mut eng, &mut t);
        acked(&c, &mut rx);
    }
    assert_eq!(left.load(Ordering::Relaxed), 0);
}

/// Busy stop/start: `cycles` times motion then `still_ms` of still turns 50 ms apart, then a
/// last stop. Refining passes spend `fill` times their budget; `fall_to` drops the bitrate
/// target (kbit/s) at that stop.
struct Busy {
    cycles: usize,
    still_ms: u64,
    fill: f64,
    fall_to: Option<f64>,
}

struct BusyRun {
    /// From the last stop to its first pass.
    wait: Duration,
    /// Bytes charged against the share.
    charged: u64,
    /// The share of the target over every turn, plus the window it starts with.
    share: f64,
    /// The bitrate target when the last stop came (kbit/s).
    target_at_stop: u32,
    /// The least the budget held.
    min_tokens: f64,
    /// Turns a due burst waited for budget, and how many of them came after the last stop.
    held: usize,
    held_after_stop: usize,
    /// The budget when the last stop came.
    tokens_at_stop: f64,
    /// Refining passes taken.
    passes: usize,
}

fn stop_start(b: Busy) -> BusyRun {
    let seen = Refines::default();
    let hub = Hub::new();
    let opts = Opts {
        refines: Some(seen.clone()),
        refine_fill: Some(b.fill),
        ..Default::default()
    };
    let mut eng = engine(&hub, &[H264], opts);
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    push(&mut eng);
    acked(&c, &mut rx);
    // The target holds still unless the case drops it: a run slow enough to cross the
    // controller's wall-clock windows would otherwise ramp it.
    let rc = &mut eng.cohorts[0].rc;
    (rc.max, rc.target) = (START_KBPS, START_KBPS);
    let passes = || {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|r| r.0.is_some())
            .count()
    };
    let step = Duration::from_millis(50);
    let mut t = Instant::now();
    let per_s = |kbps: u32| kbps as f64 * 1000.0 / 8.0;
    let first = eng.cohorts[0].shared.target.load(Ordering::Relaxed);
    let mut run = BusyRun {
        wait: Duration::ZERO,
        charged: 0,
        share: per_s(first) * REFINE_SHARE * REFINE_WINDOW_S,
        target_at_stop: 0,
        min_tokens: f64::INFINITY,
        held: 0,
        held_after_stop: 0,
        tokens_at_stop: 0.0,
        passes: 0,
    };
    let mut turn = |eng: &mut Engine, run: &mut BusyRun, t: Instant, motion: bool| {
        let band = motion.then_some(Band { y0: 0, y1: H });
        capture(eng, W, H, band, t);
        acked(&c, &mut rx);
        let k = &eng.cohorts[0];
        run.share += per_s(k.shared.target.load(Ordering::Relaxed)) * REFINE_SHARE * 0.05;
        let burst = &k.refine.burst;
        run.min_tokens = run.min_tokens.min(burst.tokens);
        let waiting = burst.left == burst.len && !burst.tail && !burst.funded();
        let held = (waiting && t - burst.last_motion >= burst.gap(t)) as usize;
        run.held += held;
        if run.target_at_stop > 0 {
            run.held_after_stop += held;
        }
    };
    for _ in 0..b.cycles {
        turn(&mut eng, &mut run, t, true);
        for _ in 0..b.still_ms / 50 {
            t += step;
            turn(&mut eng, &mut run, t, false);
        }
        t += step;
    }
    if let Some(kbps) = b.fall_to {
        let rc = &mut eng.cohorts[0].rc;
        (rc.max, rc.target) = (kbps, kbps);
    }
    turn(&mut eng, &mut run, t, true);
    run.target_at_stop = eng.cohorts[0].shared.target.load(Ordering::Relaxed);
    run.tokens_at_stop = eng.cohorts[0].refine.burst.tokens;
    let stop = t;
    let before = passes();
    while passes() == before {
        t += step;
        turn(&mut eng, &mut run, t, false);
        assert!(t - stop < Duration::from_secs(120), "no pass at all");
    }
    run.wait = t - stop;
    run.charged = eng.cohorts[0]
        .shared
        .paintover_bytes
        .load(Ordering::Acquire);
    run.passes = passes();
    run
}

/// A burst is three 200 ms passes planned at 55%: refilled at a 10% share, 3.3 s of debt at
/// the target it was charged at. The first pass after a stop waits that, scaled by how far the
/// target has fallen since and by how far the passes overshot their plan, plus the longest gap.
fn bound(overshoot: f64, fall: f64) -> Duration {
    Duration::from_millis(150 << REFINE_MAX_BACKOFF)
        + Duration::from_secs_f64(3.3 * overshoot * fall)
        + Duration::from_millis(100)
}

/// What is typed, clicked or scrolled gets the link to itself until most programs have answered;
/// moving the pointer holds nothing back.
#[test]
fn input_holds_the_next_pass_back() {
    use InputEvent::*;
    let key = |down| Key { keysym: 0x61, down };
    let button = |down| Button { button: 1, down };
    for (ev, holds) in [
        (key(true), true),
        (key(false), false),
        (button(true), true),
        (button(false), false),
        (Scroll { dx: 0, dy: 1 }, true),
        (ScrollPx { dx: 0.0, dy: 12.0 }, true),
        (Move { x: 1, y: 2 }, false),
    ] {
        let left = Arc::new(AtomicUsize::new(100));
        let (hub, mut eng, c, mut rx, mut t) = refining(config(), &left);
        for _ in 0..5 {
            still(&mut eng, &mut t);
            acked(&c, &mut rx);
        }
        let mut passes = |at: Duration| {
            let before = left.load(Ordering::Relaxed);
            capture(&mut eng, W, H, None, t + at);
            acked(&c, &mut rx);
            let wait = eng.refine_wait_ms(&eng.views(), t + at);
            (before - left.load(Ordering::Relaxed), wait)
        };
        hub.note_input_at(&ev, t);
        let early = REFINE_HOLD - Duration::from_millis(1);
        assert_eq!(
            passes(early),
            (!holds as usize, if holds { 1 } else { 100 })
        );
        assert_eq!(passes(REFINE_HOLD).0, 1);
    }
}

/// A wheel turned at the end of a page holds passes back for a second, not for as long as it goes
/// on.
#[test]
fn input_without_a_break_holds_passes_back_for_a_second() {
    for (every, after) in [(80, 1040), (120, 1080), (250, 1000)] {
        let left = Arc::new(AtomicUsize::new(100));
        let (hub, mut eng, c, mut rx, mut t) = refining(config(), &left);
        for _ in 0..5 {
            still(&mut eng, &mut t);
            acked(&c, &mut rx);
        }
        let before = left.load(Ordering::Relaxed);
        let mut first = None;
        for ms in (0..1500).step_by(every) {
            let at = t + Duration::from_millis(ms);
            hub.note_input_at(&crate::input::InputEvent::Scroll { dx: 0, dy: 1 }, at);
            capture(&mut eng, W, H, None, at);
            acked(&c, &mut rx);
            if first.is_none() && left.load(Ordering::Relaxed) < before {
                first = Some(ms);
            }
        }
        assert_eq!(first, Some(after), "every {every} ms");
    }
}

/// While input goes on its answers leave out the blocks due for sharpening as long as passes fit
/// in between: beside a video none does. Right after input they are always left out. Input that
/// came after a pass was chosen still holds it back.
#[cfg(feature = "libaom")]
#[test]
fn an_answer_goes_out_alone() {
    let now = Instant::now();
    let ms = Duration::from_millis;
    let plan = |first: u8, change: bool, held: bool, run: Option<(u64, u64)>| {
        let mut r = Refinement::new(&config(), true, (first, REFINE_FINEST), W, H);
        r.passed = now - ms(run.map_or(0, |(_, passed)| passed));
        r.refiner.epoch = now - Duration::from_secs(10);
        r.refiner.last_refine = r.refiner.epoch;
        r.refiner.pending.fill(true);
        let mut dirty = vec![0; r.refiner.pending.len()];
        dirty[0] = 1;
        let f = Frame {
            buf: Arc::new(I420::new(W as usize, H as usize)),
            paintover: false,
            sharpens: false,
            paintover_final: false,
            refine_tail: false,
            refine_rough: false,
            refine_most: 0,
            held,
            run: run.map(|(run, _)| ms(run)),
            refine_qp: None,
            band: change.then_some(Band { y0: 0, y1: 16 }),
            mb_dirty: Some(Arc::new(dirty)),
            captured_at: now,
            marker_ms: -1,
        };
        r.plan(&f, false, false, true, true).map(|(f, _)| {
            let dirty = f.mb_dirty.unwrap();
            assert!(f.refine_qp.is_some() || dirty[0] != ALONG);
            assert!(f.refine_qp.is_some() || dirty[1..].iter().all(|d| [0, ALONG].contains(d)));
            assert_eq!(f.run.is_some(), run.is_some() && first == 0);
            (dirty.iter().filter(|&&d| d != 0).count(), f.refine_qp)
        })
    };
    let all = W.div_ceil(16) as usize * H.div_ceil(16) as usize;
    let aom = first_qp(encoder::Backend::Libaom);
    assert_eq!(plan(aom, true, true, None), Some((1, None)));
    assert_eq!(plan(aom, true, false, None), Some((all, None)));
    assert_eq!(plan(0, true, true, None), Some((1, None)));
    assert_eq!(plan(0, true, false, None), Some((all, None)));
    let on = Some((200, 200));
    assert_eq!(plan(0, true, false, Some((200, 9000))), Some((1, None)));
    assert_eq!(plan(0, true, false, Some((9000, 200))), Some((1, None)));
    assert_eq!(plan(0, true, false, Some((9000, 1100))), Some((all, None)));
    assert_eq!(plan(aom, true, false, on), Some((all, None)));
    assert_eq!(plan(aom, false, true, on), None);
    assert_eq!(plan(aom, false, false, on), Some((all, Some(20))));
    assert_eq!(plan(0, false, false, on), Some((all, Some(12))));
}

/// Input goes on from the second key until there is a break, and passes are small as long as it
/// does.
#[test]
fn passes_are_small_while_input_goes_on() {
    let left = Arc::new(AtomicUsize::new(100));
    let (hub, eng, _c, _rx, t) = refining(config(), &left);
    let key = crate::input::InputEvent::Key {
        keysym: 0x61,
        down: true,
    };
    let ms = |n| t + Duration::from_millis(n);
    assert_eq!(eng.run(t), None);
    hub.note_input_at(&key, t);
    assert_eq!(eng.run(ms(1)), None);
    hub.note_input_at(&key, ms(200));
    assert_eq!(eng.run(ms(499)), Some(Duration::from_millis(499)));
    assert_eq!(eng.run(ms(500)), None);
    hub.note_input_at(&key, ms(500));
    assert_eq!(eng.run(ms(501)), None);
    assert_eq!(pass_bytes(2000, 1, false), 27_500);
    assert_eq!(pass_bytes(2000, 1, true), 9_000);
}

/// A key holds back a pass the engine had already chosen, and the passes between keys reach the
/// encoder with the small budget.
#[test]
fn keys_reach_the_passes_through_the_engine() {
    let seen = Refines::default();
    let hub = Hub::new();
    let opts = Opts {
        refines: Some(seen.clone()),
        h264_refinable: Some(Arc::new(AtomicUsize::new(100))),
        ..Default::default()
    };
    let mut eng = engine(&hub, &[H264], opts);
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    push(&mut eng);
    acked(&c, &mut rx);
    let mut t = Instant::now();
    still(&mut eng, &mut t);
    acked(&c, &mut rx);
    let key = crate::input::InputEvent::Key {
        keysym: 0x61,
        down: true,
    };
    let budgets = || -> Vec<Option<usize>> {
        let seen: Vec<_> = seen.lock().unwrap().drain(..).collect();
        seen.iter()
            .filter_map(|(r, _)| r.map(|r| r.max_bytes))
            .collect()
    };
    let small = |eng: &Engine, run| {
        let target = eng.cohorts[0].shared.target.load(Ordering::Relaxed);
        Some(pass_bytes(target, 1, run))
    };
    budgets();

    t += Duration::from_secs(60);
    let views = eng.views();
    let turn = eng.turn(&views, 33.0, t);
    assert!(turn.passes[0]);
    hub.note_input_at(&key, t);
    let mut f = whole(W, H);
    f.band = None;
    eng.dispatch(&f, &views, &turn, t + Duration::from_millis(1));
    settle(&eng);
    assert_eq!(budgets(), []);

    hub.note_input_at(&key, t + Duration::from_millis(100));
    let at = t + Duration::from_millis(250);
    capture(&mut eng, W, H, None, at);
    assert_eq!(budgets(), [small(&eng, true)]);
    assert_eq!(eng.cohorts[0].refine.passed, at);
    acked(&c, &mut rx);
    still(&mut eng, &mut t);
    assert_eq!(budgets(), [small(&eng, false)]);
}

/// While someone types passes stop at the burst's first QP. The finer ones follow 2 s after the
/// last key, on a screen that hasn't changed since.
#[test]
fn the_finest_passes_wait_for_a_pause_in_the_input() {
    let left = Arc::new(AtomicUsize::new(30));
    let (hub, mut eng, c, mut rx, t) = refining(config(), &left);
    eng.cohorts[0].refine.burst.first = 20;
    let key = crate::input::InputEvent::Key {
        keysym: 0x61,
        down: true,
    };
    let t = t + Duration::from_secs(60);
    let mut run = |from: u64, to: u64, typing: bool| {
        for ms in (from..to).step_by(20) {
            let at = t + Duration::from_millis(ms);
            if typing && ms % 400 == 0 {
                hub.note_input_at(&key, at);
            }
            capture(&mut eng, W, H, None, at);
            acked(&c, &mut rx);
        }
        left.load(Ordering::Relaxed)
    };
    assert_eq!(run(0, 10_000, true), 3, "while typing");
    assert_eq!(run(10_000, 11_580, false), 3, "just after the last key");
    assert_eq!(run(11_580, 12_000, false), 0, "2 s after it");
}

/// The rest of a hold never rounds down to nothing: the loop would sleep on.
#[test]
fn the_last_microsecond_of_a_hold_still_wakes_the_loop() {
    let left = Arc::new(AtomicUsize::new(100));
    let (hub, mut eng, c, mut rx, mut t) = refining(config(), &left);
    for _ in 0..5 {
        still(&mut eng, &mut t);
        acked(&c, &mut rx);
    }
    hub.note_input_at(&crate::input::InputEvent::Scroll { dx: 0, dy: 1 }, t);
    let at = t + REFINE_HOLD - Duration::from_nanos(500);
    capture(&mut eng, W, H, None, at);
    acked(&c, &mut rx);
    assert_eq!(eng.refine_wait_ms(&eng.views(), at), 1);
}

#[test]
fn the_first_pass_after_a_busy_stop_comes_within_the_bound() {
    let busy = |cycles, fill, fall_to| {
        stop_start(Busy {
            cycles,
            still_ms: 1500,
            fill,
            fall_to,
        })
    };
    for cycles in [1, 3, 30] {
        let r = busy(cycles, 1.0, None);
        let b = bound(1.0, 1.0);
        assert!(
            r.wait <= b,
            "{cycles} cycle(s): first pass after {:?}, bound {b:?}",
            r.wait
        );
    }
    let r = busy(30, 1.8, None);
    let b = bound(1.8, 1.0);
    assert!(
        r.wait <= b,
        "passes 1.8x their plan: first pass after {:?}, bound {b:?}",
        r.wait
    );
    // Passes over their plan leave the budget in debt at the stop; the target then falls 4x.
    let r = busy(3, 1.8, Some(2000.0));
    assert!(r.tokens_at_stop < 0.0, "no debt to repay at the stop");
    assert!(r.held_after_stop > 0, "repayment never held the next burst");
    let fall = START_KBPS / r.target_at_stop as f64;
    let b = bound(1.8, fall);
    assert!(
        r.wait <= b,
        "target fell {fall}x: first pass after {:?}, bound {b:?}",
        r.wait
    );
}

/// Passes that overshoot their plan keep the budget in debt, so bursts wait for it; what is
/// charged still stays within the share of the target as it was, plus the window it starts with
/// and the last burst, which finishes once begun.
#[test]
fn a_busy_screen_keeps_its_charged_refinement_within_the_share() {
    let r = stop_start(Busy {
        cycles: 30,
        still_ms: 3000,
        fill: 1.8,
        fall_to: None,
    });
    assert!(
        r.min_tokens < 0.0 && r.held > 0,
        "the budget never held a burst back"
    );
    let last_burst = 3.0 * 1.8 * START_KBPS * 1000.0 / 8.0 * 0.2 * 0.55;
    // Each charged pass carries its stripe header; before the first turn the budget refills over
    // the real time setup took, under one 50 ms step.
    let slack = (r.passes * HDR) as f64 + START_KBPS * 1000.0 / 8.0 * REFINE_SHARE * 0.05;
    let allowed = r.share + last_burst + slack;
    assert!(
        (r.charged as f64) <= allowed,
        "charged {} against {allowed:.0} allowed",
        r.charged
    );
}

/// Frames skipped by flow control or a busy encoder don't count: the encoder budgets each frame
/// for the rate the cohort actually takes them at in motion, never below FPS_FLOOR, and a still
/// in between doesn't drag it down.
#[test]
fn the_encoder_budgets_for_the_rate_a_cohort_takes_frames_at() {
    let rates = Arc::new(StdMutex::new(Vec::new()));
    let hub = Hub::new();
    let opts = Opts {
        h264_rates: Some(rates.clone()),
        ..Default::default()
    };
    let mut eng = engine(&hub, &[H264], opts);
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    push(&mut eng);
    acked(&c, &mut rx);
    let mut t = Instant::now();
    let mut motion = |eng: &mut Engine, t: &mut Instant, every_ms: u64, for_ms: u64| {
        for _ in 0..for_ms / every_ms {
            *t += Duration::from_millis(every_ms);
            capture(eng, W, H, Some(Band { y0: 0, y1: H }), *t);
            acked(&c, &mut rx);
        }
    };
    let last = |rates: &Arc<StdMutex<Vec<u32>>>| *rates.lock().unwrap().last().unwrap();
    motion(&mut eng, &mut t, 100, 3000);
    assert_eq!(last(&rates), 10);
    t += Duration::from_secs(2);
    motion(&mut eng, &mut t, 33, 4000);
    assert_eq!(last(&rates), 30, "{:?}", rates.lock().unwrap());
    motion(&mut eng, &mut t, 400, 6000);
    assert_eq!(last(&rates), FPS_FLOOR);
    assert!(rates.lock().unwrap().iter().all(|&f| f >= FPS_FLOOR));
}

/// A key typed within REFINE_IDLE keeps frames at the full rate's budget, so it never waits
/// behind a frame sized for a slower one; wheel and pointer input keep the rate frames are taken at.
#[test]
fn typing_keeps_the_full_rate_budget_and_the_wheel_does_not() {
    let rates = Arc::new(StdMutex::new(Vec::new()));
    let hub = Hub::new();
    let opts = Opts {
        h264_rates: Some(rates.clone()),
        ..Default::default()
    };
    let mut eng = engine(&hub, &[H264], opts);
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    push(&mut eng);
    acked(&c, &mut rx);
    let mut t = Instant::now();
    let mut motion = |eng: &mut Engine, t: &mut Instant, frames: usize| {
        for _ in 0..frames {
            *t += Duration::from_millis(100);
            capture(eng, W, H, Some(Band { y0: 0, y1: H }), *t);
            acked(&c, &mut rx);
        }
    };
    let last = |rates: &Arc<StdMutex<Vec<u32>>>| *rates.lock().unwrap().last().unwrap();
    motion(&mut eng, &mut t, 30);
    assert_eq!(last(&rates), 10);
    hub.note_input_at(
        &InputEvent::Key {
            keysym: 0x61,
            down: true,
        },
        t,
    );
    motion(&mut eng, &mut t, 1);
    assert_eq!(last(&rates), 30, "a key: the full rate's budget");
    motion(&mut eng, &mut t, 30);
    for ev in [
        InputEvent::Scroll { dx: 0, dy: 1 },
        InputEvent::ScrollPx { dx: 0.0, dy: 12.0 },
        InputEvent::Move { x: 1, y: 2 },
        InputEvent::Button {
            button: 1,
            down: true,
        },
    ] {
        hub.note_input_at(&ev, t);
    }
    motion(&mut eng, &mut t, 3);
    assert_eq!(last(&rates), 10, "the wheel: the rate frames are taken at");
}

/// A slow link is known by late pictures, and a still page gets passes back to back.
#[test]
fn every_pass_is_known_as_one() {
    for cand in [H264, H264_HW] {
        let hub = Hub::new();
        let opts = Opts {
            h264_refinable: (cand == H264).then(|| Arc::new(AtomicUsize::new(100))),
            ..Default::default()
        };
        let mut eng = engine(&hub, &[cand], opts);
        let (c, mut rx) = client(&hub);
        join_legacy(&hub, &c);
        push(&mut eng);
        let last = || c.inflight.lock().back().map(|f| f.sharpens);
        assert_eq!(last(), Some(false), "a picture");
        acked(&c, &mut rx);
        let later = Instant::now() + Duration::from_secs(1);
        capture(&mut eng, W, H, None, later);
        assert_eq!(last(), Some(true), "a pass");
    }
}

#[test]
fn a_pass_stays_a_rate_change_for_other_encoders() {
    let seen = refines_through(H264_HW);
    let (refine, kbps) = seen.last().copied().unwrap();
    assert_eq!(refine, None);
    assert_eq!(kbps, stripe_share(START_KBPS as u32, 1, false) * 2);
}

/// A cohort whose encoder holds its cap runs it at the cohort's share, not twice it.
#[test]
fn a_cohort_that_holds_its_cap_gets_no_headroom() {
    let start = START_KBPS as u32;
    let held = refines_through_holding(H264_HW, true);
    let free = refines_through_holding(H264_HW, false);
    let (_, held) = held.last().copied().unwrap();
    let (_, free) = free.last().copied().unwrap();
    assert_eq!(held, start, "a paint-over at the exact share");
    assert_eq!(free, start * 4, "a paint-over's double of twice the share");
}

#[test]
fn a_paint_over_doubles_the_cap_only_where_it_is_a_ceiling() {
    let job = |paintover: bool| StripeJob {
        buf: Arc::new(I420::new(W as usize, H as usize)),
        ts: 0,
        force_idr: false,
        boost: false,
        crf: 24.0,
        target: 8000,
        stripes: 2,
        roomy: false,
        low: false,
        late: false,
        paintover,
        refine: None,
        readable: REFINE_READABLE,
        answer: false,
        fps: 30,
        max_fps: 30,
        mb_dirty: None,
        mb_cols: W.div_ceil(16) as usize,
    };
    assert_eq!(job(false).cap(true), 4000);
    assert_eq!(job(true).cap(true), 4000, "holds its cap: the area share");
    assert_eq!(job(false).cap(false), 8000);
    assert_eq!(job(true).cap(false), 16000, "a ceiling: twice its share");
    for target in [1, 1500, 2000] {
        for paintover in [false, true] {
            let one = StripeJob {
                target,
                stripes: 1,
                ..job(paintover)
            };
            let caps = [one.cap(true), one.cap(false).min(target)];
            assert_eq!(caps, [target; 2], "one stripe: the whole target");
        }
    }
}

#[test]
fn a_keyframe_shows_each_stripe_the_whole_target_and_picture_beside_the_raised_rate() {
    for stripes in [1, 2] {
        let seen = KeyTargets::default();
        let hub = Hub::new();
        let o = Opts {
            key_targets: Some(seen.clone()),
            ..Default::default()
        };
        let cfg = VideoConfig {
            stripes,
            ..config()
        };
        let mut eng = Engine::new(cfg, hub.clone(), W, H, &[H264], fakes(o)).unwrap();
        seen.lock().unwrap().clear();
        let (c, mut rx) = client(&hub);
        join_legacy(&hub, &c);
        push(&mut eng);
        acked(&c, &mut rx);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), stripes as usize);
        for &(target, pixels, rate) in seen.iter() {
            assert_eq!((target, pixels), (START_KBPS as u32, (W * H) as u64));
            assert!(rate > target, "{rate}");
        }
    }
}

/// Motion, a paint-over and motion again on an encoder that does or doesn't hold its cap:
/// the distinct rates its non-keyframe pictures ran at.
fn rates_through_a_paint_over(holds: bool) -> Vec<u32> {
    let encodes = Encodes::default();
    let hub = Hub::new();
    let o = Opts {
        h264_hw_holds: holds,
        h264_hw_encodes: Some(encodes.clone()),
        ..Default::default()
    };
    let mut eng = Engine::new(config(), hub.clone(), W, H, &[H264_HW], fakes(o)).unwrap();
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    let mut t = Instant::now();
    fn moving(eng: &mut Engine, t: &mut Instant, c: &Client, rx: &mut UnboundedReceiver<Out>) {
        for _ in 0..4 {
            capture(eng, W, H, Some(Band { y0: 0, y1: H }), *t);
            acked(c, rx);
            *t += Duration::from_millis(33);
        }
    }
    moving(&mut eng, &mut t, &c, &mut rx);
    for _ in 0..2 {
        still(&mut eng, &mut t);
        acked(&c, &mut rx);
    }
    moving(&mut eng, &mut t, &c, &mut rx);
    let mut rates: Vec<u32> = encodes
        .lock()
        .unwrap()
        .iter()
        .filter(|e| !e.2)
        .map(|e| e.1)
        .collect();
    rates.dedup();
    rates
}

#[test]
fn a_holding_encoder_keeps_one_rate_through_a_paint_over() {
    let held = rates_through_a_paint_over(true);
    assert_eq!(held, vec![START_KBPS as u32], "{held:?}");
    let free = rates_through_a_paint_over(false);
    assert!(
        free.contains(&(START_KBPS as u32 * 4)),
        "the control: a paint-over happened, at twice the share: {free:?}"
    );
}

/// A hardware H.264 cohort on `cfg` whose opens hold their cap as `holding` says, after
/// a viewer and some moving frames: each open's last (non-keyframe) rate, and the target.
fn shares_by_open(
    cfg: VideoConfig,
    holding: fn(usize) -> bool,
    fail_once: Option<(usize, usize)>,
) -> (HashMap<usize, u32>, u32) {
    let encodes = Encodes::default();
    let hub = Hub::new();
    let o = Opts {
        h264_hw_holding: Some(holding),
        h264_hw_fail_once: fail_once,
        h264_hw_encodes: Some(encodes.clone()),
        ..Default::default()
    };
    let mut eng = Engine::new(cfg, hub.clone(), W, H, &[H264_HW], fakes(o)).unwrap();
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    for _ in 0..12 {
        push(&mut eng);
        settle(&eng);
        acked(&c, &mut rx);
    }
    let target = eng.cohorts[0].shared.target.load(Ordering::Relaxed);
    let mut last = HashMap::new();
    for &(open, kbps, key) in encodes.lock().unwrap().iter() {
        if !key {
            last.insert(open, kbps);
        }
    }
    (last, target)
}

/// Within the 4% a stripe lets its rate drift before it sets it again.
fn near(got: u32, want: u32) -> bool {
    (got as f64 - want as f64).abs() <= want as f64 * 0.04
}

/// Two stripes, one on an encoder that holds its cap and one on one that doesn't: each
/// gets its own share.
#[test]
fn each_stripe_gets_the_share_of_its_own_encoder() {
    let (last, target) = shares_by_open(two_stripes(), |open| open == 1, None);
    let (held, free) = (last[&1], last[&2]);
    assert!(
        near(held, stripe_share(target, 2, true)),
        "{held} at {target}"
    );
    assert!(
        near(free, stripe_share(target, 2, false)),
        "{free} at {target}"
    );
}

/// A stripe whose encoder holds its cap, replaced after a failure by one that doesn't, gets
/// twice its share from then on.
#[test]
fn a_replaced_encoder_gets_the_share_of_the_new_one() {
    let (last, target) = shares_by_open(config(), |open| open <= 1, Some((1, 3)));
    assert!(
        near(last[&1], stripe_share(target, 1, true)),
        "{last:?} at {target}"
    );
    let after = last
        .iter()
        .filter(|(&o, _)| o > 1)
        .map(|(_, &k)| k)
        .collect::<Vec<_>>();
    assert!(
        !after.is_empty(),
        "no encode after the replacement: {last:?}"
    );
    for k in after {
        assert!(near(k, stripe_share(target, 1, false)), "{k} at {target}");
    }
}

/// The rates a stream gives an encoder that does or doesn't spend its cap, with pictures that come
/// every `gap`: each stripe's last in kbit/s, for keyframes and for motion, and the pictures a
/// second last budgeted for.
fn rates_of_motion(
    cfg: VideoConfig,
    (spends, target, late): (bool, f64, bool),
    gap: u64,
) -> ([Vec<Option<u32>>; 2], u32) {
    let encodes = Encodes::default();
    let rates = Arc::new(StdMutex::new(Vec::new()));
    let hub = Hub::new();
    let o = Opts {
        h264_hw_spends: spends,
        h264_hw_encodes: Some(encodes.clone()),
        h264_hw_rates: Some(rates.clone()),
        ..Default::default()
    };
    let stripes = cfg.stripes as usize;
    let mut eng = Engine::new(cfg, hub.clone(), W, H, &[H264_HW], fakes(o)).unwrap();
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    push(&mut eng);
    acked(&c, &mut rx);
    let mut t = Instant::now();
    let rc = &mut eng.cohorts[0].rc;
    rc.last_eval = t + Duration::from_secs(3600);
    rc.target = target;
    rc.late = late;
    encodes.lock().unwrap().clear();
    c.needs_keyframe.store(true, Ordering::Relaxed);
    for _ in 0..40 {
        t += Duration::from_millis(gap);
        capture(&mut eng, W, H, Some(Band { y0: 0, y1: H }), t);
        acked(&c, &mut rx);
    }
    let all = encodes.lock().unwrap();
    let last = |id, key| all.iter().rfind(|e| e.0 == id && e.2 == key).map(|e| e.1);
    let kbps = [true, false].map(|key| (1..=stripes).map(|id| last(id, key)).collect());
    let fps = *rates.lock().unwrap().last().unwrap();
    (kbps, fps)
}

/// With the target down to 2000, encoders that spend their cap get that between them for a picture
/// that moves and not twice it, however many stripes there are. The keyframes a viewer asks for
/// keep their budget, and so does everything while the target is higher.
#[test]
fn an_encoder_that_spends_its_cap_gets_no_more_than_a_low_target() {
    for stripes in [1, 2, 3] {
        for (kbps, limit) in [(2000, true), (2200, false)] {
            let [(ours, _), (usual, _)] = [true, false].map(|spends| {
                let cfg = VideoConfig {
                    stripes,
                    ..config()
                };
                rates_of_motion(cfg, (spends, kbps as f64, false), 33)
            });
            let share = kbps * 2 / stripes;
            assert_eq!(usual[1].len(), stripes as usize);
            assert!(
                usual[1].iter().all(|k| near(k.unwrap(), share)),
                "{usual:?}"
            );
            let want = if limit { kbps / stripes } else { share };
            assert!(
                ours[1].iter().all(|k| near(k.unwrap(), want)),
                "{ours:?} {want}"
            );
            assert_eq!(ours[0], usual[0]);
            assert!(ours[0].iter().all(|k| k.unwrap() > want), "{ours:?}");
        }
    }
}

/// While pictures are late each gets what it would at 30 a second, however few come, unless the
/// stream is capped below that. Otherwise it is budgeted for the rate they come at.
#[test]
fn only_while_late_an_encoder_that_spends_its_cap_budgets_for_30_pictures_a_second() {
    for (fps, spends, late, budgeted) in [
        (60, true, true, 30),
        (60, true, false, 10),
        (60, false, true, 10),
        (15, true, true, 15),
    ] {
        let cfg = VideoConfig { fps, ..config() };
        let got = rates_of_motion(cfg, (spends, 2000.0, late), 100).1;
        assert_eq!(got, budgeted, "{fps} {spends} {late}");
    }
}

fn high_fps() -> VideoConfig {
    VideoConfig {
        fps: 60,
        high_fps: true,
        ..config()
    }
}

#[test]
fn high_fps_caps_hardware_videotoolbox_only() {
    let on = high_fps();
    assert_eq!(fps_cap(&on, H264_HW), 120);
    assert_eq!(fps_cap(&on, HEVC), 120);
    assert_eq!(fps_cap(&on, H264), 60);
    assert_eq!(fps_cap(&on, HEVC_SW), 60, "VideoToolbox in software");
    assert_eq!(fps_cap(&on, AV1), 60, "NVENC isn't measured at 120");
    let off = VideoConfig {
        high_fps: false,
        ..high_fps()
    };
    for c in [H264_HW, HEVC, H264, AV1] {
        assert_eq!(fps_cap(&off, c), 60);
    }
    let fast = VideoConfig {
        fps: 144,
        ..high_fps()
    };
    assert_eq!((fps_cap(&fast, HEVC), fps_cap(&fast, H264)), (144, 60));
    assert_eq!(base_fps(&fast), 60);
    let slow = VideoConfig {
        fps: 30,
        ..high_fps()
    };
    assert_eq!((fps_cap(&slow, HEVC), fps_cap(&slow, H264)), (120, 30));
    let forced = VideoConfig {
        fps: 120,
        high_fps: false,
        ..high_fps()
    };
    assert_eq!((fps_cap(&forced, H264), base_fps(&forced)), (120, 120));
    assert_eq!(encoder_config(&on, HEVC, W, H, H, 1).fps, 120);
    assert_eq!(encoder_config(&on, HEVC, W, H, H, 1).rate.fps, 120);
    assert_eq!(encoder_config(&on, H264, W, H, H, 1).fps, 60);
}

const SOFTWARE: Candidate = Candidate {
    codec: encoder::SOFTWARE_CODEC,
    backend: encoder::SOFTWARE,
    hardware: false,
};

#[test]
fn preset_goes_only_to_the_encoder_it_was_given_for() {
    let pinned = VideoConfig {
        selection: encoder::Selection::Pinned(Backend::VideoToolbox),
        preset: "12".into(),
        ..config()
    };
    assert_eq!(encoder_config(&pinned, H264_HW, W, H, H, 1).preset, "12");
    assert_eq!(
        encoder_config(&pinned, SOFTWARE, W, H, H, 1).preset,
        encoder::DEFAULT_PRESET
    );
    let auto = VideoConfig {
        preset: "veryfast".into(),
        ..config()
    };
    assert_eq!(
        encoder_config(&auto, SOFTWARE, W, H, H, 1).preset,
        "veryfast"
    );
    assert_eq!(
        encoder_config(&auto, H264_HW, W, H, H, 1).preset,
        encoder::DEFAULT_PRESET
    );
}

#[cfg(feature = "libaom")]
#[test]
fn libaom_threads_follow_the_picture_size_the_cpus_and_the_encoders_sharing_them() {
    const P1080: u64 = 1920 * 1080;
    const P1440: u64 = 2560 * 1440;
    const P4K: u64 = 3840 * 2160;
    for (pixels, cpus, live, want) in [
        (P1080, 8, 1, 4),
        (P4K, 8, 1, 8),
        (P4K, 6, 1, 6),
        (P4K, 4, 1, 4),
        (P1080, 2, 1, 2),
        (P1080, 1, 1, 2),
        (P1440, 8, 1, 8),
        (P4K, 8, 2, 4),
        (P1080, 2, 2, 2),
    ] {
        assert_eq!(
            encoder::aom_threads(pixels, cpus, live),
            want,
            "{pixels} px, {cpus} CPUs, {live} encoders"
        );
    }
}

#[cfg(feature = "libaom")]
#[test]
fn libaom_picks_its_own_threads_unless_they_were_given() {
    let aom = Candidate {
        codec: Codec::Av1,
        backend: Backend::Libaom,
        hardware: false,
    };
    let auto = VideoConfig {
        threads: 2,
        cpus: Some(8),
        ..config()
    };
    assert_eq!(encoder_config(&auto, aom, 1920, 1080, 1080, 1).threads, 4);
    assert_eq!(encoder_config(&auto, aom, 3840, 2160, 2160, 1).threads, 8);
    assert_eq!(
        encoder_config(&auto, aom, 3840, 1080, 2160, 2).threads,
        4,
        "two stripes share the budget"
    );
    assert_eq!(
        encoder_config(&auto, aom, 2560, 720, 1440, 2).threads,
        4,
        "the budget is the whole picture's"
    );
    assert_eq!(encoder_config(&auto, H264, 3840, 2160, 2160, 1).threads, 2);
    let given = VideoConfig {
        threads: 3,
        ..config()
    };
    assert_eq!(encoder_config(&given, aom, 3840, 2160, 2160, 1).threads, 3);
    let adaptive = VideoConfig {
        threads: 1,
        cpus: Some(4),
        adaptive_threads: true,
        ..config()
    };
    assert_eq!(
        encoder_config(&adaptive, aom, 1920, 1080, 1080, 1).threads,
        1
    );
    assert_eq!(
        adaptive_max_threads(&adaptive, aom, 1920, 1080, 1),
        4,
        "--adaptive-threads grows libaom up to its own budget"
    );
    assert_eq!(adaptive_max_threads(&adaptive, H264, 1920, 1080, 1), 1);
}

#[test]
fn every_encoders_default_thread_count_at_2_4_8_and_16_cpus() {
    let table: &[(Backend, Codec, [u32; 4])] = &[
        (Backend::FakeH264, Codec::H264, [1, 1, 2, 4]),
        #[cfg(feature = "x264")]
        (Backend::X264, Codec::H264, [1, 2, 2, 4]),
        #[cfg(feature = "libvpx")]
        (Backend::Libvpx, Codec::Vp9, [1, 1, 2, 4]),
        #[cfg(feature = "libaom")]
        (Backend::Libaom, Codec::Av1, [2, 4, 4, 4]),
        #[cfg(feature = "svt-av1")]
        (Backend::SvtAv1, Codec::Av1, [1, 1, 2, 4]),
        #[cfg(feature = "kvazaar")]
        (Backend::Kvazaar, Codec::Hevc, [1, 1, 2, 4]),
        #[cfg(feature = "x265")]
        (Backend::X265, Codec::Hevc, [1, 1, 2, 4]),
    ];
    for &(backend, codec, want) in table {
        let cand = Candidate {
            codec,
            backend,
            hardware: false,
        };
        let got = [2, 4, 8, 16].map(|cpus| {
            let cfg = VideoConfig {
                threads: default_threads(cpus),
                cpus: Some(cpus),
                ..config()
            };
            encoder_config(&cfg, cand, 1920, 1080, 1080, 1).threads
        });
        assert_eq!(got, want, "{backend:?} at 1080p");
    }
}

#[cfg(feature = "x264")]
#[test]
fn x264s_two_threads_start_at_four_cpus_are_shared_and_yield_to_the_flag() {
    let x264 = Candidate {
        backend: Backend::X264,
        ..H264
    };
    let threads = |threads, cpus, stripes| {
        let cfg = VideoConfig {
            threads,
            cpus,
            ..config()
        };
        encoder_config(&cfg, x264, 1920, 1080, 1080, stripes).threads
    };
    assert_eq!(threads(1, Some(3), 1), 1);
    assert_eq!(threads(1, Some(4), 1), 2);
    assert_eq!(threads(1, Some(7), 1), 2);
    assert_eq!(threads(1, Some(4), 2), 1, "two stripes share them");
    assert_eq!(threads(1, None, 1), 1, "--encoder-threads 1");
}

#[test]
fn an_encoder_slower_than_the_capture_drops_captures_instead_of_queueing_them() {
    let encodes = Encodes::default();
    let hub = Hub::new();
    let o = Opts {
        h264_hw_delay: Some(Duration::from_millis(100)),
        h264_hw_encodes: Some(encodes.clone()),
        ..Default::default()
    };
    let mut eng = Engine::new(config(), hub.clone(), W, H, &[H264_HW], fakes(o)).unwrap();
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    settle(&eng);
    let before = encodes.lock().unwrap().len();
    let captures = 30;
    let mut most = 0;
    for _ in 0..captures {
        acked(&c, &mut rx);
        let now = Instant::now();
        eng.replan();
        let views = eng.views();
        eng.update_rates(&views);
        let turn = eng.turn(&views, 33.0, now);
        let mut f = whole(W, H);
        f.band = Some(Band { y0: 0, y1: H });
        eng.mark(&views, None);
        eng.dispatch(&f, &views, &turn, now);
        most = most.max(eng.cohorts[0].shared.busy.load(Ordering::Acquire));
        std::thread::sleep(Duration::from_millis(33));
    }
    let t = Instant::now();
    settle(&eng);
    let drained = t.elapsed();
    let encoded = encodes.lock().unwrap().len() - before;
    assert!(most <= 2, "one encoding and one waiting at most: {most}");
    assert!(
        drained < Duration::from_millis(400),
        "a backlog after the last capture: {drained:?}"
    );
    assert!(
        (5..=captures / 2).contains(&encoded),
        "{encoded} of {captures} captures encoded"
    );
}

#[cfg(feature = "sw-arm")]
#[test]
fn a_bench_arms_preset_stays_off_its_h264_cohort() {
    for &(name, backend, codec) in encoder::ARMS {
        let cfg = VideoConfig {
            selection: encoder::Selection::Arm(name, backend, codec),
            preset: "12".into(),
            ..config()
        };
        let arm = Candidate {
            codec,
            backend,
            hardware: false,
        };
        assert_eq!(encoder_config(&cfg, arm, W, H, H, 1).preset, "12", "{name}");
        assert_eq!(
            encoder_config(&cfg, SOFTWARE, W, H, H, 1).preset,
            encoder::DEFAULT_PRESET,
            "{name}"
        );
    }
}

#[test]
fn framerate_above_60_without_high_fps_warns() {
    assert_eq!(
        fps_warning(120, false, "libaom").as_deref(),
        Some("unmeasured above 60 fps on libaom; use --high-fps on VideoToolbox")
    );
    assert_eq!(fps_warning(60, false, "libaom"), None);
    assert_eq!(fps_warning(120, true, "videotoolbox"), None);
}

#[test]
fn high_fps_leaves_a_software_h264_server_as_it_was() {
    for on in [false, true] {
        let hub = Hub::new();
        let cfg = VideoConfig {
            high_fps: on,
            ..high_fps()
        };
        let mut eng = Engine::new(cfg, hub.clone(), W, H, &[H264], fakes(Opts::default())).unwrap();
        let (c, _rx) = client(&hub);
        join_legacy(&hub, &c);
        push(&mut eng);
        let views = eng.views();
        assert_eq!(eng.capture_fps(&views), 60);
        assert_eq!((eng.cohorts[0].fps(), eng.cohorts[0].pace.fps), (60, 60));
        assert_eq!(eng.early(&views, Instant::now()), vec![false]);
    }
}

/// Captures at the rate the cohorts ask for, from `t` for `n` turns, each viewer acking what
/// it got when `acks` says so. Returns the frames each viewer got and the turns at which a
/// cohort was held back by its cap alone.
fn run_captures(
    eng: &mut Engine,
    t: &mut Instant,
    n: usize,
    viewers: &mut [(&Client, &mut UnboundedReceiver<Out>, bool)],
) -> (Vec<usize>, usize) {
    let mut got = vec![0; viewers.len()];
    let mut paced = 0;
    for _ in 0..n {
        eng.replan();
        let views = eng.views();
        eng.update_rates(&views);
        let fps = eng.arrival_fps(&views);
        let turn = eng.turn(&views, 1000.0 / eng.capture_fps(&views) as f64, *t);
        paced += turn.paced as usize;
        eng.mark(&views, None);
        eng.dispatch(&whole(W, H), &views, &turn, *t);
        settle(eng);
        for (i, (c, rx, ack)) in viewers.iter_mut().enumerate() {
            let epoch = c.route.lock().epoch;
            let legacy = c.route.lock().proto == Proto::Legacy;
            for v in videos(&drain(rx)) {
                got[i] += 1;
                if *ack {
                    assert!(c.ack((!legacy).then_some(epoch), v.2));
                }
            }
        }
        *t += Duration::from_micros(1_000_000 / fps as u64);
    }
    (got, paced)
}

type Viewer = (Arc<Client>, UnboundedReceiver<Out>);

/// A HEVC viewer on hardware VideoToolbox and a legacy one on software H.264, both started.
fn mixed(hub: &Arc<Hub>, o: Opts) -> (Engine, Viewer, Viewer) {
    let mut eng = Engine::new(high_fps(), hub.clone(), W, H, &[HEVC, H264], fakes(o)).unwrap();
    let (a, mut ra) = client(hub);
    let (b, mut rb) = client(hub);
    a.hz.store(120, Ordering::Relaxed);
    join_v2(hub, &a, &[Codec::Hevc]);
    join_legacy(hub, &b);
    push(&mut eng);
    ready(&a, &drain(&mut ra));
    for v in videos(&drain(&mut rb)) {
        assert!(b.ack(None, v.2));
    }
    (eng, (a, ra), (b, rb))
}

#[test]
fn a_software_cohort_keeps_60_while_the_capture_runs_at_120() {
    let rates = Arc::new(StdMutex::new(Vec::new()));
    let hub = Hub::new();
    let (mut eng, (a, mut ra), (b, mut rb)) = mixed(
        &hub,
        Opts {
            h264_rates: Some(rates.clone()),
            ..Default::default()
        },
    );
    let views = eng.views();
    assert_eq!(eng.capture_fps(&views), 120);
    let fps: Vec<(Candidate, u32, u32)> = eng
        .cohorts
        .iter()
        .map(|c| (c.shared.cand, c.fps(), c.pace.fps))
        .collect();
    assert!(fps.contains(&(HEVC, 120, 120)), "{fps:?}");
    assert!(fps.contains(&(H264, 60, 60)), "{fps:?}");
    let mut t = Instant::now() + Duration::from_secs(1);
    let (got, paced) = run_captures(
        &mut eng,
        &mut t,
        120,
        &mut [(&*a, &mut ra, true), (&*b, &mut rb, true)],
    );
    assert!(got[0] >= 118, "the HEVC viewer at 120: {got:?}");
    assert!(
        (59..=61).contains(&got[1]),
        "the software H.264 viewer at 60: {got:?}"
    );
    assert!(paced >= 59, "{paced}");
    assert!(rates.lock().unwrap().iter().all(|&f| f <= 60), "{rates:?}");
}

#[test]
fn a_60_cohort_behind_the_capture_keeps_up_at_its_own_interval() {
    let hub = Hub::new();
    let (mut eng, (a, mut ra), (b, mut rb)) = mixed(&hub, Opts::default());
    let mut t = Instant::now() + Duration::from_secs(1);
    let (got, _) = run_captures(
        &mut eng,
        &mut t,
        60,
        &mut [(&*a, &mut ra, true), (&*b, &mut rb, false)],
    );
    // 40 ms RTT + 40 ms over 60 fps frames, plus 2 (12 at 120 fps).
    assert_eq!(got[1], 7, "{got:?}");
}

#[test]
fn skipped_damage_is_caught_up_once_the_cap_allows() {
    let hub = Hub::new();
    let (mut eng, (a, mut ra), (b, mut rb)) = mixed(&hub, Opts::default());
    let mut t = Instant::now() + Duration::from_secs(1);
    let viewers = &mut [(&*a, &mut ra, true), (&*b, &mut rb, true)];
    run_captures(&mut eng, &mut t, 1, viewers);
    let (got, _) = run_captures(&mut eng, &mut t, 1, viewers);
    assert_eq!(got, vec![1, 0], "software H.264 skips the second capture");
    let views = eng.views();
    let turn = eng.turn(&views, 1000.0 / 120.0, t - Duration::from_millis(5));
    assert!(turn.catch_up, "a capture is due for the skipped damage");
    assert!(
        !turn.takes[eng
            .cohorts
            .iter()
            .position(|c| c.shared.cand == H264)
            .unwrap()]
    );
}

#[test]
fn the_capture_follows_the_fastest_watched_cohort() {
    let hub = Hub::new();
    let o = Opts::default();
    let mut eng =
        Engine::new(high_fps(), hub.clone(), W, H, &[HEVC_SW, H264_HW], fakes(o)).unwrap();
    let (a, _ra) = client(&hub);
    let (b, mut rb) = client(&hub);
    a.hz.store(120, Ordering::Relaxed);
    join_legacy(&hub, &a);
    join_v2(&hub, &b, &[Codec::Hevc]);
    push(&mut eng);
    ready(&b, &drain(&mut rb));
    push(&mut eng);
    let fps = |eng: &Engine| eng.capture_fps(&eng.views());
    assert_eq!(fps(&eng), 120);
    hub.remove_client(a.id);
    push(&mut eng);
    assert_eq!(
        eng.cohorts.len(),
        2,
        "the hardware H.264 cohort stays, unwatched"
    );
    assert_eq!(fps(&eng), 60);
    assert!(eng.early(&eng.views(), Instant::now()).iter().all(|e| !e));
}

#[test]
fn slow_encodes_count_for_two_seconds_without_a_pause() {
    let t = Instant::now();
    let at = |ms: u64| t + Duration::from_millis(ms);
    let mut w = SlowWatch::default();
    // At 120 fps the interval is 8.3 ms: 6.7 ms is SLOW_SHARE of it.
    for i in 0..500 {
        assert!(!w.note(6.0, 120, at(i * 8)));
    }
    let mut w = SlowWatch::default();
    for i in 0..=248 {
        assert!(!w.note(7.5, 120, at(i * 8)), "{i}");
    }
    assert!(w.note(7.5, 120, at(2000)));
    let mut w = SlowWatch::default();
    for i in 0..200 {
        w.note(7.5, 120, at(i * 8));
    }
    for i in 200..210 {
        w.note(1.0, 120, at(i * 8));
    }
    for i in 210..458 {
        assert!(
            !w.note(7.5, 120, at(i * 8)),
            "a fast spell starts over: {i}"
        );
    }
    let mut w = SlowWatch::default();
    w.note(7.5, 120, at(0));
    assert!(!w.note(7.5, 120, at(2500)), "a pause starts over");
    assert!(!w.note(7.5, 60, at(5000)), "7.5 ms keeps up with 60");
}

#[test]
fn a_cohort_too_slow_for_120_drops_to_60_until_it_reopens() {
    let hub = Hub::new();
    let eng = Engine::new(
        high_fps(),
        hub.clone(),
        W,
        H,
        &[H264_HW, H264],
        fakes(Opts::default()),
    )
    .unwrap();
    let sh = eng.cohorts[0].shared.clone();
    assert_eq!(sh.cand, H264_HW);
    assert_eq!(sh.fps.load(Ordering::Acquire), 120);
    let mut w = SlowWatch::default();
    let t = Instant::now();
    for i in 0..300 {
        sh.encoded(&mut w, 9.0, t + Duration::from_millis(i * 8));
    }
    assert_eq!(sh.fps.load(Ordering::Acquire), 60);
    for i in 300..1000 {
        sh.encoded(&mut w, 0.5, t + Duration::from_millis(i * 8));
    }
    assert_eq!(
        sh.fps.load(Ordering::Acquire),
        60,
        "no way back mid-session"
    );
    assert_eq!(eng.open_cohort(H264_HW).unwrap().fps(), 120);
}

#[test]
fn the_encode_loop_watches_motion_encode_times() {
    let hub = Hub::new();
    let o = Opts {
        h264_hw_delay: Some(Duration::from_millis(8)),
        ..Default::default()
    };
    let mut eng = Engine::new(high_fps(), hub.clone(), W, H, &[H264_HW, H264], fakes(o)).unwrap();
    let (c, mut rx) = client(&hub);
    c.hz.store(120, Ordering::Relaxed);
    join_legacy(&hub, &c);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(20) && eng.cohorts[0].fps() == 120 {
        push(&mut eng);
        for v in videos(&drain(&mut rx)) {
            assert!(c.ack(None, v.2));
        }
    }
    assert_eq!(eng.cohorts[0].fps(), 60);
    assert!(start.elapsed() >= SLOW_FOR);
}

#[test]
fn a_paced_source_runs_at_the_most_any_cohort_takes() {
    let on = high_fps();
    assert_eq!(source_fps(&on, &[H264]), 60);
    assert_eq!(source_fps(&on, &[HEVC_SW, H264]), 60);
    assert_eq!(source_fps(&on, &[H264_HW, H264]), 120);
    let off = VideoConfig {
        high_fps: false,
        ..high_fps()
    };
    assert_eq!(source_fps(&off, &[H264_HW, H264]), 60);
}

#[test]
fn a_cohort_keeps_its_cap_under_a_faster_source() {
    let hub = Hub::new();
    let cfg = VideoConfig {
        source_fps: 120,
        ..high_fps()
    };
    let mut eng = Engine::new(cfg, hub.clone(), W, H, &[H264], fakes(Opts::default())).unwrap();
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    push(&mut eng);
    for v in videos(&drain(&mut rx)) {
        assert!(c.ack(None, v.2));
    }
    let mut t = Instant::now() + Duration::from_secs(1);
    let (got, _) = run_captures(&mut eng, &mut t, 120, &mut [(&*c, &mut rx, true)]);
    assert!((59..=61).contains(&got[0]), "{got:?}");
}

#[test]
fn keyframes_an_encoder_makes_by_itself_are_not_timed() {
    let hub = Hub::new();
    let o = Opts {
        h264_hw_slow_keys: Some((3, Duration::from_millis(30))),
        ..Default::default()
    };
    let mut eng = Engine::new(high_fps(), hub.clone(), W, H, &[H264_HW, H264], fakes(o)).unwrap();
    let (c, mut rx) = client(&hub);
    c.hz.store(120, Ordering::Relaxed);
    join_legacy(&hub, &c);
    let start = Instant::now();
    while start.elapsed() < SLOW_FOR + Duration::from_millis(500) {
        push(&mut eng);
        for v in videos(&drain(&mut rx)) {
            assert!(c.ack(None, v.2));
        }
    }
    assert_eq!(eng.cohorts[0].fps(), 120);
}

#[test]
fn a_pass_held_back_by_the_cap_is_still_work() {
    let mut p = pair();
    p.still();
    p.ack_hevc();
    p.ack_h264();
    let later = p.t + Duration::from_secs(60);
    let views = p.eng.views();
    assert!(p
        .eng
        .passes(&views, &p.eng.takes(&views, 33.0), later)
        .contains(&true));
    p.eng.cfg.source_fps = 120;
    for c in &mut p.eng.cohorts {
        c.last_take = Some(later - Duration::from_millis(5));
    }
    let turn = p.eng.turn(&views, 33.0, later);
    assert!(!turn.passes.contains(&true), "too soon for a 30 fps cap");
    assert!(
        turn.work(),
        "the loop waits for the cap, not the idle timeout"
    );
}

#[test]
fn the_slowest_viewer_holds_a_120_cohort_down_to_60_not_below() {
    let hub = Hub::new();
    let (mut eng, (a, _ra), _b) = mixed(&hub, Opts::default());
    let hevc = |eng: &Engine| {
        let c = eng.cohorts.iter().find(|c| c.shared.cand == HEVC).unwrap();
        (c.fps(), c.shared.fps.load(Ordering::Acquire))
    };
    let at = |eng: &mut Engine, hz: u32| {
        a.hz.store(hz, Ordering::Relaxed);
        push(eng);
        hevc(eng).0
    };
    assert_eq!(at(&mut eng, 120), 120);
    assert_eq!(at(&mut eng, 90), 90);
    assert_eq!(at(&mut eng, 30), 60, "not below the base rate");
    assert_eq!(at(&mut eng, 0), 60, "a viewer that didn't say");
    assert_eq!(at(&mut eng, 144), 120, "not above the cap");
    let (c, mut rc) = client(&hub);
    join_v2(&hub, &c, &[Codec::Hevc]);
    push(&mut eng);
    ready(&c, &drain(&mut rc));
    push(&mut eng);
    assert_eq!(hevc(&eng).0, 60, "a second viewer that didn't say");
    assert_eq!(eng.capture_fps(&eng.views()), 60);
    hub.remove_client(c.id);
    push(&mut eng);
    assert_eq!(hevc(&eng).0, 120);
    a.slow.store(true, Ordering::Relaxed);
    push(&mut eng);
    assert_eq!(hevc(&eng), (60, 120), "slow holds it down; the cap stays");
}

#[test]
fn viewers_change_nothing_without_high_fps() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[HEVC, H264], Opts::default());
    let (a, mut ra) = client(&hub);
    join_v2(&hub, &a, &[Codec::Hevc]);
    push(&mut eng);
    ready(&a, &drain(&mut ra));
    for hz in [0, 20, 144] {
        a.hz.store(hz, Ordering::Relaxed);
        push(&mut eng);
        assert!(eng.cohorts.iter().all(|c| c.fps() == 30), "{hz}");
    }
}

/// The share every stripe got before encoders said whether they hold their cap.
fn twice_the_area_share(target: u32, n: usize) -> u32 {
    if target == 0 {
        return 0;
    }
    ((target as u64 * 2) / n as u64).max(target as u64 / n as u64 + 1) as u32
}

const TARGETS: [u32; 5] = [0, 1, 4_000, 30_000, 120_001];

#[test]
fn an_encoder_that_holds_its_cap_gets_exactly_its_area_share() {
    for n in [1, 2, 4] {
        assert_eq!(stripe_share(30_000, n, true), 30_000 / n as u32, "{n}");
        assert_eq!(stripe_share(0, n, true), 0, "uncapped stays uncapped");
    }
    assert_eq!(stripe_share(3, 4, true), 1, "never a zero cap");
}

#[test]
fn an_encoder_under_its_cap_keeps_twice_its_area_share() {
    for n in 1..=8 {
        for t in TARGETS {
            assert_eq!(
                stripe_share(t, n, false),
                twice_the_area_share(t, n),
                "{t}/{n}"
            );
        }
    }
    assert_eq!(stripe_share(30_000, 1, false), 60_000);
}

/// Every software encoder this build has, opened capped as a stream opens it, keeps the
/// share it had.
#[test]
fn no_software_encoders_share_moves() {
    let codecs = [
        Codec::H264,
        Codec::Hevc,
        Codec::Av1,
        #[cfg(feature = "libvpx")]
        Codec::Vp8,
        #[cfg(feature = "libvpx")]
        Codec::Vp9,
    ];
    let software = [
        #[cfg(feature = "x264")]
        Backend::X264,
        #[cfg(feature = "libvpx")]
        Backend::Libvpx,
        #[cfg(feature = "libaom")]
        Backend::Libaom,
        #[cfg(feature = "svt-av1")]
        Backend::SvtAv1,
        #[cfg(feature = "kvazaar")]
        Backend::Kvazaar,
        #[cfg(feature = "x265")]
        Backend::X265,
    ];
    let mut opened = 0;
    for backend in software {
        for codec in codecs.into_iter().filter(|&c| backend.implements(c)) {
            let cfg = EncoderConfig {
                backend,
                codec,
                width: 320,
                height: 192,
                fps: 30,
                threads: 1,
                rate: RateConfig::new(24.0, 4_000, 30),
                best_quality: 16.0,
                preset: crate::encoder::DEFAULT_PRESET.into(),
            };
            let enc = crate::encoder::open(&cfg).unwrap_or_else(|e| panic!("{backend:?}: {e}"));
            for n in 1..=8 {
                for t in TARGETS {
                    assert_eq!(
                        stripe_share(t, n, enc.holds_cap()),
                        twice_the_area_share(t, n),
                        "{backend:?} {codec:?} {t}/{n}"
                    );
                }
            }
            opened += 1;
        }
    }
    assert!(opened > 0);
}

/// What a tap got: (size, keyframe) of each frame.
fn tapped(rx: &std::sync::mpsc::Receiver<crate::record::tap::Msg>) -> Vec<((u32, u32), bool)> {
    rx.try_iter()
        .filter_map(|m| match m {
            crate::record::tap::Msg::Frame(f) => Some((f.size, f.key)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_recording_takes_the_h264_cohorts_frames_at_its_encoders_size_without_a_viewer() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[HEVC, H264], Opts::default());
    let (_tap, rx) = hub.taps.add();
    hub.replan();
    for _ in 0..3 {
        push(&mut eng);
    }
    let h264 = eng
        .cohorts
        .iter()
        .find(|c| c.shared.cand == H264)
        .unwrap()
        .shared
        .id;
    assert_eq!(hub.taps.cohort(), h264);
    let got = tapped(&rx);
    assert_eq!(got.len(), 3, "{got:?}");
    assert!(got[0].1, "starts at a keyframe");
    assert!(got.iter().all(|f| f.0 == (W, H)), "{got:?}");
    assert!(hub.clients.lock().is_empty());
    // The pipeline rebuilt at a new size: the new cohort's frames say so, whatever the hub's
    // size is when they are read.
    drop(eng);
    let mut eng = Engine::new(
        config(),
        hub.clone(),
        800,
        600,
        &[HEVC, H264],
        fakes(Opts::default()),
    )
    .unwrap();
    hub.width.store(W, Ordering::Relaxed);
    push_at(&mut eng, 800, 600);
    let got = tapped(&rx);
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].1);
    assert_eq!(got[0].0, (800, 600));
}

/// What one viewer of the H.264 cohort gets over 30 captures, acking each frame, with a
/// recording beside it whose disk never takes a frame (`recording`) or none: (frames,
/// bytes, encodes, the cohort's target and rate, what the tap got).
fn a_viewer_beside(recording: bool) -> (usize, usize, usize, u32, u32, usize) {
    let hub = Hub::new();
    let encodes = Encodes::default();
    let mut eng = engine(
        &hub,
        &[H264_HW],
        Opts {
            h264_hw_encodes: Some(encodes.clone()),
            ..Opts::default()
        },
    );
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    // Never read: a recording whose writer is stuck on its disk.
    let tap = recording.then(|| hub.taps.add());
    let (mut frames, mut bytes) = (0, 0);
    for _ in 0..30 {
        push(&mut eng);
        while let Ok(m) = rx.try_recv() {
            if let Out::Bin(b) = m {
                frames += 1;
                bytes += b.len();
                assert!(c.ack(None, u32::from_be_bytes([b[2], b[3], b[4], b[5]])));
            }
        }
    }
    let h264 = eng
        .cohorts
        .iter()
        .find(|k| k.shared.cand == H264_HW)
        .unwrap();
    let tapped = tap.map_or(0, |(_, rx)| tapped(&rx).len());
    let n = encodes.lock().unwrap().len();
    (
        frames,
        bytes,
        n,
        h264.shared.target.load(Ordering::Relaxed),
        h264.fps(),
        tapped,
    )
}

#[test]
fn a_recording_on_a_stuck_disk_changes_nothing_a_viewer_gets() {
    let (frames, bytes, encodes, target, fps, _) = a_viewer_beside(false);
    let (r_frames, r_bytes, r_encodes, r_target, r_fps, tapped) = a_viewer_beside(true);
    assert_eq!(frames, 30);
    assert_eq!((r_frames, r_bytes), (frames, bytes), "the same frames");
    assert_eq!(r_encodes, encodes, "no encode of its own");
    assert_eq!(
        (r_target, r_fps),
        (target, fps),
        "the same rate and bitrate"
    );
    assert_eq!(tapped, 30, "the recording took the frames the viewer got");
}

#[test]
fn a_tap_is_none_of_the_cohorts_viewers() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264], Opts::default());
    let (_tap, _rx) = hub.taps.add();
    hub.replan();
    push(&mut eng);
    let views = eng.views();
    assert!(views[0].recorded && views[0].clients.is_empty());
    assert!(hub.cohort_clients(eng.cohorts[0].shared.id).is_empty());
    assert!(hub.video_clients().is_empty(), "not routed, not in deliver");
    assert!(flow_ok(&views[0].clients, 33.0));
}

#[test]
fn a_cohort_only_a_recording_takes_runs_at_the_framerate_and_its_own_bitrate() {
    let hub = Hub::new();
    let cfg = VideoConfig {
        high_fps: true,
        ..config()
    };
    let mut eng = Engine::new(
        cfg.clone(),
        hub.clone(),
        W,
        H,
        &[HEVC, H264_HW],
        fakes(Opts::default()),
    )
    .unwrap();
    // A viewer on HEVC, whose cohort's bitrate is its own.
    let (v, mut rv) = client(&hub);
    join_v2(&hub, &v, &[Codec::Hevc]);
    push(&mut eng);
    ready(&v, &drain(&mut rv));
    push(&mut eng);
    let hevc = |eng: &Engine| {
        let c = eng.cohorts.iter().find(|k| k.shared.cand == HEVC).unwrap();
        c.shared.target.load(Ordering::Relaxed)
    };
    let before = (hevc(&eng), hub.target_kbps.load(Ordering::Relaxed));
    let (_tap, rx) = hub.taps.add();
    hub.replan();
    // A capture every 100 ms: slower than any cap, so each is the H.264 cohort's to take.
    let mut t = Instant::now();
    for _ in 0..5 {
        t += Duration::from_millis(100);
        capture(&mut eng, W, H, Some(Band { y0: 0, y1: H }), t);
    }
    assert_eq!(tapped(&rx).len(), 5, "the H.264 cohort encodes for it");
    let h264 = eng
        .cohorts
        .iter()
        .find(|k| k.shared.cand == H264_HW)
        .unwrap();
    assert!(fps_cap(&cfg, H264_HW) > cfg.fps, "a cap above --framerate");
    assert_eq!(h264.fps(), cfg.fps, "held to --framerate");
    assert_eq!(
        (hevc(&eng), hub.target_kbps.load(Ordering::Relaxed)),
        before,
        "the viewer's bitrate is untouched"
    );
}

/// The frame ids a viewer got, and whether each was a keyframe.
fn frames_of(rx: &mut UnboundedReceiver<Out>) -> Vec<(u32, bool)> {
    videos(&drain(rx))
        .into_iter()
        .map(|(_, key, id, _)| (id, key))
        .collect()
}

#[test]
fn a_viewer_held_back_gets_no_keyframe_when_a_recording_starts() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264], Opts::default());
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    push(&mut eng);
    for (id, _) in frames_of(&mut rx) {
        assert!(c.ack(None, id));
    }
    // Frames it doesn't ack, until flow control holds the cohort back.
    let mut unacked = Vec::new();
    for _ in 0..10 {
        push(&mut eng);
        unacked.extend(frames_of(&mut rx).into_iter().map(|(id, _)| id));
    }
    assert!(!unacked.is_empty());
    assert!(!flow_ok(&eng.views()[0].clients, 33.0), "held back");
    let started = Instant::now();
    let (_tap, trx) = hub.taps.add();
    hub.replan();
    for _ in 0..5 {
        push(&mut eng);
    }
    assert_eq!(frames_of(&mut rx), [], "no keyframe while it is held back");
    assert!(tapped(&trx).is_empty(), "the recording waits");
    assert!(hub.taps.wants_key());
    // The viewer catches up: the recording's keyframe is a frame it has room for.
    for id in unacked {
        c.ack(None, id);
    }
    push(&mut eng);
    let got = frames_of(&mut rx);
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].1, "the keyframe the recording waited for");
    let t = tapped(&trx);
    assert_eq!(t.len(), 1, "{t:?}");
    assert!(t[0].1);
    assert!(!hub.taps.wants_key());
    println!(
        "recording start with a viewer held back: {} ms, 6 captures (until it caught up)",
        started.elapsed().as_millis()
    );
}

#[test]
fn a_recording_starts_at_the_next_capture_when_no_viewer_is_held_back() {
    let hub = Hub::new();
    let mut eng = engine(&hub, &[H264], Opts::default());
    let (c, mut rx) = client(&hub);
    join_legacy(&hub, &c);
    for _ in 0..3 {
        push(&mut eng);
        for (id, _) in frames_of(&mut rx) {
            assert!(c.ack(None, id));
        }
    }
    let started = Instant::now();
    let (_tap, trx) = hub.taps.add();
    hub.replan();
    let mut t = Instant::now();
    still(&mut eng, &mut t);
    let t = tapped(&trx);
    assert_eq!(t.len(), 1, "a keyframe on a still screen: {t:?}");
    assert!(t[0].1);
    println!(
        "recording start with no viewer held back: {} ms, 1 capture",
        started.elapsed().as_millis()
    );
}

#[test]
fn a_cohort_only_a_recording_takes_keeps_the_damage_it_skipped() {
    let hub = Hub::new();
    let cfg = VideoConfig {
        high_fps: true,
        paintover_burst: 0,
        ..config()
    };
    let mut eng = Engine::new(
        cfg.clone(),
        hub.clone(),
        W,
        H,
        &[HEVC, H264_HW],
        fakes(Opts::default()),
    )
    .unwrap();
    let (v, mut rv) = client(&hub);
    join_v2(&hub, &v, &[Codec::Hevc]);
    push(&mut eng);
    ready(&v, &drain(&mut rv));
    let (_tap, rx) = hub.taps.add();
    hub.replan();
    let t0 = Instant::now() + Duration::from_secs(1);
    let band = Some(Band { y0: 0, y1: H });
    capture(&mut eng, W, H, band, t0);
    assert_eq!(tapped(&rx).len(), 1, "the recording's first frame");
    // The last change before the screen goes still lands on a capture only HEVC takes.
    capture(&mut eng, W, H, band, t0 + Duration::from_millis(8));
    assert!(
        tapped(&rx).is_empty(),
        "too early for the H.264 cohort's cap"
    );
    for i in 1..=3 {
        capture(&mut eng, W, H, None, t0 + Duration::from_millis(100 * i));
    }
    assert_eq!(
        tapped(&rx).len(),
        1,
        "the change it skipped reaches the recording"
    );
}

/// Feeds `pace` `n` motion frames `gap_ms` apart from `at`, the cohort capped at `max`;
/// returns the time of the last and the budgeted rate after each.
fn feed(pace: &mut Pace, at: Instant, gap_ms: f64, n: usize, max: u32) -> (Instant, Vec<u32>) {
    let mut t = at;
    let mut seen = Vec::with_capacity(n);
    for i in 0..n {
        t = at + Duration::from_secs_f64(gap_ms * i as f64 / 1000.0);
        pace.took(t, max, 0);
        seen.push(pace.fps);
    }
    (t, seen)
}

/// What a second of frames delivered at `delivered` fps costs against the cap, each
/// picture budgeted at `cap / fps`.
fn spend(delivered: f64, fps: u32) -> f64 {
    delivered / fps as f64
}

#[test]
fn frames_delivered_faster_than_the_cap_are_each_budgeted_for_that_rate() {
    let mut pace = Pace::new(30);
    let (_, seen) = feed(&mut pace, Instant::now(), 1000.0 / 35.0, 70, 30);
    assert!(seen[..3].iter().all(|&f| f == 30), "{seen:?}");
    assert!(seen[3..].iter().all(|&f| f == 35), "{seen:?}");
    assert!(spend(35.0, pace.fps) <= 1.0);
}

#[test]
fn the_first_frames_are_budgeted_for_the_cap() {
    let mut pace = Pace::new(60);
    let (_, seen) = feed(&mut pace, Instant::now(), 1000.0 / 60.0, 3, 60);
    assert_eq!(seen, [60, 60, 60]);
}

#[test]
fn a_slower_delivery_lowers_the_budgeted_rate_within_about_a_second() {
    let mut pace = Pace::new(30);
    let (_, seen) = feed(&mut pace, Instant::now(), 1000.0 / 15.0, 30, 30);
    let at = seen.iter().position(|&f| f != 30).expect("lowered");
    assert!(at <= 16, "{seen:?}");
    assert!(
        seen[at..].iter().all(|&f| (15..=20).contains(&f)),
        "{seen:?}"
    );
}

#[test]
fn a_rate_change_is_budgeted_for_at_the_new_rate() {
    let mut pace = Pace::new(30);
    let (end, _) = feed(&mut pace, Instant::now(), 1000.0 / 30.0, 60, 30);
    let next = end + Duration::from_secs_f64(1.0 / 60.0);
    let (end, seen) = feed(&mut pace, next, 1000.0 / 60.0, 10, 60);
    assert!(seen[3..].iter().all(|&f| f == 60), "{seen:?}");
    let (_, seen) = feed(
        &mut pace,
        end + Duration::from_millis(17),
        1000.0 / 20.0,
        30,
        20,
    );
    assert!(seen.iter().all(|&f| f <= 40), "{seen:?}");
    assert!(seen[seen.len() - 5..].iter().all(|&f| f <= 25), "{seen:?}");
}

#[test]
fn a_pause_does_not_leave_the_next_frames_budgeted_for_the_trickle_before_it() {
    let mut pace = Pace::new(30);
    let (end, seen) = feed(&mut pace, Instant::now(), 200.0, 20, 30);
    assert_eq!(seen.last(), Some(&FPS_FLOOR));
    let (_, seen) = feed(
        &mut pace,
        end + Duration::from_secs(2),
        1000.0 / 30.0,
        30,
        30,
    );
    assert!(seen.iter().all(|&f| f == 30), "{seen:?}");
    assert!(seen.iter().all(|&f| spend(30.0, f) <= 1.0));
}

#[derive(Default)]
struct FakeCapturer {
    queued_change: bool,
    rebuild: bool,
    pumps: usize,
}

impl CaptureEvents for FakeCapturer {
    fn needs_rebuild(&self) -> bool {
        self.rebuild
    }

    fn pump(&mut self) -> Result<(), String> {
        self.pumps += 1;
        self.rebuild |= std::mem::take(&mut self.queued_change);
        Ok(())
    }
}

const OLD: (u32, u32) = (W, H);

fn request_published_size() -> Arc<Hub> {
    let hub = Hub::new();
    hub.width.store(OLD.0, Ordering::Relaxed);
    hub.height.store(OLD.1, Ordering::Relaxed);
    *hub.resize_req.lock() = Some(OLD);
    hub
}

#[test]
fn a_queued_display_change_keeps_the_request_for_the_old_size() {
    let hub = request_published_size();
    let mut cap = FakeCapturer {
        queued_change: true,
        ..Default::default()
    };
    assert_eq!(pump_and_check_restart(&mut cap, &hub), Ok(true));
    assert_eq!(cap.pumps, 1);
    assert_eq!(hub.resize_req.lock().take(), Some(OLD));
    assert_eq!(hub.resize_req.lock().take(), None);
}

#[test]
fn an_unchanged_display_clears_the_request_for_its_size_without_a_restart() {
    let hub = request_published_size();
    let mut cap = FakeCapturer::default();
    assert_eq!(pump_and_check_restart(&mut cap, &hub), Ok(false));
    assert_eq!(cap.pumps, 1);
    assert_eq!(hub.resize_req.lock().take(), None);
}

const fn rows(y0: u32, y1: u32) -> Band {
    Band { y0, y1 }
}

/// Runs `take_late` on pieces that arrive one per grab, the last again and again if `endless`;
/// returns the rows, the map and how often it grabbed.
fn late(
    band: Option<Band>,
    map: Option<Vec<u8>>,
    until: Instant,
    pieces: &[(Band, Vec<u8>)],
    endless: bool,
) -> (Option<(u32, u32)>, Option<Vec<u8>>, usize) {
    let (mut band, mut map, mut grabs) = (band, map, 0);
    let grab = || {
        let i = if endless { 0 } else { grabs };
        grabs += 1;
        Ok(pieces.get(i).map(|(b, m)| (rows(b.y0, b.y1), m.clone())))
    };
    take_late(&mut band, &mut map, until, grab).unwrap();
    (band.map(|b| (b.y0, b.y1)), map, grabs)
}

fn a_minute() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

#[test]
fn what_is_drawn_during_a_grab_joins_its_picture() {
    let pieces = [
        (rows(700, 720), vec![0, 0, 0, 1]),
        (rows(300, 400), vec![0, 1, 0, 0]),
    ];
    let map = Some(vec![1, 0, 0, 0]);
    let (band, map, grabs) = late(Some(rows(0, 20)), map, a_minute(), &pieces, false);
    assert_eq!(band, Some((0, 720)));
    assert_eq!(map, Some(vec![1, 1, 0, 1]));
    assert_eq!(grabs, 3);
}

#[test]
fn a_program_that_never_stops_drawing_cannot_hold_a_capture_back() {
    let piece = [(rows(0, 16), vec![1])];
    let grabs = |until| late(Some(rows(0, 16)), Some(vec![1]), until, &piece, true).2;
    assert_eq!(grabs(a_minute()), LATE_GRABS as usize);
    assert_eq!(grabs(Instant::now()), 0);
}

#[test]
fn a_whole_picture_stays_whole_with_late_damage() {
    let pieces = [(rows(16, 32), vec![0, 1])];
    let (band, map, grabs) = late(None, None, a_minute(), &pieces, false);
    assert_eq!((band, map, grabs), (Some((16, 32)), None, 2));
}

fn on_its_way(c: &Client, id: u32, sent: Instant) {
    c.inflight.lock().push_back(Inflight {
        id,
        sent,
        bytes: 5000,
        held: false,
        pass: false,
        sharpens: false,
    });
}

/// Pings that wait behind the pictures must not make room for more of them.
#[test]
fn the_queue_is_no_part_of_the_way() {
    let hub = Hub::new();
    let sent = Instant::now()
        .checked_sub(Duration::from_millis(500))
        .unwrap();
    let flows = |pings: u32, took: Option<u64>| {
        let (c, _rx) = client(&hub);
        c.started.store(true, Ordering::Relaxed);
        c.min_rtt_ms.store(pings, Ordering::Relaxed);
        if let Some(ms) = took {
            on_its_way(&c, 1, sent);
            c.on_ack_at(1, sent + Duration::from_millis(ms));
        }
        on_its_way(&c, 2, sent);
        flow_ok(&[c], 16.0)
    };
    assert!(flows(100_000, None), "nothing else is known");
    assert!(flows(100_000, Some(90_000)));
    assert!(!flows(100_000, Some(40)));
    assert!(!flows(20, Some(90_000)), "never more than by the pings");
}

/// A viewer whose pictures are sent every 50 ms, so that one is always on its way.
struct NeverIdle {
    c: Arc<Client>,
    start: Instant,
    id: u32,
}

impl NeverIdle {
    fn new(hub: &Hub, pings: u32) -> Self {
        let (c, _rx) = client(hub);
        c.started.store(true, Ordering::Relaxed);
        c.min_rtt_ms.store(pings, Ordering::Relaxed);
        let start = Instant::now();
        let b = NeverIdle { c, start, id: 1 };
        on_its_way(&b.c, 1, b.at(0));
        b
    }

    fn at(&self, ms: u64) -> Instant {
        self.start + Duration::from_millis(ms)
    }

    /// The next picture takes `ms`. Returns when it was acknowledged.
    fn took(&mut self, ms: u64) -> u64 {
        let sent = (self.id as u64 - 1) * 50;
        self.id += 1;
        on_its_way(&self.c, self.id, self.at(sent + 50));
        self.c.on_ack_at(self.id - 1, self.at(sent + ms));
        sent + ms
    }

    /// With a picture on its way for `age` ms.
    fn way(&self, age: u128, at: u64) -> Option<u32> {
        let rtt = self.c.min_rtt_ms.load(Ordering::Relaxed);
        self.c.delay.lock().way_ms(rtt, age, self.at(at))
    }
}

/// After ten seconds without a picture that was about as fast, the queue runs empty once.
#[test]
fn the_way_is_measured_anew_when_no_picture_is_as_fast_any_more() {
    let hub = Hub::new();
    let mut b = NeverIdle::new(&hub, 1000);
    b.took(60);
    b.took(120);
    for _ in 0..100 {
        b.took(121);
    }
    let now = b.took(120);
    assert_eq!(b.way(500, now), Some(60), "about as fast");
    let first = b.took(121);
    let mut now = first;
    while now < first + 9_950 {
        now = b.took(121);
        assert_eq!(b.way(500, now), Some(60));
    }
    let since = b.took(121);
    assert_eq!(since, first + 10_000);
    assert_eq!(b.way(71, since), None);
    assert_eq!(b.way(171, since + 100), None, "sent before");
    assert_eq!(b.way(1070, since + 999), None);
    b.took(121);
    assert_eq!(b.way(99, since + 100), Some(1000), "sent since");
    b.took(140);
    assert_eq!(b.way(500, since + 200), Some(140));
}

#[test]
fn the_queue_gets_a_second_to_run_empty() {
    let hub = Hub::new();
    let mut b = NeverIdle::new(&hub, 1000);
    b.took(60);
    let first = b.took(300);
    let mut now = first;
    while now < first + 10_000 {
        now = b.took(300);
    }
    assert_eq!(b.way(1200, now + 999), None);
    assert_eq!(b.way(1200, now + 1000), Some(1000));
    b.took(20);
    assert_eq!(
        b.way(500, now + 1000),
        Some(20),
        "nothing from before counts"
    );

    // not at all if the pings say that the way is no longer
    let mut b = NeverIdle::new(&hub, 60);
    b.took(60);
    for _ in 0..400 {
        let now = b.took(300);
        assert_eq!(b.way(500, now), Some(60));
    }
    b.c.min_rtt_ms.store(61, Ordering::Relaxed);
    let now = b.took(300);
    assert_eq!(b.way(500, now), None);

    // and it is over as soon as nothing is on its way
    b.c.inflight.lock().clear();
    assert!(flow_ok(std::slice::from_ref(&b.c), 16.0));
    assert_eq!(b.way(20_000, now), Some(61));
}

/// The others wait for a viewer that stopped answering until it counts as stalled, [`STALL_MS`]
/// after its last answer, and not a millisecond longer because its queue was running empty.
#[test]
fn a_queue_that_never_runs_empty_holds_the_others_no_longer() {
    let hub = Hub::new();
    for silent in [1_500, STALL_MS as u64 - 1_000, STALL_MS as u64 + 1] {
        for empties in [false, true] {
            let (a, _rx) = client(&hub);
            let (b, _rx) = client(&hub);
            let since = Instant::now()
                .checked_sub(Duration::from_millis(silent))
                .unwrap();
            for c in [&a, &b] {
                c.started.store(true, Ordering::Relaxed);
                *c.acked_at.lock() = since;
            }
            on_its_way(&b, 1, since);
            b.delay.lock().empties = empties.then_some(since);
            let flows = flow_ok(&[a, b.clone()], 16.0);
            let stalled = silent > STALL_MS as u64;
            let in_time = since.elapsed().as_millis() <= STALL_MS;
            assert!(flows || !stalled, "{silent} ms, {empties}");
            assert!(!flows || stalled || !in_time, "{silent} ms, {empties}");
            assert_eq!(b.backlog().0 == 0, flows);
        }
    }
}

/// All viewers of an encoder wait while the queue to one of them runs empty, and go on with its answer.
#[test]
fn the_others_wait_while_a_queue_runs_empty() {
    let hub = Hub::new();
    let (a, _rx) = client(&hub);
    let (b, _rx) = client(&hub);
    let both = [a, b.clone()];
    both.iter()
        .for_each(|c| c.started.store(true, Ordering::Relaxed));
    on_its_way(&b, 1, Instant::now());
    assert!(flow_ok(&both, 16.0));
    b.delay.lock().empties = Some(Instant::now());
    b.inflight.lock()[0].sent -= Duration::from_millis(50);
    assert!(!flow_ok(&both, 16.0), "sent before");
    b.on_ack(1);
    assert!(flow_ok(&both, 16.0));
    on_its_way(&b, 2, Instant::now());
    assert!(flow_ok(&both, 16.0), "once");
}

/// Only a picture sent on its own can tell that the way is a little longer.
#[test]
fn a_little_longer_way_is_seen_when_a_picture_is_sent_on_its_own() {
    let hub = Hub::new();
    let mut b = NeverIdle::new(&hub, 1000);
    b.took(60);
    let now = b.took(110);
    assert_eq!(b.way(500, now), Some(60));
    b.c.inflight.lock().clear();
    assert!(flow_ok(std::slice::from_ref(&b.c), 16.0));
    assert_eq!(
        b.way(500, now),
        Some(60),
        "an idle link is no reason to forget it"
    );
    let mut alone = |at: u64, ms: u64| {
        b.id += 1;
        on_its_way(&b.c, b.id, b.at(at));
        b.c.on_ack_at(b.id, b.at(at + ms));
        b.way(500, at + ms)
    };
    assert_eq!(alone(1_000, 120), Some(120));
    assert_eq!(alone(1_500, 110), Some(110));
    assert_eq!(alone(2_000, 121), Some(60), "much longer");
    assert_eq!(alone(11_999, 121), Some(60));
    assert_eq!(
        alone(12_000, 121),
        Some(1000),
        "for ten seconds, and nothing is on its way"
    );
    assert_eq!(alone(13_000, 121), Some(121));
}
