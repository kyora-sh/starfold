use super::super::x264::{ffi, X264};
use super::*;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ptr;

/// What the stream itself lets a decoder keep, read from its headers.
#[derive(Default)]
struct Decoder {
    sps: (u32, usize),
    default_refs: u32,
    held: Vec<u64>,
    number: u64,
    offers: usize,
    oldest: u64,
    slices: usize,
}

impl Decoder {
    fn unit(&mut self, data: &[u8]) {
        let mut dropped = None;
        self.slices = 0;
        for nal in nal_units(data) {
            match nal_type(nal) {
                NAL_SPS => {
                    self.sps = parse_sps(nal).references;
                    assert_eq!(self.sps, (12, 4));
                }
                NAL_PPS => {
                    let d = rbsp(nal);
                    let mut r = Bits { d: &d, pos: 0 };
                    r.ue();
                    r.ue();
                    r.bits(2);
                    r.ue();
                    self.default_refs = r.ue() + 1;
                }
                NAL_IDR => {
                    self.held.clear();
                    self.number = 0;
                    self.slices += 1;
                    dropped = Some(Vec::new());
                }
                1 => {
                    self.slices += 1;
                    let gone = self.slice(nal);
                    assert!(dropped.is_none_or(|d| d == gone), "slices disagree");
                    dropped = Some(gone);
                }
                _ => {}
            }
        }
        let dropped = dropped.expect("a coded picture");
        // Past 4095 the marking itself names another picture.
        assert!(dropped.iter().all(|n| self.number - n <= 4095));
        self.held.retain(|n| !dropped.contains(n));
        self.held.push(self.number);
        assert!(self.held.len() <= self.sps.1);
        assert!(
            self.held.iter().all(|n| self.number - n <= 4094),
            "kept too long"
        );
        self.number += 1;
    }

    /// Checks one P slice's references and returns those the picture drops.
    fn slice(&mut self, nal: &[u8]) -> Vec<u64> {
        assert_ne!(nal[0] >> 5 & 3, 0, "every picture is a reference");
        let d = rbsp(&nal[..nal.len().min(80)]);
        let mut r = Bits { d: &d, pos: 0 };
        let first = r.ue();
        let intra = match r.ue() % 5 {
            0 => false,
            2 => true,
            kind => panic!("slice type {kind}"),
        };
        r.ue();
        assert_eq!(r.bits(self.sps.0) as u64, self.number % (1 << self.sps.0));
        let refs = match !intra && r.bit() == 1 {
            true => r.ue() + 1,
            false if intra => 0,
            false => self.default_refs,
        };
        let mut list = Vec::new();
        if !intra && r.bit() == 1 {
            let mut age = 0i64;
            loop {
                let step = match r.ue() {
                    0 => r.ue() as i64 + 1,
                    1 => -(r.ue() as i64 + 1),
                    3 => break,
                    op => panic!("reordering {op}"),
                };
                age = (age + step).rem_euclid(1 << self.sps.0);
                list.push(self.number - age as u64);
            }
        }
        let rest: Vec<_> = self
            .held
            .iter()
            .rev()
            .filter(|n| !list.contains(n))
            .collect();
        list.extend(rest);
        assert!(
            list.len() >= refs as usize,
            "{refs} references, {} held",
            list.len()
        );
        for n in &list[..refs as usize] {
            assert!(self.held.contains(n), "picture {n} is gone");
            let age = self.number - n;
            assert!(age <= 4094, "a reference {age} pictures old");
            self.oldest = self.oldest.max(age);
        }
        self.offers += (first == 0 && refs > 1) as usize;
        let mut dropped = Vec::new();
        if r.bit() == 1 {
            loop {
                match r.ue() {
                    0 => break,
                    1 => dropped.push(self.number - (r.ue() as u64 + 1)),
                    op => panic!("marking {op}"),
                }
            }
            assert!(dropped.iter().all(|n| self.held.contains(n)));
        } else if self.held.len() == self.sps.1 {
            dropped.push(self.held[0]);
        }
        dropped
    }
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) as usize % n
    }
}

