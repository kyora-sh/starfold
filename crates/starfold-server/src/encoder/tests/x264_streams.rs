use super::super::x264::{ffi, X264};
use super::*;
use std::ptr;

const FRAMES: usize = 60;

// mostly still pictures, each with one thing that ends the reuse of an unchanged macroblock's
// work: a neighbour, a redrawn reference, the quantizer, a reconfigure, a key picture, a missing map.
const CAUSES: [&str; 6] = [
    "neighbour",
    "reference",
    "quantizer",
    "reconfigure",
    "key",
    "nomap",
];

// blocks a fade leaves alone, so that still ones sit in a weighted picture.
fn held(x: usize, y: usize) -> bool {
    x % 5 == 1 && y.is_multiple_of(3)
}

// draw one frame and return its changed rectangle in pixels.
fn step(scene: &str, p: &mut Picture, f: usize) -> (usize, usize, usize, usize) {
    let (w, h) = (p.w, p.h);
    match scene {
        "text" => {
            let cols = (w - 200) / 9;
            let (x, y) = (100 + (f % cols) * 9, 120 + (f / cols) * 18);
            p.texture(f as u32 + 7, x, y, x + 9, y + 18, 3);
            (x, y, x + 9, y + 18)
        }
        "smallwin" => {
            // start on an odd macroblock with constant neighbours on both sides.
            let (x, y, width, height) = (9 * 16, 5 * 16, 480, 270);
            let mut win = Picture::new(width, height);
            win.video(f);
            for r in 0..height {
                let start = (y + r) * w + x;
                p.y[start..start + width].copy_from_slice(&win.y[r * width..(r + 1) * width]);
            }
            (x, y, x + width, y + height)
        }
        "scroll" => {
            let (x0, x1) = (w / 6, w * 5 / 6);
            p.texture(0x5eed, x0, 96, x1, h, 3 * f);
            (x0, 96, x1, h)
        }
        "corner" => {
            // the last macroblock can be partial on both edges.
            let (x, y) = ((w - 1) / 16 * 16, (h - 1) / 16 * 16);
            if f.is_multiple_of(2) {
                for row in p.y.chunks_exact_mut(w).skip(y) {
                    row[x..].fill(if f.is_multiple_of(4) { 32 } else { 216 });
                }
            }
            let u = 48 + (f % 5) as u8 * 40;
            for r in y / 2..h / 2 {
                let start = r * (w / 2) + x / 2;
                let end = (r + 1) * (w / 2);
                p.u[start..end].fill(u);
                p.v[start..end].fill(255 - u);
            }
            (x, y, w, h)
        }
        "video" => {
            p.video(f);
            (0, 0, w, h)
        }
        "fade" if f % 10 > 3 => {
            // weighted prediction needs the brightness to move; `held` blocks stay as they are.
            for (i, luma) in p.y.iter_mut().enumerate() {
                if !held(i % w / 16, i / w / 16) {
                    *luma = match f % 10 {
                        4..7 => luma.saturating_add(12),
                        _ => luma.saturating_sub(12),
                    };
                }
            }
            (0, 0, w, h)
        }
        "reference" if f % 4 == 1 => {
            p.texture(f as u32, 0, 0, w, h, f);
            (0, 0, w, h)
        }
        "quantizer" if f % 6 > 2 => (0, 0, 0, 0),
        cause if cause == "fade" || CAUSES.contains(&cause) => {
            // one macroblock, at another row and column each time, next to still ones.
            let (x, y) = (f * 7 % w.div_ceil(16) * 16, f * 7 % h.div_ceil(16) * 16);
            let (x1, y1) = ((x + 16).min(w), (y + 16).min(h));
            p.texture(0, x, y, x1, y1, f + 1);
            (x, y, x1, y1)
        }
        _ => unreachable!(),
    }
}

