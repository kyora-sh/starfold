//! libx264 (GPL-2.0-or-later, the default `x264` feature) tuned for low-latency desktop streaming.

#![allow(
    non_camel_case_types,
    non_upper_case_globals,
    non_snake_case,
    dead_code
)]
pub(super) mod ffi {
    include!(concat!(env!("OUT_DIR"), "/x264.rs"));
}

use super::h264::ParamSets;
#[cfg(x264_kept_refs)]
mod kept;
#[cfg(x264_kept_refs)]
pub use kept::set_x264_stored_screens;

#[cfg(x264_scroll_hints)]
use super::scroll::Scroll;
use super::sharpness::{Parts, Sharpness, UNKNOWN_QP};
use super::{
    AccessUnit, ColorInfo, EncodeError, EncodeOptions, EncoderConfig, FrameView, RateConfig,
    VideoEncoder,
};
use std::ffi::CString;
use std::ptr;

/// How far a pass may raise the VBV rate. x264 keeps a frame within what the buffer holds
/// less a share of one frame's refill, so a refill far above what the buffer holds now leaves
/// the pass no room at all.
const REFINE_VBV_WIDEN: i32 = 4;
/// A pass's CRF-max over its CRF of 0. x264's row control then raises no row past CRF's own
/// estimate plus this (`qp_absolute_max`, the cap), letting the buffer underflow instead; its
/// row re-encode can still bump a row to `prev_row_qp + 1` from below the cap. Every row's
/// QP therefore stays at or below max(forced QP, cap + 1).
const REFINE_CRF_MAX: f32 = 0.1;
/// x264's `f_crf_avg` for a pass is its rows' average QP less CRF's estimate. At least this
/// means the forced QP is at least CRF's estimate plus this (no average can exceed
/// max(forced QP, cap + 1)), so cap + 1 is below the forced QP and no row went above it. Rows
/// may still sit below it (sliced threads can lower one before slice 0 has set its first row's
/// QP), so the QP is an upper bound, not an exact one.
const REFINE_HELD: f64 = 1.5;
/// The fewest QP steps a pass goes down. In our recordings 3 took longer on a thin link, and 6
/// ended slightly softer.
const PASS_STEPS: i32 = 4;
/// Under CAVLC without High profile x264 re-codes a block at QP + 1 when a level overflows the
/// escape code (`encoder.c` "CAVLC level code overflow"), outside rate control. No 8-bit level
/// reaches the overflow at QP 10 or above, luma and chroma alike; this keeps a margin.
const CAVLC_SAFE_QP: i32 = 12;

pub struct X264 {
    h: *mut ffi::x264_t,
    param: ffi::x264_param_t,
    pic: ffi::x264_picture_t,
    params: ParamSets,
    pts: i64,
    width: u32,
    height: u32,
    pub(super) sharpness: Sharpness,
    /// The maps of the last two pictures that had one, the newest first. With sliced threads
    /// x264 still reads a picture's map while it deblocks, after `x264_encoder_encode` has
    /// returned. It waits for that in the next call and when it closes.
    maps: [Vec<u8>; 2],
    #[cfg(x264_scroll_hints)]
    scroll: Option<Box<Scroll>>,
    #[cfg(all(test, x264_scroll_hints))]
    pub(super) last_scroll: Option<i16>,
    #[cfg(x264_kept_refs)]
    kept: Option<Box<kept::Kept>>,
    /// The last picture as decoders should see it, until the next one.
    #[cfg(all(test, x264_kept_refs))]
    pub(super) coded: Option<ffi::x264_image_t>,
    /// Nothing encoded yet: the next frame is an IDR whether asked for or not.
    fresh: bool,
    /// The chroma QP offset x264 applies, when it writes CAVLC: a pass then counts only at a QP
    /// where neither luma nor chroma can overflow.
    cavlc_chroma_offset: Option<i32>,
    /// A pass's CRF-max is still in force: the next reconfig sets CRF-max to the CRF, which
    /// x264 takes as none at all (setting it to 0 leaves the pass's). That needs a CRF above 0;
    /// a capped stream that may run at CRF 0 never refines by QP (`video::qp_refinement`).
    clear_crf_max: bool,
}

unsafe impl Send for X264 {}

