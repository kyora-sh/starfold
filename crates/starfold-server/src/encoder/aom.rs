//! libaom (BSD-2-Clause, only with the `libaom` feature, built from source by
//! starfold-aom-sys): AV1 in realtime mode with the screen-content tools (palette, intra
//! block copy), as WebRTC AV1 screen share uses it.
//!
//! A paint-over is sharpened by QP, as with x264: a refinement frame runs at a fixed
//! quantizer and predicts from the last picture named as GOLDEN, with LAST itself off.
//! libaom's real-time path skips a block whose source didn't change only when LAST is a
//! reference, so this is what makes it re-code a still picture.
//!
//! Slots 0 and 7 hold the working picture and the one just left. A switch writes
//! the other slot. LAST always names the working picture so unchanged blocks keep
//! their detail. A partial return can also use GOLDEN, even when it names the slot
//! being overwritten. Slots 1 to 6 keep sharpened screens. An exact return uses
//! its stored screen alone as GOLDEN. A keyframe starts over in slot 0.

mod kept;
mod photo;
use kept::Kept;
pub(crate) use kept::Plan;

use starfold_aom_sys as ffi;

use super::scroll::Scroll;
use super::sharpness::{Parts, Sharpness, UNKNOWN_QP};
use super::{
    av1, AccessUnit, BitstreamFormat, Codec, ColorInfo, EncodeError, EncodeOptions, EncoderConfig,
    FrameView, RateConfig, StreamConfig, VideoEncoder,
};
use std::ffi::CStr;
use std::os::raw::{c_int, c_uint};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_Q: u32 = 63;
const UNCAPPED_KBPS: u32 = 200_000;
/// The rate buffer (ms): its size, its fill at the start, and the fill rate control aims at.
/// A larger one lets frames run above a link that just got thinner for up to its length:
/// at 1000 ms, scroll's key-to-paint p95 after a drop from 2 to 1 Mbit/s was 1060 ms, at
/// 150 ms 582 (x264 544), with the median and the rate unchanged.
const BUF_MS: u32 = 150;
const BUF_INITIAL_MS: u32 = 75;
const BUF_OPTIMAL_MS: u32 = 90;
const SPEED: c_int = 9;
/// The speed of a photo-like key picture, at a finer quantizer (`photo`): about half the time
/// and fewer bytes for the same sharpness there, softer letters on text.
const PHOTO_KEY_SPEED: c_int = 10;
/// The quantizer of the finest passes (H.264 QP 12 and below): on video, the one that
/// settles where x264's paint-over does.
const FINEST_Q: c_int = 4;
const FINEST_QP: u8 = 12;

// Limit the loss of detail on a page coming back under rate control.
const RETURN_MAX_Q: u32 = 50;
/// The coarsest quantizer of the first picture after a still screen, on a fast link. libaom takes
/// most of them for a scene change and codes those at the coarsest there is, too soft to read: it
/// compares each with the pictures before, and passes over a still screen count as no change.
const FIRST_MAX_Q: u32 = 32;
const LAST: usize = 0;
const LAST2: usize = 1;
const GOLDEN: usize = 3;
const ALTREF: usize = 6;

/// The slots that keep stored screens: 1 to `SCREENS`.
pub(crate) const SCREENS: usize = 6;

static STORED_SCREENS: AtomicBool = AtomicBool::new(true);

/// `--stored-screens`: whether new libaom encoders keep earlier pictures.
pub fn set_stored_screens(on: bool) {
    STORED_SCREENS.store(on, Ordering::Relaxed);
}

const FNV_PRIME: u64 = 0x100_0000_01b3;

/// A 64-bit FNV-1a hash of every 4th luma row, never 0: equal for the same screen.
pub(crate) fn screen_hash(p: &FrameView<'_>) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let w = p.width as usize;
    for y in (0..p.height as usize).step_by(4) {
        let row = &p.y[y * p.stride_y..y * p.stride_y + w];
        let (words, rest) = row.as_chunks::<8>();
        for &c in words {
            h = (h ^ u64::from_le_bytes(c)).wrapping_mul(FNV_PRIME);
        }
        for &b in rest {
            h = (h ^ b as u64).wrapping_mul(FNV_PRIME);
        }
    }
    h | 1
}

/// Whether more than half of the macroblocks changed, by the capture's map (nonzero where
/// nothing did); with no map, every one did.
fn most_changed(static_mbs: Option<&[u8]>) -> bool {
    static_mbs.is_none_or(|m| m.iter().filter(|&&s| s == 0).count() * 2 > m.len())
}

/// The same without the blocks that `along` only takes along to sharpen them.
fn mostly_new(static_mbs: Option<&[u8]>, along: Option<&[u8]>) -> bool {
    let (Some(still), Some(along)) = (static_mbs, along) else {
        return most_changed(static_mbs);
    };
    let new = still.iter().zip(along).filter(|&(&s, &a)| s == 0 && a == 0);
    new.count() * 2 > still.len()
}