fn screens(rng: &mut Random, w: usize, h: usize) -> Vec<Picture> {
    let mut one = || {
        let mut p = Picture::new(w, h);
        p.y.chunks_mut(4)
            .for_each(|run| run.fill(30 + rng.below(200) as u8));
        p
    };
    (0..5).map(|_| one()).collect()
}

fn type_a_key(rng: &mut Random, p: &mut Picture) {
    let (x, y) = (rng.below(p.w / 8) * 8, rng.below(p.h / 8) * 8);
    let ink = rng.below(220) as u8;
    for row in p.y.chunks_mut(p.w).skip(y).take(8) {
        row[x..x + 8].fill(ink);
    }
}

/// The map x264 gets: 1 where a macroblock's input is the previous picture's.
fn unchanged(p: &Picture, last: &[u8]) -> Vec<u8> {
    let same = |x: usize, y: usize| {
        (y..y + 16).all(|r| {
            let row = r * p.w + x..r * p.w + x + 16;
            last.get(row.clone()) == Some(&p.y[row])
        })
    };
    let blocks = (0..p.h)
        .step_by(16)
        .flat_map(|y| (0..p.w).step_by(16).map(move |x| (x, y)));
    blocks.map(|(x, y)| same(x, y) as u8).collect()
}

pub(super) fn digest(luma: &[u8], chroma: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    (luma, chroma).hash(&mut h);
    h.finish()
}

/// Of x264's reconstruction, in the plane order decoders give.
pub(super) unsafe fn digest_image(img: &ffi::x264_image_t, w: usize, h: usize) -> u64 {
    let plane = |i: usize, h: usize| {
        let stride = img.i_stride[i] as usize;
        let row = |y| unsafe { std::slice::from_raw_parts(img.plane[i].add(y * stride), w) };
        (0..h).map(row).collect::<Vec<_>>().concat()
    };
    let (luma, pairs) = (plane(0, h), plane(1, h / 2));
    let (u, v) = (pairs.iter().step_by(2), pairs.iter().skip(1).step_by(2));
    digest(&luma, &u.chain(v).copied().collect::<Vec<u8>>())
}