/// The QP each of a picture's `mbs` macroblocks was coded at, where x264 has starfold's patches
/// and keeps track of it.
fn coded_qps(_pic: &ffi::x264_picture_t, _mbs: usize) -> Option<&[u8]> {
    #[cfg(x264_coded_qp)]
    if !_pic.mb_qp.is_null() {
        // Valid until the next call into x264.
        return Some(unsafe { std::slice::from_raw_parts(_pic.mb_qp, _mbs) });
    }
    None
}

/// The streams compared with stock x264's, which has no true QP.
#[cfg(x264_true_qp)]
fn like_stock() -> bool {
    cfg!(test) && std::env::var_os("STARFOLD_X264_STREAMS").is_some()
}

impl X264 {
    pub fn new(cfg: &EncoderConfig) -> Result<Self, EncodeError> {
        #[cfg(x264_kept_refs)]
        let stored = kept::enabled();
        #[cfg(not(x264_kept_refs))]
        let stored = false;
        Self::open(cfg, stored)
    }

    pub(super) fn open(cfg: &EncoderConfig, stored: bool) -> Result<Self, EncodeError> {
        unsafe {
            let mut param: ffi::x264_param_t = std::mem::zeroed();
            let preset = CString::new(cfg.preset.as_str()).unwrap();
            let tune = c"zerolatency";
            if ffi::x264_param_default_preset(&mut param, preset.as_ptr(), tune.as_ptr()) < 0 {
                return Err(EncodeError(format!("bad x264 preset {}", cfg.preset)));
            }
            param.i_width = cfg.width as i32;
            param.i_height = cfg.height as i32;
            param.i_csp = ffi::X264_CSP_I420 as i32;
            param.i_fps_num = cfg.fps;
            param.i_fps_den = 1;
            param.i_timebase_num = 1;
            param.i_timebase_den = 1000;
            // VFR input costs a frame of encoder delay (duration estimation).
            param.b_vfr_input = 0;
            param.i_threads = cfg.threads as i32;
            param.b_sliced_threads = (cfg.threads > 1) as i32;
            param.i_slice_count = cfg.threads as i32;
            param.i_keyint_max = ffi::X264_KEYINT_MAX_INFINITE as i32;
            param.i_keyint_min = 1;
            param.i_scenecut_threshold = 0;
            param.b_intra_refresh = 0;
            param.i_bframe = 0;
            param.b_annexb = 1;
            param.b_repeat_headers = 1;
            param.b_aud = 0;
            param.i_log_level =
                if crate::compat::env("STARFOLD_X264_INFO").as_deref() == Some("debug") {
                    // Per-frame QP, macroblock types and size.
                    ffi::X264_LOG_DEBUG
                } else if crate::compat::is_set("STARFOLD_X264_INFO") {
                    ffi::X264_LOG_INFO
                } else {
                    ffi::X264_LOG_WARNING
                } as i32;
            param.rc.i_rc_method = ffi::X264_RC_CRF as i32;
            param.rc.f_rf_constant = cfg.rate.quality;
            param.rc.i_lookahead = 0;
            // ultrafast's diamond search only follows motion of a few pixels, so a dragged
            // window or a fast scroll would be coded as new pixels every frame. UMH finds
            // those shifts (a third of the bits for a window drag) for about the same CPU.
            param.analyse.i_me_method = ffi::X264_ME_UMH as i32;
            param.analyse.i_me_range = 64;
            // Per-macroblock "unchanged" hints from X damage let x264 skip analysis.
            param.analyse.b_mb_info = (!crate::compat::is_set("STARFOLD_NO_MBINFO")) as i32;
            // Still blocks are then coded again only where that can sharpen them.
            // x264 turns it off with deblocking or AQ, so only ultrafast has it.
            #[cfg(x264_true_qp)]
            {
                param.analyse.b_mb_info_true_qp = !like_stock() as i32;
            }
            param.i_sync_lookahead = 0;
            param.rc.b_mb_tree = 0;
            if cfg.rate.max_kbps > 0 {
                param.rc.i_vbv_max_bitrate = cfg.rate.max_kbps as i32;
                param.rc.i_vbv_buffer_size = cfg.rate.buf_kbit.max(1) as i32;
            }
            let c = ColorInfo::SRGB_BT601_LIMITED;
            param.vui.i_colorprim = c.primaries as i32;
            param.vui.i_transfer = c.transfer as i32;
            param.vui.i_colmatrix = c.matrix as i32;
            param.vui.b_fullrange = c.full_range as i32;
            #[cfg(not(x264_kept_refs))]
            let _ = stored;
            #[cfg(x264_kept_refs)]
            if stored {
                param.b_kept_refs = 1;
                param.i_dpb_size = 1 + kept::KEPT as i32;
                // x264 keeps no pictures with it, and presets above ultrafast turn it on.
                param.analyse.i_weighted_pred = ffi::X264_WEIGHTP_NONE as i32;
            }
            let profile = c"high";
            // fails below CRF 1, which x264 would code losslessly in High 4:4:4 Predictive
            if ffi::x264_param_apply_profile(&mut param, profile.as_ptr()) < 0 {
                return Err(EncodeError("x264 needs --crf 1 or higher".into()));
            }

            let h = ffi::x264_encoder_open(&mut param);
            if h.is_null() {
                return Err(EncodeError("x264_encoder_open failed".into()));
            }
            let mut applied: ffi::x264_param_t = std::mem::zeroed();
            ffi::x264_encoder_parameters(h, &mut applied);
            let cavlc_chroma_offset =
                (applied.b_cabac == 0).then_some(applied.analyse.i_chroma_qp_offset);
            #[cfg(x264_held)]
            let holds = applied.analyse.b_mb_info_true_qp != 0;
            #[cfg(not(x264_held))]
            let holds = false;
            let mut pic: ffi::x264_picture_t = std::mem::zeroed();
            ffi::x264_picture_init(&mut pic);
            pic.img.i_csp = ffi::X264_CSP_I420 as i32;
            pic.img.i_plane = 3;
            Ok(X264 {
                h,
                param,
                pic,
                params: ParamSets::default(),
                pts: 0,
                width: cfg.width,
                height: cfg.height,
                sharpness: Sharpness::new(
                    cfg.width.div_ceil(16) as usize,
                    cfg.height.div_ceil(16) as usize,
                    (cfg.best_quality.round() as i32).clamp(12, 51),
                    Parts {
                        area: holds.then_some(1),
                        steps: if holds { PASS_STEPS } else { 1 },
                        whole_at: None,
                        ends: holds,
                    },
                ),
                maps: Default::default(),
                #[cfg(x264_scroll_hints)]
                scroll: Scroll::enabled(cfg.width as usize, cfg.height as usize)
                    .filter(|_| ffi::x264_encoder_maximum_delayed_frames(h) == 0),
                #[cfg(all(test, x264_scroll_hints))]
                last_scroll: None,
                #[cfg(x264_kept_refs)]
                kept: (applied.b_kept_refs != 0).then(Box::default),
                #[cfg(all(test, x264_kept_refs))]
                coded: None,
                fresh: true,
                cavlc_chroma_offset,
                clear_crf_max: false,
            })
        }
    }