/// The screens kept in slots 1 to [`SCREENS`]: each one's hash (0 when empty) and when it
/// was last stored or referenced.
#[derive(Default)]
pub(crate) struct Screens {
    slots: [(u64, u64); SCREENS],
    tick: u64,
}

impl Screens {
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    /// The slot that holds the screen hashing to `h`.
    pub(crate) fn find(&self, h: u64) -> Option<usize> {
        (0..SCREENS).find(|&i| self.slots[i].0 == h).map(|i| i + 1)
    }

    /// Where a screen hashing to `h` is stored: its own slot, else an empty one, else the
    /// least recently used.
    pub(crate) fn place(&self, h: u64) -> usize {
        self.find(h).unwrap_or_else(|| {
            1 + (0..SCREENS)
                .min_by_key(|&i| (self.slots[i].0 != 0, self.slots[i].1))
                .unwrap()
        })
    }

    pub(crate) fn store(&mut self, slot: usize, h: u64) {
        self.tick += 1;
        self.slots[slot - 1] = (h, self.tick);
    }

    pub(crate) fn used(&mut self, slot: usize) {
        self.tick += 1;
        self.slots[slot - 1].1 = self.tick;
    }

    #[cfg(test)]
    pub(crate) fn hashes(&self) -> [u64; SCREENS] {
        self.slots.map(|s| s.0)
    }

    /// A stored screen other than `h`'s, for a test of what a wrong match shows.
    #[cfg(test)]
    fn other(&self, h: u64) -> Option<usize> {
        (0..SCREENS)
            .find(|&i| self.slots[i].0 != 0 && self.slots[i].0 != h)
            .map(|i| i + 1)
    }
}

/// What an inter frame does with the stored screens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Screen {
    #[default]
    None,
    /// A refinement that also refreshes this slot.
    Store(usize),
    /// A frame that predicts from this slot alone.
    Back(usize),
}
/// A block of up to 64x64 pixels is coded whole if any of it is. Passes go straight to their QP:
/// the steps in between change next to nothing, because libaom skips what is that close. Every
/// frame deblocks edges all over the picture.
const PARTS: Parts = Parts {
    area: Some(4),
    steps: UNKNOWN_QP,
    whole_at: Some(FINEST_QP as i32),
    first: super::AOM_FIRST_QP as i32,
    ends: false,
};

pub struct Aom {
    // libaom keeps pointers to the configuration it was given, so neither may move.
    ctx: Box<ffi::aom_codec_ctx_t>,
    cfg: Box<ffi::aom_codec_enc_cfg_t>,
    pts: i64,
    duration: u64,
    speed: c_int,
    /// Whether photo-like key pictures get their own speed: not at another `--preset`.
    pub(super) photo_keys: bool,
    /// The target rate and the whole picture's pixels.
    target: (u32, u64),
    roomy: bool,
    /// The last picture was a pass: the screen stood still.
    stood: bool,
    announced: bool,
    fresh: bool,
    capped: bool,
    sharpness: Sharpness,
    /// How sharp each stored screen was.
    stored: [Vec<u8>; SCREENS],
    /// None with `--stored-screens=false`.
    kept: Option<Box<Kept>>,
    scroll: Option<Box<Scroll>>,
    #[cfg(test)]
    hashed: u64,
    #[cfg(test)]
    pub(crate) last_plan: Plan,
    #[cfg(test)]
    pub(super) last_scroll: Option<i16>,
}

unsafe impl Send for Aom {}

/// A pass's H.264 QP as libaom's quantizer: `qp * 63 / 51` from QP 16 up, and four
/// quantizers a step from QP 16's 20 down to [`FINEST_Q`] at QP 12.
pub(crate) fn quantizer(qp: u8) -> c_int {
    let qp = qp.max(FINEST_QP) as c_int;
    if qp >= 16 {
        ((qp * MAX_Q as c_int + 25) / 51).min(MAX_Q as c_int)
    } else {
        FINEST_Q + (qp - FINEST_QP as c_int) * 4
    }
}

/// libaom's quantizer `q` as the lowest H.264 QP whose [`quantizer`] is at least `q`: a pass
/// at any finer QP still sharpens a picture coded at `q`.
pub(crate) fn as_qp(q: c_int) -> i32 {
    (FINEST_QP..=51)
        .find(|&qp| quantizer(qp) >= q)
        .unwrap_or(51) as i32
}

