//! VA-API: discovery of every render node's encode entrypoints, and EXPERIMENTAL
//! H.264, HEVC and AV1 encoders (8-bit 4:2:0, IDR + P, one reference). libva is loaded
//! at runtime so hosts without it start as usual.
//!
//! The driver is only ever loaded and called in another process: the probe's child, and for
//! streaming one helper per encoder ([`remote`]), which the server kills when it stops
//! answering. A driver that hangs or crashes costs its helper, not the server.
//!
//! On real hardware, H.264 and HEVC have encoded for a minute each on an AMD Vega GPU (Mesa,
//! #55, #57), and streams have run for minutes on an Intel N97 (H.264, #70) and on a virtual
//! function of an Intel N100 (#65), both with Intel's media driver. That N100 was reset twice:
//! by low-power encoding at constant bitrate (#60), and once more on the full entrypoint for a
//! reason not found. AV1 has never run on a device. So `--encoder auto` never picks VA-API,
//! only `--encoder vaapi` does.

mod av1;
mod bits;
mod check;
mod decode;
mod driver;
mod ffi;
mod h264;
mod hevc;
mod session;
#[cfg(test)]
mod tests;

use super::caps::{
    Acceleration, Chroma, EncoderCapability, EncoderLimits, PixelFormat, Probe as Found,
    ProbeProvider, ProbeStatus, ProfileCapability,
};
use super::remote::{self, proc, Device, Kind, Policy, Remote, TIMING};
use super::{
    hw, isolate, AccessUnit, Backend, Codec, EncodeError, EncodeOptions, EncoderConfig, FrameView,
    RateConfig, VideoEncoder,
};
use decode::Decoder;
use driver::{Driver, VaDriver};
use ffi::{
    VAConfigAttrib, VADisplay, VAStatus, Va, ATTRIB_MAX_HEIGHT, ATTRIB_MAX_WIDTH,
    ATTRIB_NOT_SUPPORTED, ATTRIB_RT_FORMAT, ENTRYPOINT_ENC_SLICE, ENTRYPOINT_ENC_SLICE_LP,
    RT_FORMAT_YUV420, RT_FORMAT_YUV420_10,
};
use session::{choose, Session};
use std::ffi::c_int;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// VA-API as its helpers run it.
static KIND: Kind = Kind {
    backend: Backend::Vaapi,
    name: "VA-API",
    codecs: &[Codec::H264, Codec::Hevc, Codec::Av1],
};

/// This process's VA-API.
static POLICY: Policy = Policy::new(&KIND, TIMING);

/// How the refusal of a device starts that has another driver than the probe found.
const MOVED: &str = "it has another driver now";

/// The devices the probe verified each codec on, in the order it listed them.
static VERIFIED: Mutex<Vec<(Codec, String)>> = Mutex::new(Vec::new());

fn verified(codec: Codec) -> Vec<String> {
    let v = VERIFIED.lock().unwrap_or_else(|e| e.into_inner());
    v.iter()
        .filter(|(c, _)| *c == codec)
        .map(|(_, d)| d.clone())
        .collect()
}

/// A device as the probe and the helpers name it: its render node and the driver on it.
fn label(node: &str, vendor: &str) -> String {
    match vendor {
        "" => node.into(),
        v => format!("{node} ({v})"),
    }
}

/// The render node in a [`label`].
fn node_of(device: &str) -> &str {
    let name = device.find("/renderD").unwrap_or(0);
    let end = device[name..].find(" (").map_or(device.len(), |i| name + i);
    &device[..end]
}

/// The driver on `device`, if it is still the one the probe found there. Another one is only
/// started and asked for its name: it isn't even shut down, as this process ends soon anyway.
fn driver_on(device: &str) -> Result<VaDriver, EncodeError> {
    let node = node_of(device);
    let mut drv = VaDriver::open(Path::new(node))?;
    let now = label(node, &drv.vendor());
    if now == device {
        return Ok(drv);
    }
    std::mem::forget(drv);
    Err(EncodeError(format!("{MOVED}: {now}")))
}

/// Leaves `device` alone until the next probe, so that no other size starts its new driver.
fn forget(device: &str) {
    let mut v = VERIFIED.lock().unwrap_or_else(|e| e.into_inner());
    v.retain(|(_, d)| d != device);
}

