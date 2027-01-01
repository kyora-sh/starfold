//! The video encoder boundary: a backend turns I420 frames into access units, and
//! callers only see the types here.

#[cfg(feature = "libaom")]
mod aom;
#[cfg(feature = "libaom")]
pub use aom::{set_stored_screens, threads as aom_threads};
#[cfg(x264_kept_refs)]
pub use x264::set_x264_stored_screens;
#[cfg_attr(
    not(any(feature = "libaom", feature = "svt-av1", target_os = "linux", windows)),
    allow(dead_code)
)]
pub(crate) mod av1;
pub mod caps;
mod h264;
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    windows,
    test,
    feature = "kvazaar",
    feature = "x265"
))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod hevc;
#[cfg(any(target_os = "linux", windows))]
mod hw;
pub mod isolate;
#[cfg(feature = "kvazaar")]
mod kvazaar;
#[cfg(any(windows, all(test, target_os = "linux")))]
mod mf;
#[cfg(any(target_os = "linux", windows))]
mod nvenc;
#[cfg(any(all(windows, target_arch = "x86_64"), all(test, target_os = "linux")))]
#[cfg_attr(not(windows), allow(dead_code))]
mod qsv;
#[cfg(any(target_os = "linux", windows))]
mod remote;
#[cfg(any(target_os = "linux", windows))]
pub use remote::{helper::main as helper_main, HELPER_FLAG};
#[cfg(any(feature = "libaom", x264_scroll_hints))]
mod scroll;
#[cfg(any(feature = "libaom", feature = "x264"))]
pub(crate) mod sharpness;
#[cfg(feature = "svt-av1")]
mod svt;
#[cfg(test)]
mod tests;
#[cfg(target_os = "linux")]
mod vaapi;
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub use vaapi::render_nodes_in;
#[cfg(target_os = "macos")]
mod videotoolbox;
#[cfg(feature = "libvpx")]
mod vpx;
#[cfg(feature = "x264")]
mod x264;
#[cfg(feature = "x265")]
mod x265;

/// How sharp libaom gets a picture first: below this a page of text costs it several times the
/// bytes, for sharpness few see.
pub(crate) const AOM_FIRST_QP: u8 = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    H264,
    Hevc,
    Av1,
    #[cfg(feature = "libvpx")]
    Vp8,
    #[cfg(feature = "libvpx")]
    Vp9,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitstreamFormat {
    AnnexB,
    Av1LowOverhead,
    #[cfg(feature = "libvpx")]
    Vpx,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorInfo {
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
    pub full_range: bool,
}

impl ColorInfo {
    /// sRGB content (BT.709 primaries, sRGB transfer) in BT.601 limited range, matching
    /// libyuv ARGBToI420 and the macOS NV12 capture.
    pub const SRGB_BT601_LIMITED: ColorInfo = ColorInfo {
        primaries: 1,
        transfer: 13,
        matrix: 6,
        full_range: false,
    };
}

/// What a decoder needs to know about the stream that follows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamConfig {
    pub codec: Codec,
    /// The WebCodecs codec string, read from the stream's own parameter sets.
    pub codec_string: String,
    pub coded: (u32, u32),
    pub display: (u32, u32),
    pub format: BitstreamFormat,
    pub color: ColorInfo,
}

/// One I420 picture; chroma planes are `width.div_ceil(2)` wide.
pub struct FrameView<'a> {
    pub width: u32,
    pub height: u32,
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub stride_y: usize,
    pub stride_uv: usize,
}