// keep unused names off the refreshed slot so rate control doesn't count every frame
// as golden. on a hold, disabled LAST2 names the new destination for libaom to refresh.
pub(crate) fn references(refine: bool, plan: Plan) -> ffi::aom_svc_ref_frame_config_t {
    let screen = plan.screen;
    let mut c: ffi::aom_svc_ref_frame_config_t = unsafe { std::mem::zeroed() };
    let unused = (0..8)
        .rev()
        .find(|&k| k != plan.refresh && screen != Screen::Store(k))
        .unwrap();
    c.ref_idx = [unused as c_int; 7];
    c.ref_idx[LAST] = plan.current as c_int;
    c.refresh[plan.refresh] = 1;
    if plan.current != plan.refresh {
        c.ref_idx[LAST2] = plan.refresh as c_int;
    }
    match screen {
        Screen::Back(k) if !refine => {
            c.ref_idx[GOLDEN] = k as c_int;
            c.reference[GOLDEN] = 1;
            return c;
        }
        Screen::Store(k) if refine => {
            c.ref_idx[ALTREF] = k as c_int;
            c.refresh[k] = 1;
        }
        _ => {}
    }
    if refine {
        c.ref_idx[GOLDEN] = plan.current as c_int;
        c.reference[GOLDEN] = 1;
    } else {
        c.reference[LAST] = 1;
        if let Some(k) = plan.golden {
            c.ref_idx[GOLDEN] = k as c_int;
            c.reference[GOLDEN] = 1;
        }
    }
    c
}

fn lowest_q(quality: f32) -> u32 {
    (quality.round().max(0.0) as u32).min(MAX_Q)
}

fn apply(cfg: &mut ffi::aom_codec_enc_cfg_t, rate: RateConfig) {
    cfg.rc_target_bitrate = if rate.max_kbps == 0 {
        UNCAPPED_KBPS
    } else {
        rate.max_kbps
    };
    cfg.rc_min_quantizer = lowest_q(rate.quality);
}

/// The lowest main-tier level (seq_level_idx) whose picture size fits: 4.0, 5.0 or 6.0.
fn level(w: u32, h: u32) -> c_int {
    match w as u64 * h as u64 {
        0..=2_228_224 => 8,
        2_228_225..=8_912_896 => 12,
        _ => 16,
    }
}

/// Threads for each of `live` libaom encoders sharing `cpus`, at `pixels` a picture: four up
/// to level 4.0's picture size (1080p), eight above it, at most the CPUs, but never under
/// two per encoder (so two on a 1-CPU host). At speed 9 one thread doesn't hold 1080p30, four don't hold 4K30 where
/// eight do, and eight at 1080p save a millisecond a frame for 1.7% more bytes.
pub fn threads(pixels: u64, cpus: u32, live: u32) -> u32 {
    let budget = if pixels <= 2_228_224 { 4 } else { 8 };
    (budget.min(cpus) / live.max(1)).max(2)
}

impl Aom {
    pub fn new(c: &EncoderConfig) -> Result<Self, EncodeError> {
        if c.codec != Codec::Av1 {
            return Err(EncodeError(format!("libaom can't encode {:?}", c.codec)));
        }
        let speed = super::arm_speed("libaom", &c.preset, SPEED)?;
        ffi::check_layout().map_err(EncodeError)?;
        unsafe {
            let iface = ffi::aom_codec_av1_cx();
            let mut cfg: Box<ffi::aom_codec_enc_cfg_t> = Box::new(std::mem::zeroed());
            let r = ffi::aom_codec_enc_config_default(iface, &mut *cfg, ffi::AOM_USAGE_REALTIME);
            if r != ffi::aom_codec_err_t_AOM_CODEC_OK {
                return Err(EncodeError(format!("libaom default config failed ({r})")));
            }
            cfg.g_w = c.width;
            cfg.g_h = c.height;
            cfg.g_threads = c.threads.max(1);
            cfg.g_timebase = ffi::aom_rational { num: 1, den: 1000 };
            cfg.g_pass = ffi::aom_enc_pass_AOM_RC_ONE_PASS;
            cfg.g_lag_in_frames = 0;
            cfg.rc_end_usage = ffi::aom_rc_mode_AOM_CBR;
            cfg.rc_dropframe_thresh = 0;
            cfg.rc_resize_mode = 0;
            cfg.rc_superres_mode = 0;
            cfg.rc_max_quantizer = MAX_Q;
            cfg.rc_buf_sz = BUF_MS;
            cfg.rc_buf_initial_sz = BUF_INITIAL_MS;
            cfg.rc_buf_optimal_sz = BUF_OPTIMAL_MS;
            cfg.kf_mode = ffi::aom_kf_mode_AOM_KF_DISABLED;
            apply(&mut cfg, c.rate);
            let mut ctx: Box<ffi::aom_codec_ctx_t> = Box::new(std::mem::zeroed());
            let r = ffi::aom_codec_enc_init_ver(&mut *ctx, iface, &*cfg, 0, ffi::STARFOLD_AOM_ABI);
            if r != ffi::aom_codec_err_t_AOM_CODEC_OK {
                return Err(EncodeError(format!("libaom init failed ({r})")));
            }
            let blocks = c.width.div_ceil(16) as usize * c.height.div_ceil(16) as usize;
            let mut enc = Aom {
                ctx,
                cfg,
                pts: -1,
                duration: (1000 / c.fps.max(1)).max(1) as u64,
                speed,
                photo_keys: speed == SPEED,
                target: (0, 0),
                roomy: false,
                stood: false,
                announced: false,
                fresh: true,
                capped: false,
                sharpness: Sharpness::new(
                    c.width.div_ceil(16) as usize,
                    c.height.div_ceil(16) as usize,
                    51,
                    PARTS,
                ),
                stored: Default::default(),
                kept: STORED_SCREENS
                    .load(Ordering::Relaxed)
                    .then(|| Box::new(Kept::new(blocks))),
                scroll: Scroll::enabled(c.width as usize, c.height as usize),
                #[cfg(test)]
                hashed: 0,
                #[cfg(test)]
                last_plan: Plan::default(),
                #[cfg(test)]
                last_scroll: None,
            };
            enc.controls()?;
            Ok(enc)
        }
    }

