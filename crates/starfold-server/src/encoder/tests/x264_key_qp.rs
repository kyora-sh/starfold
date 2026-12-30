use super::x264::X264;
use super::*;
use crate::video::keyframe_rate;

const W: usize = 1920;
const H: usize = 1080;

fn capped(kbps: u32) -> EncoderConfig {
    let mut cfg = config(Backend::X264, W as u32, H as u32, kbps);
    cfg.fps = 60;
    cfg.rate = RateConfig::new(24.0, kbps, 60);
    cfg.best_quality = 24.0;
    cfg
}

/// Text in one corner of a blank page.
fn page(part: usize) -> Picture {
    let mut p = Picture::new(W, H);
    p.y.fill(220);
    p.texture(0, 0, 0, W / part, H / part, 0);
    p
}

/// A key of a settled screen has room to come out sharp. The passes after it start from there:
/// each sharpens the picture, none first aims coarser than it is and sends an empty update.
#[test]
fn x264_every_pass_after_a_sharp_key_sharpens() {
    if without_ffmpeg("x264_every_pass_after_a_sharp_key_sharpens") {
        return;
    }
    let cfg = capped(8000);
    let budget = 8000 * 200 / 8 * 55 / 100;
    let mut s = Refining::sized(open(&cfg).unwrap(), W, H);
    let key = |s: &mut Refining| {
        s.enc.set_rate(keyframe_rate(24.0, 8000, 60)).unwrap();
        assert!(s.step(true, None).1);
        s.enc.set_rate(cfg.rate).unwrap();
    };
    s.pic = page(6);
    key(&mut s);
    for _ in 0..10 {
        s.step(false, None);
    }
    for _ in 0..40 {
        s.pass(12, Some(budget * 5));
    }
    key(&mut s);
    let mut prev = s.psnr();
    for qp in [20, 16, 12] {
        let (n, key) = s.pass(qp, Some(budget));
        let at = format!("qp {qp}: {n} bytes, {prev:.2} dB before");
        assert!(!key && n > 1024 && n <= 2 * budget, "{at}");
        assert!(s.psnr() > prev + 1.0, "{at}, {:.2} after", s.psnr());
        prev = s.psnr();
    }
}

/// The QP in the header of a key's first slice: what x264 planned the picture at.
fn planned_qp(au: &[u8]) -> i32 {
    let nal = |t| rbsp(nal_units(au).find(|n| nal_type(n) == t).unwrap());
    let sps = nal_units(au).find(|n| nal_type(n) == NAL_SPS).unwrap();
    let frame_num = parse_sps(sps).references.0;
    let (pps, slice) = (nal(8), nal(5));
    let skip = |r: &mut Bits, n| {
        for _ in 0..n {
            r.ue();
        }
    };
    let mut r = Bits { d: &pps, pos: 0 };
    skip(&mut r, 2);
    r.bits(2);
    skip(&mut r, 3);
    r.bits(3);
    let init = 26 + r.se();
    let mut r = Bits { d: &slice, pos: 0 };
    skip(&mut r, 3);
    r.bits(frame_num);
    r.ue();
    r.bits(2);
    init + r.se()
}

/// A key the rate buffer has no room for comes out coarser than x264 planned it, in some places
/// more than in others, and each block counts as that: those that count as coarser look worse.
/// Without a cap plan and picture agree. How far apart the blocks end up differs from run to run
/// with several slices, so only one thread is held to a margin there.
#[test]
fn x264_a_key_counts_at_the_qps_it_was_coded_at() {
    if without_ffmpeg("x264_a_key_counts_at_the_qps_it_was_coded_at") {
        return;
    }
    let pic = page(2);
    let key = |kbps, threads| {
        let mut cfg = capped(kbps);
        cfg.threads = threads;
        let mut enc = X264::new(&cfg).unwrap();
        enc.set_rate(keyframe_rate(24.0, kbps, 60)).unwrap();
        let au = encode_one(&mut enc, &pic, 0, true).remove(0);
        (au.data.to_vec(), enc.sharpness.qp.clone())
    };
    for threads in [1, 4] {
        let (au, qps) = key(16_000, threads);
        let (low, high) = (*qps.iter().min().unwrap(), *qps.iter().max().unwrap());
        let plan = planned_qp(&au);
        assert!(
            high as i32 >= plan + 4 && low < high,
            "{threads} thread(s): planned {plan}, counts as {low} to {high}"
        );
        let luma = decode_as(&au, Codec::H264).2;
        let error = |coarse: bool| {
            let (mut sum, mut n) = (0.0, 0);
            for y in 0..H / 2 {
                for x in 0..W / 2 {
                    if (qps[y / 16 * W.div_ceil(16) + x / 16] > (low + high) / 2) == coarse {
                        sum += (luma[y * W + x] as f64 - pic.y[y * W + x] as f64).powi(2);
                        n += 1;
                    }
                }
            }
            sum / n as f64
        };
        let (coarse, fine) = (error(true), error(false));
        assert!(
            threads > 1 || coarse > 1.5 * fine,
            "{threads} thread(s): mean squared error {coarse:.1} and {fine:.1}"
        );
        let (au, qps) = key(0, threads);
        let plan = planned_qp(&au) as u8;
        assert!(qps.iter().all(|&q| q == plan), "{threads} thread(s)");
    }
}

/// x264 codes a still block again, at the moving frame's QP, where the ones to its left and above
/// moved. It counts as that; the rest of the still picture stays as sharp as it was.
#[test]
fn x264_a_still_block_coded_again_counts_at_its_new_qp() {
    let mut enc = X264::new(&capped(0)).unwrap();
    let mut pic = page(1);
    let mut frame = |pic: &Picture, n: i64, refine, map: Option<&mut [u8]>| {
        let opts = EncodeOptions {
            pts_ms: n * 16,
            force_keyframe: n == 0,
            static_mbs: map,
            refine,
            ..Default::default()
        };
        assert!(!enc.encode(&pic.view(), opts).unwrap().is_empty());
        enc.sharpness.qp.clone()
    };
    frame(&pic, 0, None, None);
    let pass = Refine {
        qp: 12,
        max_bytes: None,
    };
    let sharp = frame(&pic, 1, Some(pass), None);
    assert!(sharp.iter().all(|&q| q <= 12));
    let (cols, corner) = (W / 16, (10, 20));
    let still = |i: usize| i % cols >= corner.0 && i / cols >= corner.1;
    let mut map: Vec<u8> = (0..sharp.len()).map(|i| still(i) as u8).collect();
    pic.texture(0, 0, 0, W, corner.1 * 16, 16);
    pic.texture(0, 0, corner.1 * 16, corner.0 * 16, H, 16);
    let qps = frame(&pic, 2, None, Some(&mut map));
    for (i, &q) in qps.iter().enumerate() {
        let (x, y) = (i % cols, i / cols);
        match still(i) {
            false => assert!((13..52).contains(&q), "{x}, {y}: {q}"),
            true if (x, y) == corner => assert!((13..52).contains(&q), "{x}, {y}: {q}"),
            true => assert!(q <= 12, "{x}, {y}: {q}"),
        }
    }
}