impl FrameView<'_> {
    /// Fails unless every plane holds all its rows at its stride, the last one too, and its
    /// stride and its rows times its stride fit a C int. An encoder that steps its pointer a
    /// stride past each row then never points beyond the plane's end, and one that sizes a
    /// plane as stride times rows in an int gets the plane's size.
    pub fn check(&self) -> Result<(), EncodeError> {
        let bad = || {
            EncodeError(format!(
                "I420 planes don't hold a {}x{} picture",
                self.width, self.height
            ))
        };
        let (w, h) = (self.width as usize, self.height as usize);
        let plane = |len: usize, stride: usize, w: usize, h: usize| {
            let need = h.max(1).checked_mul(stride)?;
            (w > 0 && stride >= w && need <= i32::MAX as usize && len >= need).then_some(())
        };
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        plane(self.y.len(), self.stride_y, w, h)
            .and_then(|_| plane(self.u.len(), self.stride_uv, cw, ch))
            .and_then(|_| plane(self.v.len(), self.stride_uv, cw, ch))
            .ok_or_else(bad)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RateConfig {
    /// x264's CRF; backends without one ignore it.
    pub quality: f32,
    /// Bitrate cap in kbit/s (0 = uncapped).
    pub max_kbps: u32,
    /// Rate buffer in kbit (x264's VBV).
    pub buf_kbit: u32,
    /// Frames per second to budget each frame for: the rate frames actually arrive at.
    pub fps: u32,
}

impl RateConfig {
    /// A buffer of ~1.25 frames at `max_kbps`.
    pub fn new(quality: f32, max_kbps: u32, fps: u32) -> Self {
        RateConfig {
            quality,
            max_kbps,
            buf_kbit: max_kbps / fps.max(1) * 5 / 4,
            fps,
        }
    }
}

/// One pass of the paint-over after motion, for a backend that sharpens by QP.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Refine {
    /// The QP this pass aims for.
    pub qp: u8,
    /// What the frame may cost (None: uncapped).
    pub max_bytes: Option<usize>,
}

#[derive(Default)]
pub struct EncodeOptions<'a> {
    pub pts_ms: i64,
    pub force_keyframe: bool,
    /// One byte per macroblock (row-major, `width.div_ceil(16)` per row), nonzero where
    /// nothing changed since the last frame.
    pub static_mbs: Option<&'a mut [u8]>,
    /// Nonzero on blocks that `static_mbs` doesn't mark although nothing changed there: the
    /// frame takes them along to sharpen them.
    pub along: Option<&'a [u8]>,
    /// Only with `Backend::refines_by_qp`; no frame comes out if nothing is coarser.
    pub refine: Option<Refine>,
    /// What input just changed: blocks `static_mbs` marks can wait for a pass, however coarse.
    pub answer: bool,
}

pub struct AccessUnit {
    pub pts_ms: i64,
    /// An IDR with its parameter sets: decodable on its own.
    pub keyframe: bool,
    pub data: Vec<u8>,
    /// Set on the first unit and whenever the stream's parameters change.
    pub config: Option<StreamConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodeError(pub String);

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<EncodeError> for String {
    fn from(e: EncodeError) -> String {
        e.0
    }
}

pub trait VideoEncoder: Send {
    fn set_rate(&mut self, rate: RateConfig) -> Result<(), EncodeError>;
    /// Zero units for a skipped frame; delayed output carries its own frame's pts.
    fn encode(
        &mut self,
        frame: &FrameView<'_>,
        opts: EncodeOptions<'_>,
    ) -> Result<Vec<AccessUnit>, EncodeError>;
    fn drain(&mut self) -> Result<Vec<AccessUnit>, EncodeError>;
    /// Whether a pass at `qp` would still sharpen something.
    fn refinable(&self, _qp: u8) -> bool {
        false
    }
    /// Whether part of the picture is still coarser than `qp`, from an encoder that knows it of
    /// every block, codes only those again and ends a pass at its bytes.
    fn coarse(&self, _qp: u8) -> Option<bool> {
        None
    }
    /// Whether nearly all of the picture is at `qp` or finer; false from an encoder that can't
    /// tell.
    fn legible(&self, _qp: u8) -> bool {
        false
    }
    /// The target rate in kbit/s (0 = uncapped) and the pixels of the whole picture, of which
    /// this stream may be one stripe. The rate set for a keyframe is raised and hides it.
    fn set_target(&mut self, _kbps: u32, _pixels: u64) {}
    /// Whether the viewers' links take a larger picture without much delay.
    fn set_roomy(&mut self, _roomy: bool) {}
    /// Runs at its cap whatever the picture (constant bitrate, padded): seen on Quick Sync
    /// and on Intel's VA-API driver. Such an encoder gets exactly its area share of the
    /// budget, not the headroom one that stays under its cap gets.
    fn holds_cap(&self) -> bool {
        false
    }
    /// Mostly spends its cap on a picture that moves: libaom's constant bitrate. What it gets above
    /// the target shows whether the link takes more. Once the target is down to 2000 kbit/s the link
    /// counts as full, and a stripe with such an encoder gets its area share of the target at most,
    /// also where the picture sharpens on the way. The keyframe a viewer waits for gets more.
    fn spends_cap(&self) -> bool {
        false
    }
}

#[cfg(not(any(feature = "x264", feature = "libaom")))]
compile_error!(
    "starfold needs a software encoder: the `libaom` (default, AV1) or `x264` (H.264) feature"
);

#[cfg(all(
    feature = "x264",
    not(any(target_arch = "x86_64", target_arch = "aarch64"))
))]
compile_error!(
    "the `x264` feature builds for x86_64 and aarch64 only: on others, the system's x264 may \
     read past the end of a frame plane (its MIPS MSA and PowerPC AltiVec input copies do)"
);