    #[cfg(all(test, x264_scroll_hints))]
    pub(super) fn scroll_hints(&mut self, on: bool, wrong: bool) {
        assert_eq!(
            unsafe { ffi::x264_encoder_maximum_delayed_frames(self.h) },
            0
        );
        self.scroll = if on {
            Scroll::new(self.width as usize, self.height as usize)
        } else {
            None
        };
        if let Some(scroll) = &mut self.scroll {
            scroll.wrong = wrong;
        }
    }

    /// How many pictures a P picture may use, and how many a decoder holds, as x264 has them now.
    #[cfg(all(test, x264_kept_refs))]
    pub(super) fn references(&self) -> (i32, i32) {
        let mut p: ffi::x264_param_t = unsafe { std::mem::zeroed() };
        unsafe { ffi::x264_encoder_parameters(self.h, &mut p) };
        (p.i_frame_reference, p.i_dpb_size)
    }

    /// Rate control as it stands, but holding a pass's forced QP: CRF 0 with REFINE_CRF_MAX,
    /// so VBV's row control can't raise it, and room for `max_bytes` (two in the buffer, and at
    /// least two frames' refill so x264 never lowers rows below it either), refilled at up to
    /// REFINE_VBV_WIDEN times the rate, so the motion after a pass doesn't start from an
    /// empty buffer. A whole raw picture stands in for a missing budget.
    fn widen(&mut self, max_bytes: Option<usize>, mbs: usize) -> Result<(), EncodeError> {
        let mut p = self.param;
        p.rc.f_rf_constant = 0.0;
        p.rc.f_rf_constant_max = REFINE_CRF_MAX;
        if p.rc.i_vbv_max_bitrate > 0 {
            let b = max_bytes.unwrap_or(mbs * 384);
            let frame_kbit = (b * 8).div_ceil(1000) as i32;
            let rate = p.rc.i_vbv_max_bitrate;
            p.rc.i_vbv_max_bitrate =
                (frame_kbit * p.i_fps_num as i32).clamp(rate, rate * REFINE_VBV_WIDEN);
            let refill = p.rc.i_vbv_max_bitrate / p.i_fps_num.max(1) as i32;
            p.rc.i_vbv_buffer_size = p.rc.i_vbv_buffer_size.max(frame_kbit * 2).max(refill * 2);
        }
        Self::reconfig(self.h, &mut p)
    }