/// Keeps the devices in `caps` that can carry a stream, by the registry's own rule.
fn remember(caps: &[EncoderCapability]) {
    let devices = caps
        .iter()
        .map(|c| EncoderCapability {
            implemented: true,
            ..c.clone()
        })
        .filter(EncoderCapability::eligible)
        .map(|c| (c.codec, c.device_id))
        .collect();
    *VERIFIED.lock().unwrap_or_else(|e| e.into_inner()) = devices;
}

/// The probe in processes of its own, for [`open`] to keep to what it verifies.
pub fn provider(child: isolate::Child) -> Box<dyn ProbeProvider> {
    Box::new(Devices(child))
}

/// Probes every device at once, each in a child of its own: a driver that hangs or crashes
/// costs its device alone.
struct Devices(isolate::Child);

impl Devices {
    fn each(&self, nodes: &[PathBuf]) -> Vec<Found> {
        let failed = |e: String| Found::failed(Backend::Vaapi, format!("probe didn't start: {e}"));
        let timeout = self.0.timeout;
        std::thread::scope(|s| {
            let mut running = Vec::new();
            for node in nodes {
                let cmd = (self.0.command)().map(|mut cmd| {
                    cmd.arg(isolate::DEVICE).arg(node);
                    cmd
                });
                let probe = move || match cmd {
                    Ok(cmd) => isolate::run(cmd, Backend::Vaapi, timeout),
                    Err(e) => failed(e),
                };
                let name = "probe-device".to_string();
                let thread = std::thread::Builder::new().name(name);
                running.push(thread.spawn_scoped(s, probe));
            }
            let done = running.into_iter().map(|r| match r {
                Ok(t) => t.join().unwrap_or_else(|_| failed("it panicked".into())),
                Err(e) => failed(e.to_string()),
            });
            done.collect()
        })
    }
}

impl ProbeProvider for Devices {
    fn backend(&self) -> Backend {
        self.0.backend()
    }

    fn probe(&self) -> Found {
        let found = match devices() {
            Ok(nodes) => gather(nodes.iter().zip(self.each(&nodes))),
            Err(e) => Found::failed(Backend::Vaapi, e),
        };
        remember(&found.caps);
        found
    }

    fn bounded(&self) -> bool {
        self.0.bounded()
    }
}

/// Why VA-API is off in this process, as it stands now.
pub fn off() -> Option<String> {
    POLICY.off()
}

/// More than any driver reports; bounds what we allocate for its lists.
const MAX_LIST: c_int = 256;

/// One encode entrypoint of one profile, as libva reported it.
#[derive(Clone, Debug, PartialEq)]
pub struct Entrypoint {
    pub profile: c_int,
    pub entrypoint: c_int,
    pub rt_format: Option<u32>,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
}

/// The codec and profile a VAProfile stands for.
fn profile(p: c_int) -> Option<(Codec, ProfileCapability)> {
    let (codec, name, depth, chroma) = match p {
        13 => (Codec::H264, "constrained_baseline", 8, Chroma::Yuv420),
        6 => (Codec::H264, "main", 8, Chroma::Yuv420),
        7 => (Codec::H264, "high", 8, Chroma::Yuv420),
        36 => (Codec::H264, "high10", 10, Chroma::Yuv420),
        17 => (Codec::Hevc, "main", 8, Chroma::Yuv420),
        18 => (Codec::Hevc, "main10", 10, Chroma::Yuv420),
        23 => (Codec::Hevc, "main12", 12, Chroma::Yuv420),
        24 => (Codec::Hevc, "main422_10", 10, Chroma::Yuv422),
        25 => (Codec::Hevc, "main422_12", 12, Chroma::Yuv422),
        26 => (Codec::Hevc, "main444", 8, Chroma::Yuv444),
        27 => (Codec::Hevc, "main444_10", 10, Chroma::Yuv444),
        28 => (Codec::Hevc, "main444_12", 12, Chroma::Yuv444),
        32 => (Codec::Av1, "main", 8, Chroma::Yuv420),
        33 => (Codec::Av1, "high", 8, Chroma::Yuv444),
        _ => return None,
    };
    Some((codec, ProfileCapability::new(name, depth, chroma)))
}