    fn control(&mut self, id: u32, v: c_int) -> Result<(), EncodeError> {
        let ctx: *mut ffi::aom_codec_ctx_t = &mut *self.ctx;
        let r = unsafe { ffi::aom_codec_control(ctx, id as c_int, v) };
        if r == ffi::aom_codec_err_t_AOM_CODEC_OK {
            Ok(())
        } else {
            Err(self.error(&format!("control {id}")))
        }
    }

    /// The blocks the next pictures leave out (0), or none again. They keep the last picture's
    /// pixels.
    pub(super) fn set_active_map(&mut self, map: Option<&mut [u8]>) -> Result<(), EncodeError> {
        let (rows, cols) = (self.cfg.g_h.div_ceil(16), self.cfg.g_w.div_ceil(16));
        let mut m = ffi::aom_active_map_t {
            active_map: map.map_or(ptr::null_mut(), |m| {
                assert_eq!(m.len(), (rows * cols) as usize);
                m.as_mut_ptr()
            }),
            rows,
            cols,
        };
        let id = ffi::aome_enc_control_id_AOME_SET_ACTIVEMAP as c_int;
        let r = unsafe { ffi::aom_codec_control(&mut *self.ctx, id, &mut m as *mut _) };
        if r == ffi::aom_codec_err_t_AOM_CODEC_OK {
            Ok(())
        } else {
            Err(self.error("active map"))
        }
    }

    #[cfg(test)]
    pub(crate) fn stored_screens(&mut self, on: bool) {
        self.kept = on.then(|| Box::new(Kept::new(self.sharpness.qp.len())));
    }

    #[cfg(test)]
    pub(super) fn scroll_hints(&mut self, on: bool, wrong: bool) {
        self.scroll = if on {
            Scroll::new(self.cfg.g_w as usize, self.cfg.g_h as usize)
        } else {
            None
        };
        if let Some(scroll) = &mut self.scroll {
            scroll.wrong = wrong;
        }
    }

    /// Hints for pictures of another size than the encoder's.
    #[cfg(test)]
    pub(super) fn scroll_hints_sized(&mut self, w: usize, h: usize) {
        self.scroll = Scroll::new(w, h);
    }

    #[cfg(test)]
    pub(crate) fn screens(&self) -> Option<[u64; SCREENS]> {
        self.kept.as_ref().map(|k| k.screens.hashes())
    }

    #[cfg(test)]
    pub(crate) fn hashed(&self) -> u64 {
        self.hashed
    }

    /// Point a return at another picture instead.
    #[cfg(test)]
    pub(crate) fn force_wrong_match(&mut self) {
        self.kept.as_mut().unwrap().wrong_match = true;
    }

    /// libaom rejects a picture with zero duration.
    #[cfg(test)]
    pub(crate) fn replace_duration(&mut self, ms: u64) -> u64 {
        std::mem::replace(&mut self.duration, ms)
    }

    /// Change only the configuration to be restored. libaom rejects a maximum above 63.
    #[cfg(test)]
    pub(super) fn set_restore_max(&mut self, q: u32) {
        self.cfg.rc_max_quantizer = q;
    }

    #[cfg(test)]
    pub(super) fn applied_max(&self) -> u32 {
        // libaom points config.enc at its own copy on initialization.
        unsafe { (*self.ctx.config.enc).rc_max_quantizer }
    }

    /// What the last frame handed to libaom did with the stored screens.
    #[cfg(test)]
    pub(crate) fn last_screen(&self) -> Screen {
        self.last_plan.screen
    }

