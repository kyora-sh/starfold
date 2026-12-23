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

/// A key the rate buffer has no room for comes out coarser than x264 planned it, and counts as
/// that. Without a cap plan and picture agree.
#[test]
fn x264_a_key_counts_at_the_qp_it_was_coded_at() {
    let key = |kbps| {
        let mut enc = X264::new(&capped(kbps)).unwrap();
        enc.set_rate(keyframe_rate(24.0, kbps, 60)).unwrap();
        let au = encode_one(&mut enc, &page(2), 0, true).remove(0);
        (planned_qp(&au.data), enc.sharpness.likely[0] as i32)
    };
    let (plan, coded) = key(16_000);
    assert!(coded >= plan + 4, "planned {plan}, counts as {coded}");
    let (plan, coded) = key(0);
    assert_eq!(plan, coded);
}

/// Equal QPs can average a rounding error above themselves, which is no step coarser.
#[test]
fn x264_a_rounding_error_is_no_step() {
    let counts = |avg| {
        let mut pic: x264::ffi::x264_picture_t = unsafe { std::mem::zeroed() };
        pic.f_qp_avg = avg;
        x264::coded_qp(&pic)
    };
    assert_eq!(counts(21.0), 21);
    assert_eq!(counts(21.000002), 21);
    assert_eq!(counts(21.4), 22);
    assert_eq!(counts(50.000002), 50);
    assert_eq!(counts(51.0), 52);
}