/// What a render node's encode entrypoints add up to, one capability per codec.
/// Decode-only (VLD) and other non-encode entrypoints are not encoders.
pub fn caps(node: &str, entrypoints: &[Entrypoint]) -> Vec<EncoderCapability> {
    let mut out: Vec<EncoderCapability> = Vec::new();
    for e in entrypoints {
        if !matches!(e.entrypoint, ENTRYPOINT_ENC_SLICE | ENTRYPOINT_ENC_SLICE_LP) {
            continue;
        }
        let Some((codec, prof)) = profile(e.profile) else {
            continue;
        };
        let i = match out.iter().position(|c| c.codec == codec) {
            Some(i) => i,
            None => {
                let mut c =
                    EncoderCapability::new(codec, Backend::Vaapi, Acceleration::Hardware, node);
                c.limits = EncoderLimits {
                    pixel_formats: Some(Vec::new()),
                    ..Default::default()
                };
                out.push(c);
                out.len() - 1
            }
        };
        let c = &mut out[i];
        // AV1's main profile is 8- and 10-bit; only the RT formats say which, so without
        // them its depth stays unknown.
        let profs = match e.rt_format {
            _ if e.profile != 32 => vec![prof],
            Some(f) => [(RT_FORMAT_YUV420, 8), (RT_FORMAT_YUV420_10, 10)]
                .into_iter()
                .filter(|&(bit, _)| f & bit != 0)
                .map(|(_, depth)| ProfileCapability::new("main", depth, Chroma::Yuv420))
                .collect(),
            None => Vec::new(),
        };
        for p in profs {
            if !c.profiles.contains(&p) {
                c.profiles.push(p);
            }
        }
        let l = &mut c.limits;
        // Several entrypoints: the smaller maximum holds for whichever one is used.
        for (have, got) in [
            (&mut l.max_width, e.max_width),
            (&mut l.max_height, e.max_height),
        ] {
            if let Some(g) = got {
                *have = Some(have.map_or(g, |h| h.min(g)));
            }
        }
        if let (Some(f), Some(fmts)) = (e.rt_format, l.pixel_formats.as_mut()) {
            for (bit, fmt) in [
                (RT_FORMAT_YUV420, PixelFormat::Nv12),
                (RT_FORMAT_YUV420_10, PixelFormat::P010),
            ] {
                if f & bit != 0 && !fmts.contains(&fmt) {
                    fmts.push(fmt);
                }
            }
        }
    }
    for c in &mut out {
        if c.limits.pixel_formats.as_ref().is_some_and(Vec::is_empty) {
            c.limits.pixel_formats = None;
        }
        if !c.profiles.is_empty() && !c.profiles.iter().any(ProfileCapability::baseline) {
            c.status = ProbeStatus::ProbeOnly;
        }
    }
    out
}

/// A display's encode entrypoints and vendor string.
unsafe fn query(va: &Va, dpy: VADisplay) -> Result<(Vec<Entrypoint>, String), String> {
    let (mut major, mut minor) = (0, 0);
    let r = (va.initialize)(dpy, &mut major, &mut minor);
    if r != 0 {
        (va.terminate)(dpy);
        return Err(format!("vaInitialize failed ({r})"));
    }
    let res = entrypoints(va, dpy).map(|e| (e, vendor_string(va, dpy)));
    (va.terminate)(dpy);
    res
}

/// A list libva fills up to the `max` it reported, which is what it is given room for.
unsafe fn list(
    max: c_int,
    fill: impl FnOnce(*mut c_int, *mut c_int) -> VAStatus,
) -> Result<Vec<c_int>, String> {
    if max > MAX_LIST {
        return Err(format!("reports {max} list entries, more than {MAX_LIST}"));
    }
    if max <= 0 {
        return Ok(Vec::new());
    }
    let mut v = vec![0; max as usize];
    let mut got: c_int = 0;
    let r = fill(v.as_mut_ptr(), &mut got);
    if r != 0 {
        return Err(format!("failed ({r})"));
    }
    v.truncate(got.clamp(0, max) as usize);
    Ok(v)
}