/// Level 5.2's frame size: VideoToolbox's limit for one picture.
const MAX_MBS: usize = 36864;

/// The software encoder the base cohort falls back to: x264 for H.264 where it is built,
/// else libaom for AV1.
#[cfg(feature = "x264")]
pub const SOFTWARE: Backend = Backend::X264;
#[cfg(not(feature = "x264"))]
pub const SOFTWARE: Backend = Backend::Libaom;
/// The codec [`SOFTWARE`] encodes.
#[cfg(feature = "x264")]
pub const SOFTWARE_CODEC: Codec = Codec::H264;
#[cfg(not(feature = "x264"))]
pub const SOFTWARE_CODEC: Codec = Codec::Av1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    /// The tests' stand-in for a software H.264 encoder.
    #[cfg(test)]
    #[serde(rename = "fake-h264")]
    FakeH264,
    /// The tests' stand-in for libaom in a build without it.
    #[cfg(test)]
    #[serde(rename = "fake-av1")]
    FakeAv1,
    #[cfg(feature = "x264")]
    X264,
    #[cfg(feature = "libvpx")]
    Libvpx,
    #[cfg(feature = "libaom")]
    Libaom,
    #[cfg(feature = "svt-av1")]
    SvtAv1,
    #[cfg(feature = "kvazaar")]
    Kvazaar,
    #[cfg(feature = "x265")]
    X265,
    VideoToolbox,
    Vaapi,
    Nvenc,
    MediaFoundation,
    Qsv,
}