    fn set_references(&mut self, refine: bool, plan: Plan) -> Result<(), EncodeError> {
        let mut c = references(refine, plan);
        let ctx: *mut ffi::aom_codec_ctx_t = &mut *self.ctx;
        let r = unsafe {
            ffi::aom_codec_control(
                ctx,
                ffi::aome_enc_control_id_AV1E_SET_SVC_REF_FRAME_CONFIG as c_int,
                &mut c as *mut ffi::aom_svc_ref_frame_config_t,
            )
        };
        if r == ffi::aom_codec_err_t_AOM_CODEC_OK {
            Ok(())
        } else {
            Err(self.error("reference config"))
        }
    }

    pub(crate) fn last_quantizer(&mut self) -> Result<c_int, EncodeError> {
        let mut q: c_int = 0;
        let ctx: *mut ffi::aom_codec_ctx_t = &mut *self.ctx;
        let r = unsafe {
            ffi::aom_codec_control(
                ctx,
                ffi::aome_enc_control_id_AOME_GET_LAST_QUANTIZER_64 as c_int,
                &mut q as *mut c_int,
            )
        };
        if r == ffi::aom_codec_err_t_AOM_CODEC_OK {
            Ok(q)
        } else {
            Err(self.error("last quantizer"))
        }
    }

    /// The last frame's three planes as a decoder should see them, without padding.
    #[cfg(test)]
    pub(crate) fn reconstruction(&mut self) -> Result<Vec<u8>, EncodeError> {
        let mut img: ffi::aom_image_t = unsafe { std::mem::zeroed() };
        let ctx: *mut ffi::aom_codec_ctx_t = &mut *self.ctx;
        let r = unsafe {
            ffi::aom_codec_control(
                ctx,
                ffi::aom_com_control_id_AV1_GET_NEW_FRAME_IMAGE as c_int,
                &mut img as *mut ffi::aom_image_t,
            )
        };
        if r != ffi::aom_codec_err_t_AOM_CODEC_OK || img.planes[..3].iter().any(|p| p.is_null()) {
            return Err(self.error("reconstruction"));
        }
        let (w, h) = (self.cfg.g_w as usize, self.cfg.g_h as usize);
        let wide = img.fmt & ffi::AOM_IMG_FMT_HIGHBITDEPTH != 0;
        let mut out = Vec::new();
        for (i, sub) in [1, 2, 2].into_iter().enumerate() {
            for r in 0..h.div_ceil(sub) {
                let row = unsafe { img.planes[i].add(r * img.stride[i] as usize) };
                out.extend((0..w.div_ceil(sub)).map(|c| unsafe {
                    if wide {
                        (row as *const u16).add(c).read_unaligned() as u8
                    } else {
                        *row.add(c)
                    }
                }));
            }
        }
        Ok(out)
    }

    /// Its rate control as applied: target kbit/s, lowest quantizer, frame duration (ms).
    #[cfg(test)]
    pub(super) fn rate_state(&self) -> (u32, u32, u64) {
        (
            self.cfg.rc_target_bitrate,
            self.cfg.rc_min_quantizer,
            self.duration,
        )
    }

    /// Lowers the highest quantizer, so a rate whose lowest one is above it is refused.
    #[cfg(test)]
    pub(super) fn cap_quantizer(&mut self, q: u32) -> Result<(), EncodeError> {
        self.cfg.rc_max_quantizer = q;
        self.cfg.rc_min_quantizer = self.cfg.rc_min_quantizer.min(q);
        self.restore()
    }

    /// The rate buffer it opened with (ms): size, initial fill, optimal fill.
    #[cfg(test)]
    pub(super) fn rate_buffer(&self) -> (u32, u32, u32) {
        (
            self.cfg.rc_buf_sz,
            self.cfg.rc_buf_initial_sz,
            self.cfg.rc_buf_optimal_sz,
        )
    }

    // only a successful restore clears the temporary ceiling.
    fn configure(&mut self, cfg: ffi::aom_codec_enc_cfg_t, what: &str) -> Result<(), EncodeError> {
        let r = unsafe { ffi::aom_codec_enc_config_set(&mut *self.ctx, &cfg) };
        if r != ffi::aom_codec_err_t_AOM_CODEC_OK {
            return Err(self.error(what));
        }
        self.capped = cfg.rc_max_quantizer != self.cfg.rc_max_quantizer;
        Ok(())
    }

    /// Back to the stream's rate control after a refinement's fixed quantizer, which also
    /// turned adaptive quantisation off.
    fn restore(&mut self) -> Result<(), EncodeError> {
        self.configure(*self.cfg, "rate restore after a refinement")?;
        self.control(ffi::aome_enc_control_id_AV1E_SET_AQ_MODE, 3)
    }