unsafe fn entrypoints(va: &Va, dpy: VADisplay) -> Result<Vec<Entrypoint>, String> {
    let profiles = list((va.max_num_profiles)(dpy), |p, n| {
        (va.query_profiles)(dpy, p, n)
    })
    .map_err(|e| format!("vaQueryConfigProfiles {e}"))?;
    let max_eps = (va.max_num_entrypoints)(dpy);
    if max_eps > MAX_LIST {
        return Err(format!(
            "vaMaxNumEntrypoints reports {max_eps}, more than {MAX_LIST}"
        ));
    }
    let mut out = Vec::new();
    for p in profiles.into_iter().filter(|&p| profile(p).is_some()) {
        let Ok(eps) = list(max_eps, |e, n| (va.query_entrypoints)(dpy, p, e, n)) else {
            continue;
        };
        for e in eps
            .into_iter()
            .filter(|&e| matches!(e, ENTRYPOINT_ENC_SLICE | ENTRYPOINT_ENC_SLICE_LP))
        {
            let mut attrs = [ATTRIB_RT_FORMAT, ATTRIB_MAX_WIDTH, ATTRIB_MAX_HEIGHT]
                .map(|kind| VAConfigAttrib { kind, value: 0 });
            let ok = (va.get_config_attributes)(dpy, p, e, attrs.as_mut_ptr(), 3) == 0;
            let v = |i: usize| {
                (ok && attrs[i].value != ATTRIB_NOT_SUPPORTED && attrs[i].value != 0)
                    .then_some(attrs[i].value)
            };
            out.push(Entrypoint {
                profile: p,
                entrypoint: e,
                rt_format: v(0),
                max_width: v(1),
                max_height: v(2),
            });
        }
    }
    Ok(out)
}

unsafe fn vendor_string(va: &Va, dpy: VADisplay) -> String {
    let s = (va.vendor)(dpy);
    if s.is_null() {
        return String::new();
    }
    let n = libc::strnlen(s, 256);
    String::from_utf8_lossy(std::slice::from_raw_parts(s as *const u8, n)).into_owned()
}

/// Every device in this process, one after the other.
pub struct Probe;

impl ProbeProvider for Probe {
    fn backend(&self) -> Backend {
        Backend::Vaapi
    }

    fn probe(&self) -> Found {
        match devices() {
            Ok(nodes) => gather(nodes.iter().map(|n| (n, probe_on(n)))),
            Err(e) => Found::failed(Backend::Vaapi, e),
        }
    }
}

/// Puts what the probes of single devices found together.
fn gather<'a>(each: impl Iterator<Item = (&'a PathBuf, Found)>) -> Found {
    let mut all = Found::default();
    for (node, found) in each {
        all.caps.extend(found.caps);
        for d in found.diagnostics {
            let device = d.device.unwrap_or_else(|| node.display().to_string());
            all.note(Backend::Vaapi, Some(&device), d.reason);
        }
    }
    all
}

/// Probes the device `node` in this process.
pub fn probe_on(node: &Path) -> Found {
    let failed = |e: String| Found::failed(Backend::Vaapi, e);
    let va = match Va::load() {
        Ok(v) => v,
        Err(e) => return failed(e),
    };
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(node)
    {
        Ok(f) => f,
        Err(e) => return failed(format!("can't open: {e}")),
    };
    let dpy = unsafe { (va.get_display_drm)(file.as_raw_fd()) };
    if dpy.is_null() {
        return failed("vaGetDisplayDRM failed".into());
    }
    let (eps, vendor) = match unsafe { query(&va, dpy) } {
        Ok(r) => r,
        Err(e) => return failed(e),
    };
    drop(file);
    let mut found = Found {
        caps: caps(&label(&node.display().to_string(), &vendor), &eps),
        ..Default::default()
    };
    if found.caps.is_empty() {
        return failed("no encode entrypoints".into());
    }
    for c in &mut found.caps {
        if c.status == ProbeStatus::Discovered {
            verify(c, node);
        }
    }
    found
}

static NODES: OnceLock<PathBuf> = OnceLock::new();

/// Looks for render nodes in `dir` from now on, for the tests that bring a driver of their
/// own.
pub fn render_nodes_in(dir: PathBuf) {
    let _ = NODES.set(dir);
}

/// The render nodes in `/dev/dri`, sorted.
fn render_nodes() -> Result<Vec<PathBuf>, String> {
    let dir = NODES.get().map_or(Path::new("/dev/dri"), PathBuf::as_path);
    let mut nodes: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("no {}: {e}", dir.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("renderD"))
        })
        .collect();
    nodes.sort();
    Ok(nodes)
}