impl Backend {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "openh264" => Err(
                "OpenH264 is gone from starfold: `--encoder libaom` (AV1) is the default \
                 build's software encoder, and `--encoder x264` (H.264) needs an optional \
                 build: the starfold-x264 release or `--features x264`"
                    .into(),
            ),
            #[cfg(feature = "libaom")]
            "libaom" => Ok(Backend::Libaom),
            #[cfg(not(feature = "libaom"))]
            "libaom" => Err("this build has no libaom (build with `--features libaom`)".into()),
            #[cfg(feature = "x264")]
            "x264" => Ok(Backend::X264),
            #[cfg(not(feature = "x264"))]
            "x264" => Err("this build has no x264 (build with `--features x264`)".into()),
            #[cfg(target_os = "macos")]
            "videotoolbox" => Ok(Backend::VideoToolbox),
            #[cfg(not(target_os = "macos"))]
            "videotoolbox" => Err("videotoolbox is macOS-only".into()),
            #[cfg(target_os = "linux")]
            "vaapi" => Ok(Backend::Vaapi),
            #[cfg(not(target_os = "linux"))]
            "vaapi" => Err("vaapi is Linux-only".into()),
            #[cfg(any(target_os = "linux", windows))]
            "nvenc" => Ok(Backend::Nvenc),
            #[cfg(not(any(target_os = "linux", windows)))]
            "nvenc" => Err("nvenc is Linux and Windows only".into()),
            #[cfg(windows)]
            "mediafoundation" => Ok(Backend::MediaFoundation),
            #[cfg(not(windows))]
            "mediafoundation" => Err("mediafoundation is Windows-only".into()),
            #[cfg(all(windows, target_arch = "x86_64"))]
            "qsv" => Ok(Backend::Qsv),
            #[cfg(not(all(windows, target_arch = "x86_64")))]
            "qsv" => Err("qsv is Windows-only (64-bit)".into()),
            _ => Err(format!(
                "unknown encoder {s:?} (auto, {})",
                [
                    crate::build_facts::encoder_names(),
                    crate::build_facts::hardware_encoders()
                ]
                .concat()
                .join(", ")
            )),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            #[cfg(test)]
            Backend::FakeH264 => "fake-h264",
            #[cfg(test)]
            Backend::FakeAv1 => "fake-av1",
            #[cfg(feature = "x264")]
            Backend::X264 => "x264",
            #[cfg(feature = "libvpx")]
            Backend::Libvpx => "libvpx",
            #[cfg(feature = "libaom")]
            Backend::Libaom => "libaom",
            #[cfg(feature = "svt-av1")]
            Backend::SvtAv1 => "svt-av1",
            #[cfg(feature = "kvazaar")]
            Backend::Kvazaar => "kvazaar",
            #[cfg(feature = "x265")]
            Backend::X265 => "x265",
            Backend::VideoToolbox => "videotoolbox",
            Backend::Vaapi => "vaapi",
            Backend::Nvenc => "nvenc",
            Backend::MediaFoundation => "mediafoundation",
            Backend::Qsv => "qsv",
        }
    }

    /// Whether this build has an encoder for `codec` on this backend.
    pub fn implements(self, codec: Codec) -> bool {
        match self {
            #[cfg(test)]
            Backend::FakeH264 => codec == Codec::H264,
            #[cfg(test)]
            Backend::FakeAv1 => codec == Codec::Av1,
            #[cfg(feature = "x264")]
            Backend::X264 => codec == Codec::H264,
            #[cfg(feature = "libvpx")]
            Backend::Libvpx => matches!(codec, Codec::Vp8 | Codec::Vp9),
            #[cfg(feature = "libaom")]
            Backend::Libaom => codec == Codec::Av1,
            #[cfg(feature = "svt-av1")]
            Backend::SvtAv1 => codec == Codec::Av1,
            #[cfg(feature = "kvazaar")]
            Backend::Kvazaar => codec == Codec::Hevc,
            #[cfg(feature = "x265")]
            Backend::X265 => codec == Codec::Hevc,
            Backend::VideoToolbox => {
                cfg!(target_os = "macos") && matches!(codec, Codec::H264 | Codec::Hevc)
            }
            Backend::Vaapi => {
                cfg!(target_os = "linux") && matches!(codec, Codec::H264 | Codec::Hevc | Codec::Av1)
            }
            Backend::Nvenc => {
                cfg!(any(target_os = "linux", windows))
                    && matches!(codec, Codec::H264 | Codec::Hevc | Codec::Av1)
            }
            Backend::MediaFoundation => {
                cfg!(windows) && matches!(codec, Codec::H264 | Codec::Hevc | Codec::Av1)
            }
            Backend::Qsv => {
                cfg!(all(windows, target_arch = "x86_64"))
                    && matches!(codec, Codec::H264 | Codec::Hevc)
            }
        }
    }

    /// The most 16x16 macroblocks one encoder takes, if it has a limit.
    pub fn max_mbs(self) -> Option<usize> {
        match self {
            #[cfg(test)]
            Backend::FakeH264 => Some(MAX_MBS),
            #[cfg(test)]
            Backend::FakeAv1 => None,
            #[cfg(feature = "x264")]
            Backend::X264 => None,
            #[cfg(feature = "libvpx")]
            Backend::Libvpx => None,
            #[cfg(feature = "libaom")]
            Backend::Libaom => None,
            #[cfg(feature = "svt-av1")]
            Backend::SvtAv1 => None,
            #[cfg(feature = "kvazaar")]
            Backend::Kvazaar => None,
            #[cfg(feature = "x265")]
            Backend::X265 => None,
            // H.264 level 5.2's frame size; HEVC level 5.1's is about the same.
            Backend::VideoToolbox => Some(MAX_MBS),
            Backend::Vaapi | Backend::Nvenc | Backend::MediaFoundation | Backend::Qsv => None,
        }
    }

    /// The smallest width and height one encoder takes.
    pub fn min_side(self) -> u32 {
        match self {
            #[cfg(test)]
            Backend::FakeH264 | Backend::FakeAv1 => 16,
            #[cfg(feature = "x264")]
            Backend::X264 => 2,
            #[cfg(feature = "libvpx")]
            Backend::Libvpx => 16,
            #[cfg(feature = "libaom")]
            Backend::Libaom => 16,
            #[cfg(feature = "svt-av1")]
            Backend::SvtAv1 => 64,
            #[cfg(feature = "kvazaar")]
            Backend::Kvazaar => 64,
            #[cfg(feature = "x265")]
            Backend::X265 => 64,
            Backend::VideoToolbox => 64,
            Backend::Vaapi => 128,
            Backend::Nvenc => 160,
            Backend::MediaFoundation => 128,
            Backend::Qsv => 128,
        }
    }

    /// Not proven enough on real hardware: `--encoder auto` leaves it out, only a pinned
    /// `--encoder` uses it. VA-API has run on one AMD GPU (#55, #57) and two Intel ones (#65,
    /// #70), one of which it made reset (#60). Quick Sync has run on an Intel GPU, but not
    /// since its rate changes were fixed (#63). NVENC and Media Foundation have never run on a
    /// device.
    pub fn experimental(self) -> bool {
        matches!(
            self,
            Backend::Vaapi | Backend::Nvenc | Backend::MediaFoundation | Backend::Qsv
        )
    }

    /// Codes with as many threads as `EncoderConfig::threads` says; a hardware encoder takes
    /// no thread count.
    pub fn takes_threads(self) -> bool {
        !matches!(
            self,
            Backend::VideoToolbox
                | Backend::Vaapi
                | Backend::Nvenc
                | Backend::MediaFoundation
                | Backend::Qsv
        )
    }

    /// Sharpens a paint-over with `EncodeOptions::refine`, not `RateConfig::quality`.
    pub fn refines_by_qp(self) -> bool {
        match self {
            #[cfg(test)]
            Backend::FakeH264 | Backend::FakeAv1 => true,
            #[cfg(feature = "x264")]
            Backend::X264 => true,
            #[cfg(feature = "libaom")]
            Backend::Libaom => true,
            _ => false,
        }
    }

    pub fn fits(self, width: u32, height: u32) -> bool {
        let mbs = width.div_ceil(16) as usize * height.div_ceil(16) as usize;
        self.max_mbs().is_none_or(|m| mbs <= m)
    }
}