    fn reconfig(h: *mut ffi::x264_t, p: &mut ffi::x264_param_t) -> Result<(), EncodeError> {
        match unsafe { ffi::x264_encoder_reconfig(h, p) } {
            0 => Ok(()),
            r => Err(EncodeError(format!("x264_encoder_reconfig failed ({r})"))),
        }
    }

    /// The stream's own rate control, with a pass's CRF-max cleared if one is pending.
    fn restore(&mut self) -> Result<(), EncodeError> {
        let mut p = self.param;
        if self.clear_crf_max {
            p.rc.f_rf_constant_max = p.rc.f_rf_constant;
        }
        Self::reconfig(self.h, &mut p)
    }

    /// x264 lets no per-block offset raise a pass's QP: adaptive quantisation is off.
    fn uniform(&self) -> bool {
        self.param.rc.i_aq_mode == ffi::X264_AQ_NONE as i32 || self.param.rc.f_aq_strength == 0.0
    }

    /// No block of a pass at `qp` can have been re-coded above it for a CAVLC overflow.
    fn overflow_free(&self, qp: i32) -> bool {
        self.cavlc_chroma_offset
            .is_none_or(|c| qp.min(qp + c) >= CAVLC_SAFE_QP)
    }

    fn unit(&mut self, size: i32, nals: *mut ffi::x264_nal_t, pts: i64) -> Option<AccessUnit> {
        if size <= 0 || nals.is_null() {
            return None;
        }
        // NAL payloads are contiguous in memory.
        let data = unsafe { std::slice::from_raw_parts((*nals).p_payload, size as usize) };
        self.params.unit(
            data.to_vec(),
            pts,
            (self.width, self.height),
            ColorInfo::SRGB_BT601_LIMITED,
        )
    }
}

impl VideoEncoder for X264 {
    fn set_rate(&mut self, rate: RateConfig) -> Result<(), EncodeError> {
        self.param.rc.f_rf_constant = rate.quality;
        if rate.max_kbps > 0 {
            self.param.rc.i_vbv_max_bitrate = rate.max_kbps as i32;
            self.param.rc.i_vbv_buffer_size = rate.buf_kbit.max(1) as i32;
        }
        self.restore()
    }