    fn controls(&mut self) -> Result<(), EncodeError> {
        use ffi::*;
        let color = ColorInfo::SRGB_BT601_LIMITED;
        let tiles = (self.cfg.g_threads.max(1)).ilog2().min(4) as c_int;
        let (w, h) = (self.cfg.g_w, self.cfg.g_h);
        for (id, v) in [
            (aome_enc_control_id_AOME_SET_CPUUSED, self.speed),
            (
                aome_enc_control_id_AV1E_SET_TUNE_CONTENT,
                aom_tune_content_AOM_CONTENT_SCREEN as c_int,
            ),
            (aome_enc_control_id_AV1E_SET_ENABLE_PALETTE, 1),
            (aome_enc_control_id_AV1E_SET_ENABLE_INTRABC, 1),
            (aome_enc_control_id_AV1E_SET_ROW_MT, 1),
            (aome_enc_control_id_AV1E_SET_TILE_COLUMNS, tiles),
            (aome_enc_control_id_AV1E_SET_AQ_MODE, 3),
            (
                aome_enc_control_id_AV1E_SET_TARGET_SEQ_LEVEL_IDX,
                level(w, h),
            ),
            (
                aome_enc_control_id_AV1E_SET_COLOR_PRIMARIES,
                color.primaries as c_int,
            ),
            (
                aome_enc_control_id_AV1E_SET_TRANSFER_CHARACTERISTICS,
                color.transfer as c_int,
            ),
            (
                aome_enc_control_id_AV1E_SET_MATRIX_COEFFICIENTS,
                color.matrix as c_int,
            ),
            (
                aome_enc_control_id_AV1E_SET_COLOR_RANGE,
                aom_color_range_AOM_CR_STUDIO_RANGE as c_int,
            ),
        ] {
            self.control(id, v)?;
        }
        Ok(())
    }