fn stream(cfg: &EncoderConfig, scene: &str) -> Vec<u8> {
    let mut enc = X264::new(cfg).unwrap();
    #[cfg(x264_scroll_hints)]
    enc.scroll_hints(false, false);
    let mut p = Picture::new(cfg.width as usize, cfg.height as usize);
    let stride = p.w.div_ceil(16);
    let mut bits = Vec::new();
    let mixed = !CAUSES.contains(&scene);
    for f in 0..FRAMES + 8 {
        if scene == "reconfigure" && f % 7 == 6 {
            let quality = [18.0, 32.0, 24.0][f / 7 % 3];
            let kbps = cfg.rate.max_kbps / (1 + f as u32 / 7 % 2);
            enc.set_rate(RateConfig::new(quality, kbps, cfg.fps))
                .unwrap();
        }
        if mixed && f == FRAMES / 2 && cfg.rate.max_kbps > 0 {
            enc.set_rate(RateConfig::new(
                cfg.rate.quality,
                cfg.rate.max_kbps / 2,
                cfg.fps,
            ))
            .unwrap();
        }
        let mut map = vec![1; stride * p.h.div_ceil(16)];
        if f < FRAMES {
            let changes = if scene == "neighbour" { 40 } else { 1 };
            for change in f * changes..(f + 1) * changes {
                let (x0, y0, x1, y1) = step(scene, &mut p, change);
                for row in y0 / 16..y1.div_ceil(16) {
                    map[row * stride + x0 / 16..row * stride + x1.div_ceil(16)].fill(0);
                }
            }
        }
        if scene == "fade" && f < FRAMES && f % 10 > 3 {
            for (i, still) in map.iter_mut().enumerate() {
                *still = held(i % stride, i / stride) as u8;
            }
        }
        let force_keyframe = mixed && f == 35 || scene == "key" && matches!(f % 9, 4 | 5);
        let no_map = mixed && f % 20 == 19 || scene == "nomap" && f % 3 == 1;
        let qp = match (scene, f % 6) {
            ("quantizer", 3) if f < FRAMES => Some(20),
            ("quantizer", 4) if f < FRAMES => Some(14),
            _ if mixed && f >= FRAMES => Some((24 - (f - FRAMES) as u8 * 2).max(12)),
            _ => None,
        };
        let opts = EncodeOptions {
            pts_ms: f as i64 * 16,
            force_keyframe,
            static_mbs: (!no_map).then_some(map.as_mut_slice()),
            refine: qp.map(|qp| Refine {
                qp,
                max_bytes: None,
            }),
        };
        let units = enc.encode(&p.view(), opts).unwrap();
        assert!(
            f == FRAMES + 7 || !units.is_empty(),
            "{scene} frame {f} is empty"
        );
        if f == 0 || force_keyframe {
            assert!(
                types(&units[0]).contains(&NAL_IDR),
                "{scene} frame {f} lacks IDR"
            );
        }
        for au in units {
            bits.extend_from_slice(&au.data);
        }
    }
    bits
}