    fn encode(
        &mut self,
        p: &FrameView<'_>,
        opts: EncodeOptions<'_>,
    ) -> Result<Vec<AccessUnit>, EncodeError> {
        if (p.width, p.height) != (self.width, self.height) {
            return Err(EncodeError(format!(
                "x264 opened at {}x{}, got {}x{}",
                self.width, self.height, p.width, p.height
            )));
        }
        p.check()?;
        let mbs = p.width.div_ceil(16) as usize * p.height.div_ceil(16) as usize;
        if opts.static_mbs.as_ref().is_some_and(|m| m.len() < mbs) {
            return Err(EncodeError(format!(
                "macroblock map has fewer than {mbs} entries"
            )));
        }
        let idr = opts.force_keyframe || self.fresh;
        #[cfg(x264_kept_refs)]
        if let Some(kept) = &mut self.kept {
            kept.update(p, opts.static_mbs.as_deref().filter(|_| !idr));
        }
        let refine = opts.refine.filter(|_| !idr);
        let fixed = refine.and_then(|r| self.sharpness.pass(r));
        if refine.is_some() && fixed.is_none() {
            return Ok(Vec::new());
        }
        if let Some(r) = refine {
            // Nothing is lost, the picture just stays as it is.
            if let Err(e) = self.widen(r.max_bytes, mbs) {
                log::warn!("no more refinement on this stream: {e}");
                self.sharpness.off = true;
                return Ok(Vec::new());
            }
        }
        unsafe {
            self.pic.img.plane[0] = p.y.as_ptr() as *mut u8;
            self.pic.img.plane[1] = p.u.as_ptr() as *mut u8;
            self.pic.img.plane[2] = p.v.as_ptr() as *mut u8;
            self.pic.img.i_stride[0] = p.stride_y as i32;
            self.pic.img.i_stride[1] = p.stride_uv as i32;
            self.pic.img.i_stride[2] = p.stride_uv as i32;
            self.pic.i_type = if opts.force_keyframe {
                ffi::X264_TYPE_IDR as i32
            } else {
                ffi::X264_TYPE_AUTO as i32
            };
            self.pic.i_qpplus1 = fixed.map_or(0, |q| q + 1);
            // X264_MBINFO_CONSTANT on unchanged macroblocks lets x264 skip their analysis.
            let static_mbs = opts.static_mbs.as_deref().map(|m| &m[..mbs]);
            // Nothing has changed since the last picture when a pass comes.
            #[cfg(x264_held)]
            let held = fixed.and_then(|_| self.sharpness.held());
            #[cfg(x264_held)]
            let still = match opts.answer && fixed.is_none() && self.sharpness.by_area() {
                true => ffi::X264_MBINFO_CONSTANT | ffi::X264_MBINFO_HELD,
                false => ffi::X264_MBINFO_CONSTANT,
            };
            #[cfg(not(x264_held))]
            let still = ffi::X264_MBINFO_CONSTANT;
            #[cfg(not(x264_held))]
            let held: Option<&[bool]> = None;
            self.pic.prop.mb_info = ptr::null_mut();
            if held.is_some() || static_mbs.is_some() {
                self.maps.swap(0, 1);
                let map = &mut self.maps[0];
                map.clear();
                match (held, static_mbs) {
                    #[cfg(x264_held)]
                    (Some(held), _) => map.extend(held.iter().map(|&h| match h {
                        true => (ffi::X264_MBINFO_CONSTANT | ffi::X264_MBINFO_HELD) as u8,
                        false => ffi::X264_MBINFO_CONSTANT as u8,
                    })),
                    (_, mbs) => map.extend(
                        mbs.unwrap_or_default()
                            .iter()
                            .map(|&s| (s != 0) as u8 * still as u8),
                    ),
                }
                self.pic.prop.mb_info = map.as_mut_ptr();
            }
            self.pic.prop.mb_info_free = None;
            #[cfg(x264_held)]
            {
                let most = fixed.and(refine).and_then(|r| r.max_bytes);
                self.pic.prop.mb_info_max_bytes = most.map_or(0, |b| b.min(i32::MAX as _) as i32);
            }
            // Strictly increasing pts even if the wall clock stalls.
            self.pts = opts.pts_ms.max(self.pts + 1);
            self.pic.i_pts = self.pts;
            let mut nals: *mut ffi::x264_nal_t = ptr::null_mut();
            let mut n: i32 = 0;
            let mut pic_out: ffi::x264_picture_t = std::mem::zeroed();
            #[cfg(x264_kept_refs)]
            let mut scrolls = false;
            #[cfg(x264_scroll_hints)]
            if let Some(scroll) = &mut self.scroll {
                let still = static_mbs.filter(|_| !idr);
                let rows = scroll.detect(p, still, !idr && refine.is_none());
                self.pic.prop.scroll_rows = rows.map_or(ptr::null(), |r| r.as_ptr());
                #[cfg(x264_kept_refs)]
                {
                    scrolls = rows.is_some();
                }
                #[cfg(test)]
                {
                    self.last_scroll = rows.and_then(|m| m.iter().copied().find(|&dy| dy != 0));
                }
            }
            #[cfg(x264_kept_refs)]
            let mut plan = kept::Plan::default();
            #[cfg(x264_kept_refs)]
            if let Some(kept) = &mut self.kept {
                if !idr {
                    plan = kept.plan(self.pts, fixed.is_some(), scrolls);
                }
                let prop = &mut self.pic.prop;
                prop.i_kept = 0;
                for pts in kept.retained(plan) {
                    prop.kept_pts[prop.i_kept as usize] = pts;
                    prop.i_kept += 1;
                }
                let offer = kept.offered(plan);
                prop.b_offer = offer.is_some() as i32;
                prop.offer_pts = offer.unwrap_or(0);
            }
            let size =
                ffi::x264_encoder_encode(self.h, &mut nals, &mut n, &mut self.pic, &mut pic_out);
            #[cfg(all(test, x264_kept_refs))]
            {
                self.coded = Some(pic_out.img);
            }
            self.pic.prop.mb_info = ptr::null_mut();
            #[cfg(x264_scroll_hints)]
            {
                self.pic.prop.scroll_rows = ptr::null();
            }
            if size >= 0 && fixed.is_none() && self.param.rc.f_rf_constant > 0.0 {
                self.clear_crf_max = false;
            }
            if fixed.is_some() {
                self.clear_crf_max = true;
                self.restore()?;
            }
            if size < 0 {
                return Err(EncodeError("x264_encoder_encode failed".into()));
            }
            self.fresh = false;
            #[cfg(x264_kept_refs)]
            if let Some(kept) = self.kept.as_mut().filter(|_| size > 0) {
                kept.coded(self.pts, pic_out.i_pts, plan, pic_out.b_keyframe != 0);
            }
            let coded = coded_qps(&pic_out, mbs).filter(|_| size > 0);
            match fixed {
                // Every block a pass took is at its QP only where nothing can have raised one.
                Some(qp)
                    if size > 0
                        && self.uniform()
                        && self.overflow_free(qp)
                        && (self.param.rc.i_vbv_max_bitrate == 0
                            || pic_out.prop.f_crf_avg >= REFINE_HELD) =>
                {
                    #[cfg(x264_held)]
                    self.sharpness.cut(
                        self.maps[0]
                            .iter()
                            .map(|m| m & ffi::X264_MBINFO_HELD as u8 != 0),
                    );
                    self.sharpness.refined(qp, size as usize)
                }
                Some(_) => match coded {
                    Some(qps) => self.sharpness.coded(qps, None),
                    None => self.sharpness.missed(),
                },
                None => {
                    let key = pic_out.b_keyframe != 0;
                    let map = static_mbs.filter(|_| !key);
                    let roughest = coded.and_then(|qps| qps.iter().map(|q| q & 0x7f).max());
                    self.sharpness
                        .went_out(roughest.map_or(UNKNOWN_QP, i32::from), key);
                    self.sharpness.moved(UNKNOWN_QP, map);
                    if let Some(qps) = coded {
                        self.sharpness.turned(qps, map);
                    }
                    // x264 may code a still block beside a moving one again.
                    if let Some(qps) = coded.filter(|_| key || map.is_some()) {
                        self.sharpness.coded(qps, map);
                    }
                }
            }
            if crate::compat::is_set("STARFOLD_DEBUG_MARKER") {
                log::info!(
                    "x264 out {} bytes, delayed {}, pts in {} out {}",
                    size,
                    ffi::x264_encoder_delayed_frames(self.h),
                    self.pts,
                    pic_out.i_pts
                );
            }
            Ok(self.unit(size, nals, pic_out.i_pts).into_iter().collect())
        }
    }