/// `--encoder`: `auto` streams each codec from its eligible hardware encoder (the base
/// cohort from [`SOFTWARE`] where there is no H.264 one); a backend name pins the base one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selection {
    Auto,
    Pinned(Backend),
    /// A bench arm: this encoder, with the base cohort beside it.
    #[cfg(feature = "sw-arm")]
    Arm(&'static str, Backend, Codec),
}

/// A bench arm's speed from `--preset`: a number, or `default` for an empty preset and
/// for x264's preset name, which the server passes when none is given.
#[cfg(any(feature = "libvpx", feature = "libaom", feature = "svt-av1"))]
fn arm_speed(arm: &str, preset: &str, default: i32) -> Result<std::os::raw::c_int, EncodeError> {
    match preset {
        "" | "ultrafast" => Ok(default),
        p => p
            .parse()
            .map_err(|_| EncodeError(format!("{arm} speed {p:?} is not a number"))),
    }
}

/// The `--encoder` names of this build's bench arms.
#[cfg(feature = "sw-arm")]
pub const ARMS: &[(&str, Backend, Codec)] = &[
    #[cfg(feature = "libvpx")]
    ("libvpx-vp8", Backend::Libvpx, Codec::Vp8),
    #[cfg(feature = "libvpx")]
    ("libvpx-vp9", Backend::Libvpx, Codec::Vp9),
    #[cfg(feature = "svt-av1")]
    ("svt-av1", Backend::SvtAv1, Codec::Av1),
    #[cfg(feature = "kvazaar")]
    ("kvazaar", Backend::Kvazaar, Codec::Hevc),
    #[cfg(feature = "x265")]
    ("x265", Backend::X265, Codec::Hevc),
];