    fn error(&self, what: &str) -> EncodeError {
        let ctx: *const ffi::aom_codec_ctx_t = &*self.ctx;
        let msg = unsafe {
            let p = ffi::aom_codec_error(ctx);
            if p.is_null() {
                "unknown error".to_string()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        EncodeError(format!("libaom {what}: {msg}"))
    }

    fn collect(&mut self) -> Result<Vec<AccessUnit>, EncodeError> {
        let mut out = Vec::new();
        let mut iter: ffi::aom_codec_iter_t = ptr::null();
        loop {
            let pkt = unsafe { ffi::aom_codec_get_cx_data(&mut *self.ctx, &mut iter) };
            if pkt.is_null() {
                return Ok(out);
            }
            let pkt = unsafe { &*pkt };
            if pkt.kind != ffi::aom_codec_cx_pkt_kind_AOM_CODEC_CX_FRAME_PKT {
                continue;
            }
            let frame = unsafe { pkt.data.frame };
            if frame.buf.is_null() || frame.sz == 0 {
                continue;
            }
            let data =
                unsafe { std::slice::from_raw_parts(frame.buf as *const u8, frame.sz) }.to_vec();
            let keyframe = frame.flags & ffi::AOM_FRAME_IS_KEY != 0;
            let config = if keyframe && !self.announced {
                let codec_string = av1::codec_string(&data).ok_or_else(|| {
                    EncodeError("libaom keyframe without a sequence header".into())
                })?;
                self.announced = true;
                Some(StreamConfig {
                    codec: Codec::Av1,
                    codec_string,
                    coded: (self.cfg.g_w, self.cfg.g_h),
                    display: (self.cfg.g_w, self.cfg.g_h),
                    format: BitstreamFormat::Av1LowOverhead,
                    color: ColorInfo::SRGB_BT601_LIMITED,
                })
            } else {
                None
            };
            out.push(AccessUnit {
                pts_ms: frame.pts,
                keyframe,
                data,
                config,
            });
        }
    }

    fn submit(
        &mut self,
        img: &ffi::aom_image_t,
        flags: ffi::aom_enc_frame_flags_t,
        p: &FrameView<'_>,
        still: Option<&[u8]>,
        search: bool,
    ) -> Result<Vec<AccessUnit>, EncodeError> {
        let (cols, lines) = (
            p.width.div_ceil(16) as usize,
            p.height.div_ceil(16) as usize,
        );
        let rows = self
            .scroll
            .as_mut()
            .and_then(|scroll| scroll.detect(p, still, search))
            .filter(|rows| rows.len() == cols * lines);
        #[cfg(test)]
        {
            self.last_scroll = rows.and_then(|m| m.iter().copied().find(|&dy| dy != 0));
        }
        let control = |ctx: &mut ffi::aom_codec_ctx_t, map: *const ffi::aom_scroll_hints_t| unsafe {
            ffi::aom_codec_control(
                ctx,
                ffi::aome_enc_control_id_AV1E_SET_SCROLL_HINTS as c_int,
                map,
            )
        };
        if let Some(rows) = rows {
            let map = ffi::aom_scroll_hints_t {
                rows: rows.as_ptr(),
                cols: cols as c_int,
                lines: lines as c_int,
            };
            if control(&mut self.ctx, &map) != ffi::aom_codec_err_t_AOM_CODEC_OK {
                return Err(self.error("scroll hints"));
            }
        }
        let r = unsafe {
            ffi::aom_codec_encode(&mut *self.ctx, img, self.pts, self.duration as _, flags)
        };
        let clear = rows.is_some();
        let error = (r != ffi::aom_codec_err_t_AOM_CODEC_OK).then(|| self.error("encode"));
        if clear && control(&mut self.ctx, ptr::null()) != ffi::aom_codec_err_t_AOM_CODEC_OK {
            return Err(self.error("clear scroll hints"));
        }
        if let Some(e) = error {
            return Err(e);
        }
        self.collect()
    }

    fn encode_frame(
        &mut self,
        p: &FrameView<'_>,
        opts: EncodeOptions<'_>,
    ) -> Result<Vec<AccessUnit>, EncodeError> {
        if (p.width, p.height) != (self.cfg.g_w, self.cfg.g_h) {
            return Err(EncodeError(format!(
                "libaom opened at {}x{}, got {}x{}",
                self.cfg.g_w, self.cfg.g_h, p.width, p.height
            )));
        }
        p.check()?;
        let mbs = p.width.div_ceil(16) as usize * p.height.div_ceil(16) as usize;
        if opts.static_mbs.as_ref().is_some_and(|m| m.len() < mbs) {
            return Err(EncodeError(format!(
                "macroblock map has fewer than {mbs} entries"
            )));
        }
        if self.capped {
            self.configure(*self.cfg, "quantizer restore")?;
        }
        let key = opts.force_keyframe || self.fresh;
        let still = opts.static_mbs.as_deref().map(|m| &m[..mbs]);
        let along = opts.along.filter(|a| a.len() >= mbs);
        if let Some(kept) = &mut self.kept {
            kept.update(p, still.filter(|_| !key));
        }
        let refine = opts.refine.filter(|_| !key);
        let fixed = refine.and_then(|r| self.sharpness.pass(r));
        if refine.is_some() && fixed.is_none() {
            return Ok(Vec::new());
        }
        let mut img: ffi::aom_image_t = unsafe { std::mem::zeroed() };
        let wrapped = unsafe {
            ffi::aom_img_wrap(
                &mut img,
                ffi::aom_img_fmt_AOM_IMG_FMT_I420,
                p.width as c_uint,
                p.height as c_uint,
                1,
                p.y.as_ptr() as *mut u8,
            )
        };
        if wrapped.is_null() {
            return Err(EncodeError("aom_img_wrap failed".into()));
        }
        img.planes[0] = p.y.as_ptr() as *mut u8;
        img.planes[1] = p.u.as_ptr() as *mut u8;
        img.planes[2] = p.v.as_ptr() as *mut u8;
        img.stride[0] = p.stride_y as c_int;
        img.stride[1] = p.stride_uv as c_int;
        img.stride[2] = p.stride_uv as c_int;
        img.range = ffi::aom_color_range_AOM_CR_STUDIO_RANGE;
        self.pts = opts.pts_ms.max(self.pts + 1);
        let flags = if opts.force_keyframe || (key && self.kept.is_some()) {
            ffi::AOM_EFLAG_FORCE_KF as ffi::aom_enc_frame_flags_t
        } else {
            0
        };
        let mut plan = Plan::default();
        if !key {
            if let Some(kept) = &mut self.kept {
                let hash = if fixed.is_some() || most_changed(still) {
                    #[cfg(test)]
                    {
                        self.hashed += 1;
                    }
                    screen_hash(p)
                } else {
                    0
                };
                plan = kept.plan(self.pts, hash, fixed.is_some());
            }
            self.set_references(fixed.is_some(), plan)?;
        }
        #[cfg(test)]
        {
            self.last_plan = plan;
        }
        let turned = !key && fixed.is_none() && mostly_new(still, along);
        let first = self.stood && self.roomy && turned;
        let ceiling = if first { FIRST_MAX_Q } else { RETURN_MAX_Q };
        let ceiling = ceiling.max(self.cfg.rc_min_quantizer);
        if (plan.cap || first) && ceiling < self.cfg.rc_max_quantizer {
            let mut cfg = *self.cfg;
            cfg.rc_max_quantizer = ceiling;
            self.configure(cfg, "quantizer ceiling")?;
        } else if let Some(qp) = fixed {
            let q = quantizer(qp as u8);
            if let Err(e) = self.control(ffi::aome_enc_control_id_AV1E_SET_QUANTIZER_ONE_PASS, q) {
                let _ = self.restore();
                return Err(e);
            }
        }
        let search = !key && fixed.is_none() && !matches!(plan.screen, Screen::Back(_));
        let photo = (key && self.photo_keys && photo::can_sharpen(self.target))
            .then(|| photo::key_quantizer(p, self.cfg.rc_min_quantizer))
            .flatten();
        if let Some(q) = photo {
            let mut cfg = *self.cfg;
            cfg.rc_max_quantizer = q;
            cfg.rc_min_quantizer = q;
            self.configure(cfg, "photo key quantizer")?;
            self.control(ffi::aome_enc_control_id_AOME_SET_CPUUSED, PHOTO_KEY_SPEED)?;
        }
        let mut active: Option<Vec<u8>> = match fixed {
            Some(_) => (self.sharpness.held())
                .filter(|held| held.contains(&true))
                .map(|held| held.iter().map(|&h| !h as u8).collect()),
            None => still
                .filter(|_| opts.answer && !key && plan.screen == Screen::None)
                .map(|still| still.iter().map(|&s| (s == 0) as u8).collect()),
        };
        let ready = match &mut active {
            Some(map) => self.set_active_map(Some(map)),
            None => Ok(()),
        };
        let out = ready.and_then(|()| self.submit(&img, flags, p, still.filter(|_| !key), search));
        let cleared = match active {
            Some(_) => self.set_active_map(None),
            None => Ok(()),
        };
        if photo.is_some() {
            self.control(ffi::aome_enc_control_id_AOME_SET_CPUUSED, self.speed)?;
        }
        let q = match out {
            Ok(_) => self.last_quantizer(),
            Err(_) => Ok(0),
        };
        let restored = match fixed {
            Some(_) => self.restore(),
            None if self.capped => self.configure(*self.cfg, "quantizer restore"),
            None => Ok(()),
        };
        let (out, q) = (out?, q?);
        restored?;
        cleared?;
        if out.is_empty() {
            match fixed {
                Some(_) => self.sharpness.missed(),
                None => self.sharpness.took(UNKNOWN_QP, still, along),
            }
            return Ok(out);
        }
        self.fresh = false;
        self.stood = fixed.is_some();
        let whole = out.iter().any(|a| a.keyframe);
        if let Some(kept) = &mut self.kept {
            kept.coded(self.pts, plan, key || whole);
        }
        let bytes: usize = out.iter().map(|a| a.data.len()).sum();
        match fixed {
            Some(qp) if q == quantizer(qp as u8) => self.sharpness.refined(qp, bytes),
            Some(_) => self.sharpness.refined(as_qp(q), bytes),
            // libaom skips the blocks whose source didn't change at whatever quantizer the frame
            // runs, so only a key's says where they are.
            None => {
                self.sharpness.went_out(as_qp(q), whole);
                let qp = if whole { as_qp(q) } else { UNKNOWN_QP };
                self.sharpness.took(qp, still.filter(|_| !whole), along)
            }
        }
        match plan.screen {
            Screen::Store(k) => self.stored[k - 1].clone_from(&self.sharpness.qp),
            Screen::Back(k) if !whole => self.sharpness.back(&self.stored[k - 1]),
            _ => {}
        }
        Ok(out)
    }
}

impl VideoEncoder for Aom {
    fn set_rate(&mut self, rate: RateConfig) -> Result<(), EncodeError> {
        let mut cfg = *self.cfg;
        apply(&mut cfg, rate);
        self.configure(cfg, "rate change")?;
        *self.cfg = cfg;
        self.duration = (1000 / rate.fps.max(1)).max(1) as u64;
        Ok(())
    }

    fn encode(
        &mut self,
        p: &FrameView<'_>,
        opts: EncodeOptions<'_>,
    ) -> Result<Vec<AccessUnit>, EncodeError> {
        let result = self.encode_frame(p, opts);
        if let (Err(_), Some(kept)) = (&result, &mut self.kept) {
            kept.clear();
            self.fresh = true;
        }
        result
    }

    fn refinable(&self, qp: u8) -> bool {
        self.sharpness.refinable(qp)
    }

    fn legible(&self, qp: u8) -> bool {
        self.sharpness.legible(qp)
    }

    fn set_target(&mut self, kbps: u32, pixels: u64) {
        self.target = (kbps, pixels);
    }

    fn set_roomy(&mut self, roomy: bool) {
        self.roomy = roomy;
    }

    fn spends_cap(&self) -> bool {
        true
    }

    fn drain(&mut self) -> Result<Vec<AccessUnit>, EncodeError> {
        let mut out = Vec::new();
        loop {
            let r = unsafe { ffi::aom_codec_encode(&mut *self.ctx, ptr::null(), 0, 0, 0) };
            if r != ffi::aom_codec_err_t_AOM_CODEC_OK {
                return Err(self.error("flush"));
            }
            let more = self.collect()?;
            if more.is_empty() {
                return Ok(out);
            }
            out.extend(more);
        }
    }
}

impl Drop for Aom {
    fn drop(&mut self) {
        unsafe {
            ffi::aom_codec_destroy(&mut *self.ctx);
        }
    }
}