    fn drain(&mut self) -> Result<Vec<AccessUnit>, EncodeError> {
        let mut out = Vec::new();
        while unsafe { ffi::x264_encoder_delayed_frames(self.h) } > 0 {
            let mut nals: *mut ffi::x264_nal_t = ptr::null_mut();
            let mut n: i32 = 0;
            let mut pic_out: ffi::x264_picture_t = unsafe { std::mem::zeroed() };
            let size = unsafe {
                ffi::x264_encoder_encode(self.h, &mut nals, &mut n, ptr::null_mut(), &mut pic_out)
            };
            if size < 0 {
                return Err(EncodeError("x264_encoder_encode failed".into()));
            }
            out.extend(self.unit(size, nals, pic_out.i_pts));
        }
        Ok(out)
    }

    /// Never with adaptive quantisation: no pass could count, so tails would only repeat.
    fn refinable(&self, qp: u8) -> bool {
        self.uniform() && self.sharpness.refinable(qp)
    }

    fn coarse(&self, qp: u8) -> Option<bool> {
        self.sharpness.by_area().then(|| self.refinable(qp))
    }

    fn legible(&self, qp: u8) -> bool {
        self.sharpness.legible(qp)
    }
}

impl Drop for X264 {
    fn drop(&mut self) {
        unsafe { ffi::x264_encoder_close(self.h) }
    }
}