impl Selection {
    pub fn parse(s: &str) -> Result<Self, String> {
        #[cfg(feature = "sw-arm")]
        if let Some(&(name, backend, codec)) = ARMS.iter().find(|a| a.0 == s) {
            return Ok(Selection::Arm(name, backend, codec));
        }
        match s {
            "auto" => Ok(Selection::Auto),
            _ => Backend::parse(s).map(Selection::Pinned),
        }
    }

    pub fn is_arm(self) -> bool {
        !matches!(self, Selection::Auto | Selection::Pinned(_))
    }

    pub fn name(self) -> &'static str {
        match self {
            Selection::Auto => "auto",
            Selection::Pinned(b) => b.name(),
            #[cfg(feature = "sw-arm")]
            Selection::Arm(name, ..) => name,
        }
    }

    /// The encoder `--preset` is given for: the pinned one or the bench arm, and under
    /// `auto` [`SOFTWARE`]. Every other encoder opens with [`DEFAULT_PRESET`].
    pub fn preset_backend(self) -> Backend {
        match self {
            Selection::Auto => SOFTWARE,
            Selection::Pinned(b) => b,
            #[cfg(feature = "sw-arm")]
            Selection::Arm(_, b, _) => b,
        }
    }
}

/// The preset every encoder takes as its own default: x264's name for its fastest preset,
/// which the bench arms read as "no preset given".
pub const DEFAULT_PRESET: &str = "ultrafast";

#[derive(Clone, Debug)]
pub struct EncoderConfig {
    pub backend: Backend,
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub threads: u32,
    pub rate: RateConfig,
    /// The lowest QP of an encoder whose bitrate mode otherwise spends the whole cap.
    pub best_quality: f32,
    /// x264's preset; a bench arm's preset or speed.
    pub preset: String,
}

/// The backends turned off for this process, and why, as they stand now: those that run in
/// helpers after a give-up, with the helpers that haven't exited yet.
pub fn turned_off() -> Vec<(Backend, String)> {
    let all: &[(Backend, Option<String>)] = &[
        #[cfg(target_os = "linux")]
        (Backend::Vaapi, vaapi::off()),
        #[cfg(any(target_os = "linux", windows))]
        (Backend::Nvenc, nvenc::off()),
        #[cfg(windows)]
        (Backend::MediaFoundation, mf::off()),
        #[cfg(all(windows, target_arch = "x86_64"))]
        (Backend::Qsv, qsv::off()),
    ];
    let off = all.iter().filter_map(|(b, why)| Some((*b, why.clone()?)));
    off.collect()
}