// small streams where a stale low-resolution intra cost would turn a P picture into an I picture:
// a cost an intra picture capped, one from before a change of subme, and one from a lookahead
// that ran before that change and was used again after it. Starfold uses none of these settings.
fn intra_costs(case: &str) -> Vec<u8> {
    const W: usize = 176;
    const H: usize = 48;
    let (ink, scenecut, subme) = match case {
        "capped" => (255, 85, 2),
        _ => (160, 55, 1),
    };
    let first = if case == "lookahead" { 2 } else { 0 };
    let mut bits = Vec::new();
    unsafe {
        let mut param: ffi::x264_param_t = std::mem::zeroed();
        let preset = ffi::x264_param_default_preset(
            &mut param,
            c"ultrafast".as_ptr(),
            c"zerolatency".as_ptr(),
        );
        assert_eq!(preset, 0);
        param.i_width = W as i32;
        param.i_height = H as i32;
        param.i_csp = ffi::X264_CSP_I420 as i32;
        param.i_threads = 1;
        param.i_keyint_max = 2;
        param.i_keyint_min = 2;
        param.i_scenecut_threshold = scenecut;
        param.b_vfr_input = 0;
        param.analyse.b_mb_info = 1;
        param.analyse.i_subpel_refine = subme;
        param.rc.i_rc_method = ffi::X264_RC_CRF as i32;
        param.rc.f_rf_constant = 23.0;
        param.i_log_level = ffi::X264_LOG_ERROR as i32;
        if case == "lookahead" {
            param.rc.i_vbv_max_bitrate = 1000;
            param.rc.i_vbv_buffer_size = 1000;
            param.rc.i_lookahead = 2;
        }
        let enc = ffi::x264_encoder_open(&mut param);
        assert!(!enc.is_null());
        let mut finer: ffi::x264_param_t = std::mem::zeroed();
        ffi::x264_encoder_parameters(enc, &mut finer);
        finer.analyse.i_subpel_refine = 2;

        let mut y = vec![0u8; W * H];
        let mut uv = vec![128u8; W * H / 2];
        // x264 reads a map only once its picture is analysed, frames later with a lookahead.
        let mut maps = vec![[ffi::X264_MBINFO_CONSTANT as u8; W * H / 256]; first + 2];
        let mut encode = |pic: *mut ffi::x264_picture_t| {
            let mut nals = ptr::null_mut();
            let mut n = 0;
            let mut out: ffi::x264_picture_t = std::mem::zeroed();
            let size = ffi::x264_encoder_encode(enc, &mut nals, &mut n, pic, &mut out);
            assert!(size >= 0);
            if size > 0 {
                let data = (*nals).p_payload;
                bits.extend_from_slice(std::slice::from_raw_parts(data, size as usize));
            }
        };
        for (f, map) in maps.iter_mut().enumerate() {
            if f == first {
                map.fill(0);
                for (r, c) in (0..256).map(|i| (i / 16, i % 16)) {
                    if [0b1111u8, 0b1010, 0b1100, 0b1001][r / 2 % 4] >> (3 - c / 2 % 4) & 1 == 1 {
                        y[(16 + r) * W + 16 + c] = ink;
                    }
                }
            } else if f == first + 1 {
                for x in [5, 7, 9] {
                    map[11 + x] = 0;
                    for row in &mut y.as_chunks_mut::<W>().0[16..32] {
                        row[x * 16..(x + 1) * 16].fill(255);
                    }
                }
            }
            let mut pic: ffi::x264_picture_t = std::mem::zeroed();
            ffi::x264_picture_init(&mut pic);
            pic.i_pts = f as i64;
            pic.i_type = match (case, f) {
                ("lookahead", 0 | 2) => ffi::X264_TYPE_IDR,
                ("lookahead", 1) => ffi::X264_TYPE_P,
                _ => ffi::X264_TYPE_AUTO,
            } as i32;
            if (case, f) == ("subme", 0) || (case, f) == ("lookahead", 1) {
                pic.param = &mut finer;
            }
            pic.img.i_csp = ffi::X264_CSP_I420 as i32;
            pic.img.i_plane = 3;
            pic.img.plane[0] = y.as_mut_ptr();
            pic.img.plane[1] = uv.as_mut_ptr();
            pic.img.plane[2] = uv.as_mut_ptr().add(W * H / 4);
            pic.img.i_stride[0] = W as i32;
            pic.img.i_stride[1] = W as i32 / 2;
            pic.img.i_stride[2] = W as i32 / 2;
            pic.prop.mb_info = map.as_mut_ptr();
            encode(&mut pic);
        }
        while ffi::x264_encoder_delayed_frames(enc) > 0 {
            encode(ptr::null_mut());
        }
        ffi::x264_encoder_close(enc);
    }
    bits
}

