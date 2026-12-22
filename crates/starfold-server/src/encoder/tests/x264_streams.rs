use super::*;

const FRAMES: usize = 60;

// mostly still pictures, each with one thing that ends the reuse of an unchanged macroblock's
// work: a neighbour, the reference, the quantizer, a reconfigure, a key picture, a missing map.
const CAUSES: [&str; 6] = [
    "neighbour",
    "reference",
    "quantizer",
    "reconfigure",
    "key",
    "nomap",
];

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
        "reference" if f % 4 == 1 => {
            p.texture(f as u32, 0, 0, w, h, f);
            (0, 0, w, h)
        }
        "quantizer" if f % 6 > 2 => (0, 0, 0, 0),
        cause if CAUSES.contains(&cause) => {
            // one macroblock, at every column and row in turn, next to still ones.
            let (x, y) = (f * 7 % w.div_ceil(16) * 16, f * 5 % h.div_ceil(16) * 16);
            let (x1, y1) = ((x + 16).min(w), (y + 16).min(h));
            p.texture(f as u32 + 7, x, y, x1, y1, 3);
            (x, y, x1, y1)
        }
        _ => unreachable!(),
    }
}

fn stream(cfg: &EncoderConfig, scene: &str) -> Vec<u8> {
    let mut enc = open(cfg).unwrap();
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
            let (x0, y0, x1, y1) = step(scene, &mut p, f);
            for row in y0 / 16..y1.div_ceil(16) {
                map[row * stride + x0 / 16..row * stride + x1.div_ceil(16)].fill(0);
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
}
