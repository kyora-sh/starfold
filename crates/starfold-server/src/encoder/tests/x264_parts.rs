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

/// A pass as the server plans it on a link of `kbps`.
fn planned(kbps: u32) -> Refine {
    Refine {
        qp: 12,
        max_bytes: Some(kbps as usize * 200 / 8 * 55 / 100),
    }
}

fn text() -> Picture {
    let mut p = Picture::new(W, H);
    p.texture(0, 0, 0, W, H, 0);
    p
}

/// A page of random letters, 5 by 7 dots in cells of 8 by 16, that shares nothing with that of
/// another seed.
fn letters(seed: u32) -> Picture {
    let mut p = Picture::new(W, H);
    for (i, v) in p.y.iter_mut().enumerate() {
        let (x, y) = (i % W, i / W);
        let (dot, line) = (x % 8, y % 16 / 2);
        let mut h = seed ^ (x / 8 + y / 16 * (W / 8)) as u32;
        for _ in 0..2 {
            h = (h ^ (h >> 15)).wrapping_mul(0x85eb_ca6b);
            h = (h ^ (h >> 13)).wrapping_mul(0xc2b2_ae35);
        }
        let ink = dot < 5 && line < 7 && h.rotate_right((line * 5 + dot) as u32) & 1 != 0;
        *v = if ink { 30 } else { 220 };
    }
    p
}

/// A page of text needs far more than a slow link carries in one go. It comes in passes that
/// each keep to their budget once the first has shown what text costs, and ends as sharp as
/// without a cap.
#[test]
fn x264_a_page_too_large_for_a_slow_link_sharpens_in_parts() {
    if without_ffmpeg("x264_a_page_too_large_for_a_slow_link_sharpens_in_parts") {
        return;
    }
    let settle = |kbps: u32| {
        let cfg = capped(kbps);
        let mut s = Refining::sized(open(&cfg).unwrap(), W, H);
        s.pic = text();
        s.enc.set_rate(keyframe_rate(24.0, kbps, 60)).unwrap();
        assert!(s.step(true, None).1);
        s.enc.set_rate(cfg.rate).unwrap();
        let r = match kbps {
            0 => FINEST,
            _ => planned(kbps),
        };
        let mut passes = 0;
        while s.enc.refinable(r.qp) {
            let (n, key) = s.step(false, Some(r));
            assert!(!key && n > 0, "pass {passes}: {n} bytes");
            assert!(
                passes == 0 || r.max_bytes.is_none_or(|m| n <= 2 * m),
                "pass {passes}: {n} bytes"
            );
            passes += 1;
            assert!(passes < 200, "not settled");
        }
        (s.psnr(), passes)
    };
    let ((slow, passes), (free, _)) = (settle(1000), settle(0));
    assert!(passes > 1);
    assert!(
        slow > free - 0.5,
        "{slow:.2} dB after {passes} passes, {free:.2} uncapped"
    );
}

/// Someone reads page after page. What the last steps on one cost says little about the first
/// ones on the next, and the pass that follows a turn keeps to its budget all the same, also with
/// the two threads a server with four CPUs or more gives x264.
#[test]
fn x264_the_first_pass_over_a_new_page_keeps_to_its_budget() {
    for (kbps, threads) in [(2000, 1), (8000, 1), (2000, 2), (8000, 2)] {
        let mut cfg = capped(kbps);
        cfg.threads = threads;
        let mut s = Refining::sized(open(&cfg).unwrap(), W, H);
        for page in 0..4 {
            s.pic = letters(page << 20);
            s.step(page == 0, None);
            let budget = planned(kbps).max_bytes.unwrap();
            let (first, _) = s.step(false, Some(planned(kbps)));
            assert!(
                page == 0 || (budget / 4..budget * 3 / 2).contains(&first),
                "{kbps}, {threads} threads, page {page}: {first} of {budget} bytes"
            );
            while s.enc.refinable(12) {
                s.step(false, Some(planned(kbps)));
            }
        }
    }
}

const FINEST: Refine = Refine {
    qp: 12,
    max_bytes: None,
};

/// What a pass leaves out keeps its pixels, luma and chroma, until a later one takes it. x264
/// codes one again where the skip vector isn't zero, and that never makes it coarser.
#[test]
fn x264_a_block_left_out_of_a_pass_keeps_its_pixels() {
    if without_ffmpeg("x264_a_block_left_out_of_a_pass_keeps_its_pixels") {
        return;
    }
    const W: usize = 640;
    const H: usize = 368;
    let block = |p: &[u8], i: usize| {
        let (x, y) = (i % (W / 16) * 16, i / (W / 16) * 16);
        let luma = (y..(y + 16).min(H)).flat_map(|y| &p[y * W + x..][..16]);
        let chroma = [W * H, W * H * 5 / 4].into_iter().flat_map(|plane| {
            (y / 2..((y + 16) / 2).min(H / 2))
                .flat_map(move |y| &p[plane + y * W / 2 + x / 2..][..8])
        });
        luma.chain(chroma).copied().collect::<Vec<u8>>()
    };
    for threads in [1, 2] {
        let mut cfg = capped(200);
        (cfg.width, cfg.height, cfg.threads) = (W as u32, H as u32, threads);
        let mut enc = X264::new(&cfg).unwrap();
        let mut pic = Picture::new(W, H);
        pic.texture(0, 0, 0, W, H, 0);
        for (i, (u, v)) in pic.u.iter_mut().zip(&mut pic.v).enumerate() {
            (*u, *v) = (90 + (i / 3 % 70) as u8, 200 - (i / 5 % 90) as u8);
        }
        let source = [&pic.y[..], &pic.u, &pic.v].concat();
        let (mut stream, mut held) = (Vec::new(), Vec::new());
        while held.is_empty() || enc.refinable(12) {
            let key = held.is_empty();
            let opts = EncodeOptions {
                pts_ms: held.len() as i64 * 33,
                force_keyframe: key,
                refine: (!key).then(|| planned(200)),
                ..Default::default()
            };
            let units = enc.encode(&pic.view(), opts).unwrap();
            assert!(!units.is_empty());
            stream.extend(units.into_iter().flat_map(|u| u.data.to_vec()));
            held.push(enc.sharpness.held().unwrap().to_vec());
            assert!(held.len() < 200, "not settled");
        }
        assert!(enc.sharpness.qp.iter().all(|&q| q <= 12));
        let mut shown: Vec<Vec<u8>> = Vec::new();
        decode_each(&stream, Codec::H264, |y, uv| shown.push([y, uv].concat()));
        assert_eq!(shown.len(), held.len());
        let error = |a: &[u8], b: &[u8]| -> u32 {
            let pairs = a.iter().zip(b);
            pairs
                .map(|(&a, &b)| (a as i32 - b as i32).pow(2) as u32)
                .sum()
        };
        let (mut left, mut coded) = (0, 0);
        for (n, held) in held.iter().enumerate().skip(1) {
            for i in (0..held.len()).filter(|&i| held[i]) {
                left += 1;
                let [before, after] = [n - 1, n].map(|n| block(&shown[n], i));
                if before != after {
                    coded += 1;
                    let source = block(&source, i);
                    let [was, is] = [before, after].map(|b| error(&b, &source));
                    assert!(is <= was, "pass {n}, block {i}: {is} from {was}");
                }
            }
        }
        eprintln!("{threads} thread(s): {coded} of {left} coded again");
        assert!(left > 0 && coded * 100 < left);
    }
}