// a fade with weighted prediction and without deblocking or CABAC, where still blocks are copied
// before their analysis unless pictures can be weighted. No preset combines these.
fn weighted() -> Vec<u8> {
    const W: usize = 320;
    const H: usize = 192;
    let mut p = Picture::new(W, H);
    p.texture(3, 0, 0, W, H, 0);
    let mut bits = Vec::new();
    unsafe {
        let mut param: ffi::x264_param_t = std::mem::zeroed();
        let preset = ffi::x264_param_default_preset(
            &mut param,
            c"ultrafast".as_ptr(),
            c"zerolatency".as_ptr(),
        );
        assert_eq!(preset, 0);
        param.i_width = W as i32;
        param.i_height = H as i32;
        param.i_csp = ffi::X264_CSP_I420 as i32;
        param.i_threads = 1;
        param.b_vfr_input = 0;
        param.analyse.b_mb_info = 1;
        param.analyse.i_weighted_pred = ffi::X264_WEIGHTP_SIMPLE as i32;
        param.i_log_level = ffi::X264_LOG_ERROR as i32;
        let enc = ffi::x264_encoder_open(&mut param);
        assert!(!enc.is_null());
        for f in 0..20 {
            step("fade", &mut p, f);
            let fading = f % 10 > 3;
            let mut map: Vec<u8> = (0..W * H / 256)
                .map(|i| (fading && held(i % (W / 16), i / (W / 16))) as u8)
                .collect();
            let mut pic: ffi::x264_picture_t = std::mem::zeroed();
            ffi::x264_picture_init(&mut pic);
            pic.i_pts = f as i64;
            pic.img.i_csp = ffi::X264_CSP_I420 as i32;
            pic.img.i_plane = 3;
            pic.img.plane[0] = p.y.as_mut_ptr();
            pic.img.plane[1] = p.u.as_mut_ptr();
            pic.img.plane[2] = p.v.as_mut_ptr();
            pic.img.i_stride[0] = W as i32;
            pic.img.i_stride[1] = W as i32 / 2;
            pic.img.i_stride[2] = W as i32 / 2;
            pic.prop.mb_info = map.as_mut_ptr();
            let mut nals = ptr::null_mut();
            let mut n = 0;
            let mut out: ffi::x264_picture_t = std::mem::zeroed();
            let size = ffi::x264_encoder_encode(enc, &mut nals, &mut n, &mut pic, &mut out);
            assert!(size > 0);
            let data = (*nals).p_payload;
            bits.extend_from_slice(std::slice::from_raw_parts(data, size as usize));
        }
        ffi::x264_encoder_close(enc);
    }
    bits
}

// sliced threads with vbv can give different streams even on two runs of stock x264.
#[test]
#[ignore]
fn x264_streams() {
    assert!(
        !crate::compat::is_set("STARFOLD_NO_MBINFO"),
        "unset STARFOLD_NO_MBINFO and VOXL_NO_MBINFO"
    );
    let out = std::path::PathBuf::from(
        std::env::var_os("STARFOLD_X264_STREAMS").expect("STARFOLD_X264_STREAMS"),
    );
    std::fs::create_dir_all(&out).unwrap();
    let linked = std::fs::read(concat!(env!("OUT_DIR"), "/x264-linked")).unwrap();
    std::fs::write(out.with_added_extension("linked"), linked).unwrap();
    for (w, h) in [(1280, 720), (854, 482)] {
        for scene in ["text", "smallwin", "scroll", "video", "corner"]
            .into_iter()
            .chain(CAUSES)
        {
            for (mode, threads, kbps) in [
                ("t1crf", 1, 0),
                ("t1vbv", 1, 30_000),
                ("t1tight", 1, 300),
                ("t4crf", 4, 0),
            ] {
                let mut cfg = config(Backend::X264, w, h, kbps);
                cfg.fps = 60;
                cfg.threads = threads;
                cfg.rate = RateConfig::new(24.0, kbps, cfg.fps);
                let name = format!("{w}x{h}-{scene}-{mode}.h264");
                let bits = stream(&cfg, scene);
                assert!(!bits.is_empty(), "{name} is empty");
                std::fs::write(out.join(name), bits).unwrap();
            }
        }
    }
    // with deblocking, stock x264 reads edge strengths it never set, so its streams depend on what
    // new memory holds. glibc can fill it; with sliced threads two runs differ even then.
    let presets: &[&str] = if cfg!(target_os = "linux") {
        let fill = std::env::var("MALLOC_PERTURB_").unwrap_or_default();
        assert!(!fill.is_empty() && fill != "0", "set MALLOC_PERTURB_=85");
        &["veryfast", "medium"]
    } else {
        &[]
    };
    for preset in presets {
        for scene in ["text", "smallwin", "scroll", "video", "corner", "fade"]
            .into_iter()
            .chain(CAUSES)
        {
            let mut cfg = config(Backend::X264, 864, 480, 0);
            cfg.fps = 60;
            cfg.preset = preset.to_string();
            let name = format!("864x480-{scene}-{preset}.h264");
            let bits = stream(&cfg, scene);
            assert!(!bits.is_empty(), "{name} is empty");
            std::fs::write(out.join(name), bits).unwrap();
        }
    }
    std::fs::write(out.join("320x192-weighted.h264"), weighted()).unwrap();
    for case in ["capped", "subme", "lookahead"] {
        std::fs::write(out.join(format!("176x48-{case}.h264")), intra_costs(case)).unwrap();
    }
}