/// `/stats`' `encoder` object with `off`'s reasons as they stand now: each backend in it is
/// listed under `off` and no longer under `chosen` (a codec no stream used keeps its offer
/// there otherwise), and its `failed` entries give that reason rather than the one recorded
/// when the stream fell back.
pub fn with_live(encoder: &serde_json::Value, off: &[(Backend, String)]) -> serde_json::Value {
    let mut e = encoder.clone();
    let Some(obj) = e.as_object_mut() else {
        return e;
    };
    let is_off = |v: &serde_json::Value| {
        off.iter()
            .any(|(b, _)| v.get("backend") == Some(&serde_json::json!(b)))
    };
    if let Some(chosen) = obj.get_mut("chosen").and_then(|c| c.as_array_mut()) {
        chosen.retain(|c| !is_off(c));
    }
    if let Some(failed) = obj.get_mut("failed").and_then(|f| f.as_array_mut()) {
        for f in failed {
            let backend = f.get("backend").and_then(|b| b.as_str()).map(str::to_owned);
            if let Some((_, why)) = off
                .iter()
                .find(|(b, _)| Some(b.name()) == backend.as_deref())
            {
                f["reason"] = serde_json::Value::from(why.as_str());
            }
        }
    }
    let list: Vec<serde_json::Value> = off
        .iter()
        .map(|(b, why)| serde_json::json!({"backend": b, "reason": why}))
        .collect();
    obj.insert("off".into(), serde_json::Value::Array(list));
    e
}

/// Opens `cfg.backend`. Sizes it can't code (odd, or below its minimum) are coded
/// larger, the last column and row repeated, and report the real size as `display`.
pub fn open(cfg: &EncoderConfig) -> Result<Box<dyn VideoEncoder>, EncodeError> {
    if !cfg.backend.implements(cfg.codec) {
        return Err(EncodeError(format!(
            "this build has no {} {:?} encoder",
            cfg.backend.name(),
            cfg.codec
        )));
    }
    if cfg.width == 0 || cfg.height == 0 {
        return Err(EncodeError(format!(
            "can't encode a {}x{} picture",
            cfg.width, cfg.height
        )));
    }
    if !cfg.backend.fits(cfg.width, cfg.height) {
        return Err(EncodeError(format!(
            "{} encodes at most {} macroblocks per picture, {}x{} has {} (use more --stripes)",
            cfg.backend.name(),
            cfg.backend.max_mbs().unwrap_or(0),
            cfg.width,
            cfg.height,
            cfg.width.div_ceil(16) * cfg.height.div_ceil(16)
        )));
    }
    let side = |v: u32| (v.max(cfg.backend.min_side()) + 1) & !1;
    let coded = EncoderConfig {
        width: side(cfg.width),
        height: side(cfg.height),
        ..cfg.clone()
    };
    let inner: Box<dyn VideoEncoder> = match cfg.backend {
        #[cfg(feature = "x264")]
        Backend::X264 => Box::new(x264::X264::new(&coded)?),
        #[cfg(feature = "libvpx")]
        Backend::Libvpx => Box::new(vpx::Vpx::new(&coded)?),
        #[cfg(feature = "libaom")]
        Backend::Libaom => Box::new(aom::Aom::new(&coded)?),
        #[cfg(feature = "svt-av1")]
        Backend::SvtAv1 => Box::new(svt::Svt::new(&coded)?),
        #[cfg(feature = "kvazaar")]
        Backend::Kvazaar => Box::new(kvazaar::Kvazaar::new(&coded)?),
        #[cfg(feature = "x265")]
        Backend::X265 => Box::new(x265::X265::new(&coded)?),
        #[cfg(target_os = "macos")]
        Backend::VideoToolbox => Box::new(videotoolbox::VideoToolbox::new(&coded)?),
        #[cfg(target_os = "linux")]
        Backend::Vaapi => vaapi::open(&coded)?,
        #[cfg(any(target_os = "linux", windows))]
        Backend::Nvenc => nvenc::open(&coded)?,
        #[cfg(windows)]
        Backend::MediaFoundation => mf::open(&coded)?,
        #[cfg(all(windows, target_arch = "x86_64"))]
        Backend::Qsv => qsv::open(&coded)?,
        b => return Err(EncodeError(format!("no {} encoder", b.name()))),
    };
    if (coded.width, coded.height) == (cfg.width, cfg.height) {
        return Ok(inner);
    }
    Ok(Box::new(Pad {
        inner,
        display: (cfg.width, cfg.height),
        coded: (coded.width, coded.height),
        planes: Default::default(),
    }))
}