/// The caller asks for anything: pictures long gone, never coded, or past a frame_num period.
#[test]
fn any_choice_of_references_decodes_across_frame_number_wraps() {
    const W: usize = 160;
    const H: usize = 128;
    const PHASE: usize = 4600;
    for threads in [1, 2] {
        let mut rng = Random(0x9e37_79b9 + threads as u64);
        let mut screens = screens(&mut rng, W, H);
        let (mut stream, mut coded, mut decoder) = (Vec::new(), Vec::new(), Decoder::default());
        let mut want: Vec<i64> = Vec::new();
        let mut last = Vec::new();
        let mut on = 0;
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
            param.i_threads = threads;
            param.b_sliced_threads = (threads > 1) as i32;
            param.i_slice_count = threads;
            param.i_keyint_min = 1 << 20;
            param.i_keyint_max = ffi::X264_KEYINT_MAX_INFINITE as i32;
            param.i_scenecut_threshold = 0;
            param.b_vfr_input = 0;
            param.analyse.b_mb_info = 1;
            param.rc.i_rc_method = ffi::X264_RC_CRF as i32;
            param.rc.f_rf_constant = 24.0;
            param.i_log_level = ffi::X264_LOG_ERROR as i32;
            param.b_kept_refs = 1;
            param.i_dpb_size = 4;
            let enc = ffi::x264_encoder_open(&mut param);
            assert!(!enc.is_null());
            for n in 0..3 * PHASE {
                // calm phases let the kept pictures grow too old
                let calm = n / PHASE % 2 == 1;
                if !calm && rng.below(30) == 0 {
                    let slot = rng.below(4);
                    let pts = match rng.below(8) {
                        0 => rng.below(2 * PHASE) as i64,
                        _ => n as i64 - 1,
                    };
                    if slot < want.len() {
                        want[slot] = pts;
                    } else {
                        want.push(pts);
                    }
                }
                if !calm && rng.below(200) == 0 {
                    want.pop();
                }
                if rng.below(12) == 0 {
                    on = rng.below(screens.len());
                }
                type_a_key(&mut rng, &mut screens[on]);
                let p = &mut screens[on];
                let mut map = unchanged(p, &last);
                last.clone_from(&p.y);
                let mut pic: ffi::x264_picture_t = std::mem::zeroed();
                ffi::x264_picture_init(&mut pic);
                pic.i_pts = n as i64;
                // an I picture in the very place where a kept one has to go
                let expires = want.iter().any(|&pts| n as i64 - pts == 4095);
                pic.i_type = match rng.below(9000) {
                    _ if expires && threads == 2 => ffi::X264_TYPE_I,
                    0 => ffi::X264_TYPE_IDR,
                    1..60 => ffi::X264_TYPE_I,
                    _ => ffi::X264_TYPE_AUTO,
                } as i32;
                pic.img.i_csp = ffi::X264_CSP_I420 as i32;
                pic.img.i_plane = 3;
                pic.img.plane[0] = p.y.as_mut_ptr();
                pic.img.plane[1] = p.u.as_mut_ptr();
                pic.img.plane[2] = p.v.as_mut_ptr();
                pic.img.i_stride[0] = W as i32;
                pic.img.i_stride[1] = W as i32 / 2;
                pic.img.i_stride[2] = W as i32 / 2;
                pic.prop.mb_info = map.as_mut_ptr();
                pic.prop.i_kept = want.len() as i32;
                pic.prop.kept_pts[..want.len()].copy_from_slice(&want);
                if !want.is_empty() && rng.below(3) == 0 {
                    pic.prop.b_offer = 1;
                    pic.prop.offer_pts = want[rng.below(want.len())];
                }
                let mut nals = ptr::null_mut();
                let mut count = 0;
                let mut out: ffi::x264_picture_t = std::mem::zeroed();
                let size = ffi::x264_encoder_encode(enc, &mut nals, &mut count, &mut pic, &mut out);
                assert!(size > 0);
                let data = std::slice::from_raw_parts((*nals).p_payload, size as usize);
                decoder.unit(data);
                assert_eq!(decoder.slices, threads as usize);
                stream.extend_from_slice(data);
                coded.push(digest_image(&out.img, W, H));
            }
            ffi::x264_encoder_close(enc);
        }
        assert!(decoder.offers > 1000, "{} offers", decoder.offers);
        assert!(decoder.oldest > 4000, "oldest {}", decoder.oldest);
        if without_ffmpeg("any_choice_of_references_decodes_across_frame_number_wraps") {
            continue;
        }
        let mut decoded = Vec::new();
        decode_each(&stream, Codec::H264, |luma, chroma| {
            decoded.push(digest(luma, chroma))
        });
        assert_eq!(decoded.len(), coded.len());
        let wrong = decoded.iter().zip(&coded).position(|(a, b)| a != b);
        assert_eq!(wrong, None, "the first wrong picture, {threads} threads");
    }
}

/// Random switches, typing and quiet stretches past a frame_num period, through the encoder.
#[test]
fn a_return_to_a_kept_screen_takes_few_bytes() {
    const W: usize = 320;
    const H: usize = 192;
    let cfg = config(Backend::X264, W as u32, H as u32, 0);
    let run = |stored: bool| {
        let mut rng = Random(77);
        let mut screens = screens(&mut rng, W, H);
        let mut enc = X264::open(&cfg, stored).unwrap();
        let (mut stream, mut switches, mut decoder) = (Vec::new(), 0, Decoder::default());
        let (mut on, mut switched, mut last) = (0, 0, Vec::new());
        for n in 0..9500 {
            let quiet = (400..4700).contains(&n);
            // a second switch within the look-back counts as motion
            let switch = !quiet && n - switched > 8 && rng.below(20) == 0;
            if switch {
                on = (on + 1 + rng.below(3)) % 4;
                switched = n;
            }
            type_a_key(&mut rng, &mut screens[on]);
            let p = &screens[on];
            let mut map = unchanged(p, &last);
            last.clone_from(&p.y);
            let opts = EncodeOptions {
                pts_ms: n * 33,
                force_keyframe: n == 0 || n == 7000,
                static_mbs: Some(&mut map),
                ..Default::default()
            };
            for au in enc.encode(&p.view(), opts).unwrap() {
                if stored {
                    decoder.unit(&au.data);
                }
                switches += if switch { au.data.len() } else { 0 };
                stream.extend_from_slice(&au.data);
            }
        }
        (stream, switches, decoder.offers)
    };
    let (_, plain, _) = run(false);
    let (stream, kept, offers) = run(true);
    assert!(offers > 50, "{offers} offers");
    assert!(3 * kept < plain, "{kept} vs {plain} bytes on switches");
    if !without_ffmpeg("a_return_to_a_kept_screen_takes_few_bytes") {
        assert_eq!(decode_as(&stream, Codec::H264).1, 9500);
    }
}

