//! libaom's AV1 encoder (v3.15.3-536-gd55148739f, BSD-2-Clause), built from the `aom` submodule
//! with the scroll hint patch. Real-time only, no decoder, linked statically. Bindings to
//! `aom/aom_encoder.h` and `aom/aomcx.h`.

#![allow(
    non_camel_case_types,
    non_upper_case_globals,
    non_snake_case,
    dead_code,
    clippy::all
)]

include!(concat!(env!("OUT_DIR"), "/bindings.rs"));

/// The libaom commit this crate builds (v3.15.3-536-gd55148739f).
pub const COMMIT: &str = "d55148739ff4b10542a3d4ec080170d5cf08caf8";

extern "C" {
    fn starfold_aom_layout(out: *mut usize, n: usize) -> usize;
}

/// Whether the bindings lay out the types starfold passes to libaom as the C compiler that
/// built libaom does (layout.c): a flag that reaches the C build but not libclang (such as
/// `-fshort-enums` in CFLAGS) would otherwise move fields under libaom's feet.
pub fn check_layout() -> Result<(), String> {
    use std::mem::{offset_of, size_of};
    let rust = [
        size_of::<aom_image_t>(),
        offset_of!(aom_image_t, fmt),
        offset_of!(aom_image_t, range),
        offset_of!(aom_image_t, w),
        offset_of!(aom_image_t, planes),
        offset_of!(aom_image_t, stride),
        size_of::<aom_codec_enc_cfg_t>(),
        offset_of!(aom_codec_enc_cfg_t, g_w),
        offset_of!(aom_codec_enc_cfg_t, g_timebase),
        offset_of!(aom_codec_enc_cfg_t, rc_end_usage),
        offset_of!(aom_codec_enc_cfg_t, rc_target_bitrate),
        offset_of!(aom_codec_enc_cfg_t, rc_min_quantizer),
        offset_of!(aom_codec_enc_cfg_t, kf_mode),
        size_of::<aom_codec_ctx_t>(),
        size_of::<aom_codec_cx_pkt_t>(),
        offset_of!(aom_codec_cx_pkt_t, data),
        size_of::<aom_svc_params_t>(),
        size_of::<aom_svc_ref_frame_config_t>(),
        size_of::<aom_active_map_t>(),
        size_of::<aom_scroll_hints_t>(),
        size_of::<aom_rational_t>(),
    ];
    let mut c = [0usize; 21];
    let n = unsafe { starfold_aom_layout(c.as_mut_ptr(), c.len()) };
    if n != rust.len() || c != rust {
        return Err(format!(
            "libaom's bindings don't match its C build's layout (C {:?}, Rust {rust:?}): \
             build with the same C flags for both",
            &c[..n.min(c.len())]
        ));
    }
    Ok(())
}

/// libaom's version and the cmake line its build recorded.
pub fn build_info() -> (String, String) {
    let s = |p: *const std::os::raw::c_char| {
        unsafe { std::ffi::CStr::from_ptr(p) }
            .to_string_lossy()
            .into_owned()
    };
    unsafe { (s(aom_codec_version_str()), s(aom_codec_build_config())) }
}

#[cfg(test)]
#[path = "../patch.rs"]
mod patch;

#[cfg(test)]
mod tests {
    use super::*;

    /// The library linked is the one build.rs made from the submodule: its version, and the
    /// configuration it recorded (real-time only, no decoder).
    #[test]
    fn linked_libaom_is_the_submodule_build() {
        let (version, config) = build_info();
        // the source copy has no .git, so libaom reports the first release in CHANGELOG.
        assert_eq!(version, "v3.15.3");
        for flag in ["-DCONFIG_REALTIME_ONLY=1", "-DCONFIG_AV1_DECODER=0"] {
            assert!(config.contains(flag), "{flag} missing from {config}");
        }
    }

    #[test]
    fn bindings_match_the_c_layout() {
        check_layout().unwrap();
    }

    fn init(usage: u32) -> aom_codec_err_t {
        unsafe {
            let iface = aom_codec_av1_cx();
            let mut cfg: aom_codec_enc_cfg_t = std::mem::zeroed();
            let r = aom_codec_enc_config_default(iface, &mut cfg, usage);
            if r != aom_codec_err_t_AOM_CODEC_OK {
                return r;
            }
            cfg.g_w = 64;
            cfg.g_h = 64;
            let mut ctx: aom_codec_ctx_t = std::mem::zeroed();
            let r = aom_codec_enc_init_ver(&mut ctx, iface, &cfg, 0, STARFOLD_AOM_ABI);
            if r == aom_codec_err_t_AOM_CODEC_OK {
                aom_codec_destroy(&mut ctx);
            }
            r
        }
    }

    /// A real-time-only libaom opens in real-time mode and refuses the others.
    #[test]
    fn opens_realtime_only() {
        assert_eq!(init(AOM_USAGE_REALTIME), aom_codec_err_t_AOM_CODEC_OK);
        assert_ne!(init(AOM_USAGE_GOOD_QUALITY), aom_codec_err_t_AOM_CODEC_OK);
    }
}