/// Copies each picture into the coded size, repeating the last column and row.
struct Pad {
    inner: Box<dyn VideoEncoder>,
    display: (u32, u32),
    coded: (u32, u32),
    planes: [Vec<u8>; 3],
}

fn pad_plane(
    dst: &mut Vec<u8>,
    src: &[u8],
    stride: usize,
    w: usize,
    h: usize,
    pw: usize,
    ph: usize,
) {
    dst.resize(pw * ph, 0);
    for r in 0..ph {
        let s = &src[r.min(h - 1) * stride..][..w];
        let d = &mut dst[r * pw..][..pw];
        d[..w].copy_from_slice(s);
        d[w..].fill(s[w - 1]);
    }
}

impl Pad {
    fn fix(&self, mut aus: Vec<AccessUnit>) -> Vec<AccessUnit> {
        for au in &mut aus {
            if let Some(c) = &mut au.config {
                c.display = self.display;
            }
        }
        aus
    }
}

impl VideoEncoder for Pad {
    fn set_rate(&mut self, rate: RateConfig) -> Result<(), EncodeError> {
        self.inner.set_rate(rate)
    }

    fn encode(
        &mut self,
        f: &FrameView<'_>,
        opts: EncodeOptions<'_>,
    ) -> Result<Vec<AccessUnit>, EncodeError> {
        if (f.width, f.height) != self.display {
            return Err(EncodeError(format!(
                "encoder opened at {}x{}, got {}x{}",
                self.display.0, self.display.1, f.width, f.height
            )));
        }
        f.check()?;
        let (w, h) = (f.width as usize, f.height as usize);
        let (pw, ph) = (self.coded.0 as usize, self.coded.1 as usize);
        let [y, u, v] = &mut self.planes;
        pad_plane(y, f.y, f.stride_y, w, h, pw, ph);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        pad_plane(u, f.u, f.stride_uv, cw, ch, pw / 2, ph / 2);
        pad_plane(v, f.v, f.stride_uv, cw, ch, pw / 2, ph / 2);
        let padded = FrameView {
            width: self.coded.0,
            height: self.coded.1,
            y,
            u,
            v,
            stride_y: pw,
            stride_uv: pw / 2,
        };
        let aus = self.inner.encode(&padded, opts)?;
        Ok(self.fix(aus))
    }

    fn drain(&mut self) -> Result<Vec<AccessUnit>, EncodeError> {
        let aus = self.inner.drain()?;
        Ok(self.fix(aus))
    }

    fn refinable(&self, qp: u8) -> bool {
        self.inner.refinable(qp)
    }

    fn coarse(&self, qp: u8) -> Option<bool> {
        self.inner.coarse(qp)
    }

    fn legible(&self, qp: u8) -> bool {
        self.inner.legible(qp)
    }

    fn set_target(&mut self, kbps: u32, pixels: u64) {
        self.inner.set_target(kbps, pixels)
    }

    fn set_roomy(&mut self, roomy: bool) {
        self.inner.set_roomy(roomy)
    }

    fn holds_cap(&self) -> bool {
        self.inner.holds_cap()
    }

    fn spends_cap(&self) -> bool {
        self.inner.spends_cap()
    }
}