/// `set_rate` and the paint-over reconfigure x264 from the parameters it was opened with, where
/// the preset has one reference.
#[test]
fn kept_screens_outlast_rate_changes_and_paint_overs() {
    const W: usize = 320;
    const H: usize = 192;
    for (max_kbps, threads) in [(0, 1), (8000, 1), (8000, 2)] {
        let mut cfg = config(Backend::X264, W as u32, H as u32, max_kbps);
        cfg.threads = threads;
        let run = |stored: bool| {
            let mut rng = Random(5);
            let mut screens = screens(&mut rng, W, H);
            let mut enc = X264::open(&cfg, stored).unwrap();
            let (mut decoder, mut stream) = (Decoder::default(), Vec::new());
            let (mut coded, mut last, mut returns) = (Vec::new(), Vec::new(), Vec::new());
            let mut passes = 0;
            for n in 0..240 {
                // twelve pictures on a screen, the last four of them still
                let (visit, step) = (n / 12, n % 12);
                let on = visit % 2;
                if (1..8).contains(&step) {
                    type_a_key(&mut rng, &mut screens[on]);
                }
                if step == 5 {
                    let quality = [20.0, 30.0, 24.0][visit % 3];
                    let kbps = max_kbps * [2, 1, 3][visit % 3] / 2;
                    enc.set_rate(RateConfig::new(quality, kbps, 30)).unwrap();
                }
                let refine = (step >= 9).then(|| Refine {
                    qp: [20, 16, 12][step - 9],
                    max_bytes: None,
                });
                let mut map = unchanged(&screens[on], &last);
                last.clone_from(&screens[on].y);
                let opts = EncodeOptions {
                    pts_ms: n as i64 * 33,
                    force_keyframe: n == 0,
                    static_mbs: Some(&mut map),
                    refine,
                    ..Default::default()
                };
                for au in enc.encode(&screens[on].view(), opts).unwrap() {
                    if stored {
                        decoder.unit(&au.data);
                        assert_eq!(enc.references(), (2, decoder.sps.1 as i32), "picture {n}");
                    }
                    passes += refine.is_some() as usize;
                    if visit > 1 && step == 0 {
                        returns.push(au.data.len());
                    }
                    coded.push(unsafe { digest_image(&enc.coded.unwrap(), W, H) });
                    stream.extend_from_slice(&au.data);
                }
            }
            assert!(passes > 20, "{passes} passes");
            (stream, coded, returns, decoder.offers)
        };
        let (_, _, plain, _) = run(false);
        let (stream, coded, kept, offers) = run(true);
        assert_eq!((plain.len(), kept.len()), (18, 18));
        assert!(offers >= 18, "{offers} offers");
        let small = kept.iter().zip(&plain).all(|(k, p)| 3 * k < *p);
        assert!(small, "returns take {kept:?} bytes, {plain:?} without");
        if without_ffmpeg("kept_screens_outlast_rate_changes_and_paint_overs") {
            continue;
        }
        let mut decoded = Vec::new();
        decode_each(&stream, Codec::H264, |luma, chroma| {
            decoded.push(digest(luma, chroma))
        });
        assert!(decoded == coded, "decodes differently");
    }
}