/// The render nodes to probe, or why there are none.
fn devices() -> Result<Vec<PathBuf>, String> {
    match render_nodes()? {
        n if n.is_empty() => Err("no render nodes in /dev/dri".into()),
        n => Ok(n),
    }
}

/// The size of the pictures a probe encodes, unless the driver needs larger ones.
const SAMPLE: (u32, u32) = (640, 352);

/// The size of the pictures a probe of `codec` encodes on `drv`: [`SAMPLE`], grown to the
/// driver's minimum for the profile and entrypoint a session picks, in whole macroblocks.
fn sample_size(drv: &mut dyn Driver, codec: Codec) -> (u32, u32) {
    let (profiles, extra) = match codec {
        Codec::H264 => (h264::PROFILES, &[][..]),
        Codec::Hevc => (hevc::PROFILES, hevc::EXTRA),
        Codec::Av1 => (av1::PROFILES, av1::EXTRA),
        #[allow(unreachable_patterns)]
        _ => return SAMPLE,
    };
    let Some((w, h)) = choose(drv, profiles, SAMPLE, extra)
        .ok()
        .and_then(|c| drv.min_size(c.profile, c.entrypoint))
    else {
        return SAMPLE;
    };
    (
        w.max(SAMPLE.0).next_multiple_of(16),
        h.max(SAMPLE.1).next_multiple_of(16),
    )
}

/// Checks a session for `codec` on `drv`, at a size the driver takes.
fn sample_on(
    mut drv: Box<dyn Driver>,
    decoder: Option<Decoder>,
    codec: Codec,
) -> Result<(), EncodeError> {
    let (w, h) = sample_size(drv.as_mut(), codec);
    let cfg = check::config(&hw::sample_config(Backend::Vaapi, codec, w, h, 30));
    check::run(session(drv, &cfg)?.as_mut(), &cfg, decoder)
}

/// What decodes the pictures of a session for `codec` on the driver `open` gives; none for
/// AV1, whose streams are only checked for their shape.
fn decoder_on(
    open: impl FnOnce() -> Result<VaDriver, EncodeError>,
    codec: Codec,
) -> Result<Option<Decoder>, EncodeError> {
    match Decoder::knows(codec) {
        true => Decoder::open(Box::new(open()?), codec).map(Some),
        false => Ok(None),
    }
}

/// Marks `c` verified if a session on `node` passes the check, unavailable if not.
fn verify(c: &mut EncoderCapability, node: &Path) {
    if !Backend::Vaapi.implements(c.codec) {
        return;
    }
    let open = || VaDriver::open(node);
    let r = open().and_then(|d| sample_on(Box::new(d), decoder_on(open, c.codec)?, c.codec));
    match r {
        Ok(()) => {
            c.status = ProbeStatus::Verified;
            c.low_latency = Some(true);
            c.keyframe_control = Some(true);
        }
        Err(e) => c.status = ProbeStatus::Unavailable(format!("sample encode: {e}")),
    }
}

/// A session for `cfg` on `drv`.
fn session(
    drv: Box<dyn Driver>,
    cfg: &EncoderConfig,
) -> Result<Box<dyn VideoEncoder>, EncodeError> {
    served(drv, cfg).map(|s| s.enc)
}

/// A session as its helper serves it.
struct Served {
    enc: Box<dyn VideoEncoder>,
    low_power: bool,
}

impl remote::helper::Served for Served {
    const BACKEND: Backend = Backend::Vaapi;

    fn low_power(&self) -> Option<bool> {
        Some(self.low_power)
    }
}

impl VideoEncoder for Served {
    fn set_rate(&mut self, rate: RateConfig) -> Result<(), EncodeError> {
        self.enc.set_rate(rate)
    }

    fn encode(
        &mut self,
        f: &FrameView<'_>,
        opts: EncodeOptions<'_>,
    ) -> Result<Vec<AccessUnit>, EncodeError> {
        self.enc.encode(f, opts)
    }

    fn drain(&mut self) -> Result<Vec<AccessUnit>, EncodeError> {
        self.enc.drain()
    }

    fn holds_cap(&self) -> bool {
        self.enc.holds_cap()
    }
}

fn served(mut drv: Box<dyn Driver>, cfg: &EncoderConfig) -> Result<Served, EncodeError> {
    let size = (cfg.width, cfg.height);
    let low_power;
    let enc: Box<dyn VideoEncoder> = match cfg.codec {
        Codec::H264 => {
            let mut c = choose(drv.as_mut(), h264::PROFILES, size, &[])?;
            let slices = h264::H264::wants_slice_headers(&drv.vendor());
            c.packed = h264::H264::packed(c.packed, slices);
            low_power = c.low_power();
            Box::new(Session::new(drv, &c, cfg, |c, rc| {
                h264::H264::new(c, cfg, rc)
            })?)
        }
        Codec::Hevc => {
            let mut c = choose(drv.as_mut(), hevc::PROFILES, size, hevc::EXTRA)?;
            c.packed = hevc::Hevc::packed(c.packed);
            low_power = c.low_power();
            Box::new(Session::new(drv, &c, cfg, |c, rc| {
                hevc::Hevc::new(c, cfg, rc)
            })?)
        }
        Codec::Av1 => {
            let mut c = choose(drv.as_mut(), av1::PROFILES, size, av1::EXTRA)?;
            c.packed = av1::Av1::packed(c.packed);
            low_power = c.low_power();
            Box::new(Session::new(drv, &c, cfg, |c, rc| {
                av1::Av1::new(c, cfg, rc)
            })?)
        }
        #[allow(unreachable_patterns)]
        c => return Err(EncodeError(format!("VA-API has no {c:?} encoder"))),
    };
    Ok(Served { enc, low_power })
}

#[cfg(test)]
fn open_on(node: &Path, cfg: &EncoderConfig) -> Result<Box<dyn VideoEncoder>, EncodeError> {
    VaDriver::open(node).and_then(|d| session(Box::new(d), cfg))
}

/// Opens a VA-API encoder for `cfg` in a helper process, on the first device that takes it of
/// those the probe verified its codec on. On each, each new session is first opened and checked
/// in a child process; one that crashes, fails or codes something else than it was given
/// ([`check`]) is never streamed from, and the caller falls back to its next encoder; one that
/// hangs there turns VA-API off, as while streaming. The server itself never loads or calls the
/// driver.
pub fn open(cfg: &EncoderConfig) -> Result<Box<dyn VideoEncoder>, EncodeError> {
    if !isolate::self_exec() {
        return Err(EncodeError(
            "VA-API needs the helper process: this program doesn't run starfold's helpers".into(),
        ));
    }
    let mut why = Vec::new();
    for device in verified(cfg.codec) {
        if off().is_some() {
            break;
        }
        let r = hw::preflight(cfg, &device, |spec| {
            isolate::session(Backend::Vaapi, spec, super::caps::PROBE_TIMEOUT)
        })
        .and_then(|()| {
            let spawn = |s: &proc::Section| proc::spawn_helper(Backend::Vaapi, s);
            Remote::start(&POLICY, spawn, cfg, Device::Node(&device))
        });
        match r {
            Ok(e) => return Ok(Box::new(e)),
            Err(e) if e.0.contains(isolate::LATE) && off().is_none() => {
                POLICY.give_up(&format!("{device}: {e}"), None);
            }
            Err(e) => {
                if e.0.contains(MOVED) {
                    forget(&device);
                }
                why.push(format!("{device}: {e}"));
            }
        }
    }
    Err(EncodeError(match off() {
        Some(off) => off,
        None if why.is_empty() => format!(
            "no device passed the VA-API probe for {:?} and still has the same driver",
            cfg.codec
        ),
        None => why.join("; "),
    }))
}

/// The helper's side of [`open`]: serves the session the server asks for, on its device.
pub fn helper_main() -> i32 {
    remote::helper::serve_here(|cfg, o| {
        let drv = driver_on(&o.node)?;
        Ok((served(Box::new(drv), cfg)?, o.node.clone()))
    })
}

/// The preflight child's side of [`open`]: opens the session `spec` names on its device
/// and checks it, in-process.
pub fn child_session(spec: &str) -> Result<(), String> {
    let (cfg, device) = hw::parse_spec(Backend::Vaapi, spec)
        .filter(|(_, n)| Path::new(n).is_absolute())
        .ok_or_else(|| format!("bad session {spec:?}"))?;
    let cfg = check::config(&cfg);
    let mut enc = session(Box::new(driver_on(&device)?), &cfg)?;
    let decoder = decoder_on(|| driver_on(&device), cfg.codec)?;
    check::run(enc.as_mut(), &cfg, decoder).map_err(String::from)
}
