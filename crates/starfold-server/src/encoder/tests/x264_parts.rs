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

/// Lines of words over the left two thirds of a page, scrolled down by `top` rows.
fn lines(top: usize) -> Picture {
    let hash = |n: usize| {
        let mut h = n as u32;
        for _ in 0..2 {
            h = (h ^ (h >> 15)).wrapping_mul(0x85eb_ca6b);
            h = (h ^ (h >> 13)).wrapping_mul(0xc2b2_ae35);
        }
        h ^ (h >> 16)
    };
    let mut p = Picture::new(W, H);
    for (i, v) in p.y.iter_mut().enumerate() {
        let (x, y) = (i % W, i / W + top);
        let (dot, line, row, col) = (x % 8, y % 24 / 2, y / 24, x / 8);
        let cell = row * 256 + col;
        let letter = hash(hash(cell) as usize % 60 + 1000);
        let written = row % 5 != 0
            && (4..60 + hash(row) as usize % 100).contains(&col)
            && !hash(cell + 7).is_multiple_of(6);
        let ink = dot < 6 && line < 8 && letter.rotate_right((line * 6 + dot) as u32) & 1 != 0;
        *v = if written && ink { 30 } else { 250 };
    }
    p
}

/// A page nothing of which was on screen before, as a link of `kbps` first shows it.
fn turned(kbps: u32) -> Refining {
    let mut s = Refining::sized(open(&capped(kbps)).unwrap(), W, H);
    s.step(false, None);
    s.pic = letters(1 << 20);
    assert!(!s.step(false, None).1);
    s
}

/// A page of text needs far more than a slow link carries in one go. It comes in passes that
/// each keep to their budget once the first has shown what text costs, and ends about as sharp as
/// without a cap. The 0.8 dB are for this pattern: only a pass far over its budget, which the limit
/// rules out, brought it closer.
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
        slow > free - 0.8,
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

/// Codes `pic` as picture `n` of `stream`, and says how many bytes that took.
#[cfg(x264_held)]
fn coded(
    enc: &mut X264,
    pic: &Picture,
    n: usize,
    refine: Option<Refine>,
    stream: &mut Vec<u8>,
) -> usize {
    let opts = EncodeOptions {
        pts_ms: n as i64 * 33,
        refine,
        ..Default::default()
    };
    let units = enc.encode(&pic.view(), opts).unwrap();
    assert_eq!(units.iter().any(|u| u.keyframe), n == 0);
    let before = stream.len();
    units.iter().for_each(|u| stream.extend_from_slice(&u.data));
    stream.len() - before
}

/// A page that is nearly blank above and full of letters below. What the upper part costs says
/// nothing about the lower one, and still no pass goes past its budget by more than a few blocks,
/// with one thread or two. None is left behind.
#[test]
#[cfg(x264_held)]
fn x264_no_pass_takes_more_than_it_may() {
    let mut page = letters(1);
    for (i, v) in page.y[..W * H / 2].iter_mut().enumerate() {
        if i % W > 64 || i / W % 64 > 16 {
            *v = 220;
        }
    }
    for (kbps, threads) in [(1000, 1), (2000, 1), (8000, 1), (2000, 2)] {
        let mut cfg = capped(kbps);
        cfg.threads = threads;
        let mut enc = X264::new(&cfg).unwrap();
        let mut stream = Vec::new();
        coded(&mut enc, &Picture::new(W, H), 0, None, &mut stream);
        coded(&mut enc, &page, 1, None, &mut stream);
        let budget = planned(kbps).max_bytes.unwrap();
        let mut n = 2;
        while enc.refinable(12) {
            let bytes = coded(&mut enc, &page, n, Some(planned(kbps)), &mut stream);
            assert!(
                bytes <= budget + 500 * threads as usize,
                "{kbps}, {threads} threads, pass {}: {bytes} of {budget} bytes",
                n - 2
            );
            n += 1;
            assert!(n < 400, "{kbps}: never done");
        }
        assert!(enc.sharpness.qp.iter().all(|&q| q <= 12), "{kbps}");
        if !without_ffmpeg("x264_no_pass_takes_more_than_it_may") {
            let (_, pictures, luma) = decode_as(&stream, Codec::H264);
            assert_eq!(pictures, n);
            let db = luma_psnr(&luma, W, &page);
            assert!(db > 52.0, "{kbps}, {threads} threads: ends at {db:.2} dB");
        }
    }
}

/// However little a pass may take, even less than its headers, it takes a block. The ones that are
/// sharp already don't use it up. No pass makes the picture worse, and it ends sharp.
#[test]
#[cfg(x264_held)]
fn x264_a_pass_always_takes_a_block() {
    const W: usize = 256;
    const H: usize = 128;
    let mut page = Picture::new(W, H);
    page.texture(0, 0, 0, W, H, 0);
    for threads in [1, 2] {
        let mut cfg = capped(200);
        (cfg.width, cfg.height, cfg.threads) = (W as u32, H as u32, threads);
        let mut enc = X264::new(&cfg).unwrap();
        let mut stream = Vec::new();
        coded(&mut enc, &page, 0, None, &mut stream);
        let least = Refine {
            qp: 12,
            max_bytes: Some(1),
        };
        let mut n = 1;
        while enc.refinable(12) {
            let before = enc.sharpness.qp.clone();
            coded(&mut enc, &page, n, Some(least), &mut stream);
            let closer = enc.sharpness.qp.iter().zip(&before).any(|(a, b)| a < b);
            assert!(closer, "{threads} threads, pass {n}");
            n += 1;
        }
        assert!(enc.sharpness.qp.iter().all(|&q| q <= 12));
        if !without_ffmpeg("x264_a_pass_always_takes_a_block") {
            let mut db = Vec::new();
            decode_each(&stream, Codec::H264, |y, _| db.push(luma_psnr(y, W, &page)));
            assert!(db.is_sorted(), "{threads} threads: {db:.2?}");
            let (first, last) = (db[0], db[n - 1]);
            assert!(last > 48.0, "{threads} threads: {first:.2} -> {last:.2} dB");
        }
    }
}

/// A page turned on a slow link is too coarse to read until passes that aim no finer have made
/// it readable, and they take far less than the whole way.
#[test]
fn x264_says_when_a_page_can_be_read() {
    if without_ffmpeg("x264_says_when_a_page_can_be_read") {
        return;
    }
    let read = |kbps: u32, qp: u8| {
        let mut s = turned(kbps);
        assert_eq!(s.enc.coarse(32), Some(true), "{:.1} dB", s.psnr());
        let (mut bytes, before) = (0, s.psnr());
        assert!(!s.enc.legible(32));
        while s.enc.coarse(qp) == Some(true) {
            let r = Refine {
                qp,
                ..planned(kbps)
            };
            bytes += s.step(false, Some(r)).0;
            assert!(bytes < 8 << 20, "never readable");
        }
        assert!(s.enc.legible(qp));
        (s.psnr(), before, bytes)
    };
    for kbps in [2000, 8000] {
        let ((rough, before, few), (_, _, all)) = (read(kbps, 32), read(kbps, 12));
        assert!(rough > before + 8.0, "{kbps}: {before:.1} -> {rough:.1} dB");
        assert!(few * 4 < all * 3, "{kbps}: {few} of {all} bytes");
    }
}

/// What moved counts at the QP it came out at. A sharp page that scrolls can still be read, and x264
/// says so. Whenever it does, every line of the page can be, on links that hold the page sharp and on
/// ones that don't.
#[test]
fn x264_says_whether_a_page_can_be_read_while_it_scrolls() {
    if without_ffmpeg("x264_says_whether_a_page_can_be_read_while_it_scrolls") {
        return;
    }
    for (kbps, by, readable) in [(8000, 16, 5..=8), (2000, 16, 1..=7), (1000, 48, 0..=0)] {
        let mut s = Refining::sized(open(&capped(kbps)).unwrap(), W, H);
        s.pic = lines(0);
        s.step(true, None);
        while s.enc.refinable(12) {
            s.step(false, Some(planned(kbps)));
        }
        let first = s.frames;
        let mut said = Vec::new();
        for step in 1..=8 {
            s.pic = lines(step * by);
            assert!(s.step(false, None).0 > 0);
            said.push((s.pic.clone(), s.enc.coarse(32)));
        }
        let mut n = 0usize;
        let mut worst = Vec::new();
        decode_each(&s.stream, Codec::H264, |y, _| {
            if let Some((pic, _)) = n.checked_sub(first).and_then(|i| said.get(i)) {
                let bands = (0..H).step_by(16).map(|top| band_psnr(y, pic, top));
                worst.push(bands.fold(f64::MAX, f64::min));
            }
            n += 1;
        });
        let says: Vec<_> = said.iter().map(|(_, coarse)| *coarse).collect();
        let at = format!("{kbps} kbit/s, by {by}: too coarse {says:?}, worst line {worst:.0?}");
        assert_eq!(worst.len(), said.len(), "{at}");
        let fine = says.iter().filter(|&&c| c == Some(false)).count();
        assert!(readable.contains(&fine), "{at}");
        for (says, worst) in says.iter().zip(&worst) {
            assert!(*says == Some(true) || *worst > 30.0, "{at}");
        }
    }
}

/// The luma PSNR of the 16 rows from `top` on, or of those the page still has.
fn band_psnr(y: &[u8], pic: &Picture, top: usize) -> f64 {
    let rows = top * W..(top + 16).min(H) * W;
    let error = (y[rows.clone()].iter().zip(&pic.y[rows.clone()]))
        .map(|(&a, &b)| (a as f64 - b as f64).powi(2))
        .sum::<f64>();
    10.0 * (255.0f64.powi(2) * rows.len() as f64 / error.max(1.0)).log10()
}

/// A page that went out sharp can still be read after a picture that doesn't say what moved.
#[test]
fn x264_the_next_picture_leaves_a_sharp_page_readable() {
    if without_ffmpeg("x264_the_next_picture_leaves_a_sharp_page_readable") {
        return;
    }
    let mut cfg = capped(0);
    (cfg.rate.quality, cfg.best_quality) = (12.0, 12.0);
    let mut s = Refining::sized(open(&cfg).unwrap(), W, H);
    s.pic = text();
    assert!(s.step(true, None).1);
    assert!(s.enc.legible(32));
    assert!(!s.step(false, None).1);
    assert!(s.enc.legible(32));
}

/// On a page a slow link left coarse a frame sharpens still blocks too. What input changed goes out
/// without that, and passes sharpen the rest later.
#[test]
fn x264_an_answer_leaves_what_is_still_as_it_is() {
    if without_ffmpeg("x264_an_answer_leaves_what_is_still_as_it_is") {
        return;
    }
    let run = |answer| {
        let mut s = turned(8000);
        let before = s.psnr();
        let mut still = vec![1; W.div_ceil(16) * H.div_ceil(16)];
        still[..4].fill(0);
        s.map = Some(still);
        s.answer = answer;
        s.pic.texture(0, 0, 0, 64, 16, 8);
        let (bytes, _) = s.step(false, None);
        (bytes, s.psnr() - before)
    };
    let (alone, usual) = (run(true), run(false));
    assert!(alone.0 * 4 < usual.0, "{alone:?}, {usual:?}");
    assert!(alone.1.abs() < 0.05, "{alone:?}, {usual:?}");
    assert!(usual.1 > 0.2, "{alone:?}, {usual:?}");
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

/// A page scrolls, and after every step a pass finds nothing left to sharpen. The next step is coded
/// as if there had been none: the vectors it predicts its motion from are those of the last step.
#[test]
fn x264_a_pass_between_scroll_steps_leaves_the_motion_to_the_next() {
    let scroll = |passes: bool| {
        let mut enc = X264::new(&capped(2000)).unwrap();
        let mut pts = 0;
        let mut step = |enc: &mut X264, pic: &Picture, ms: i64, refine: Option<Refine>| {
            let still = |b: usize| refine.is_some() || b % W.div_ceil(16) == W / 16 - 1;
            let mut map: Vec<u8> = (0..W.div_ceil(16) * H.div_ceil(16))
                .map(|b| still(b) as u8)
                .collect();
            pts += ms;
            let opts = EncodeOptions {
                pts_ms: pts,
                static_mbs: Some(&mut map),
                refine,
                ..Default::default()
            };
            let aus = enc.encode(&pic.view(), opts).unwrap();
            aus.iter().map(|a| a.data.len()).sum::<usize>()
        };
        step(&mut enc, &lines(0), 67, None);
        while enc.refinable(12) {
            step(&mut enc, &lines(0), 67, Some(planned(2000)));
        }
        let mut bytes = Vec::new();
        for n in 1..=10 {
            let page = lines(n * 48);
            bytes.push(step(&mut enc, &page, if passes { 34 } else { 67 }, None));
            if passes {
                enc.sharpness.qp.fill(52);
                let coarser = Refine {
                    qp: 45,
                    max_bytes: Some(4096),
                };
                let pass = step(&mut enc, &page, 33, Some(coarser));
                assert!((1..100).contains(&pass), "a pass of {pass} bytes");
            }
        }
        bytes
    };
    assert_eq!(scroll(true), scroll(false));
}

/// Passes sharpen a page in parts between the steps of a scroll. Decoders show every picture as
/// x264 does.
#[test]
fn x264_a_scroll_among_passes_decodes_as_it_was_coded() {
    if without_ffmpeg("x264_a_scroll_among_passes_decodes_as_it_was_coded") {
        return;
    }
    let mut enc = X264::new(&capped(8000)).unwrap();
    let (mut pts, mut stream, mut coded, mut large) = (0, Vec::new(), Vec::new(), 0);
    let mut show = |page: &Picture, refine: Option<Refine>| {
        let mut map = vec![refine.is_some() as u8; W.div_ceil(16) * H.div_ceil(16)];
        pts += 17;
        let opts = EncodeOptions {
            pts_ms: pts,
            static_mbs: Some(&mut map),
            refine,
            ..Default::default()
        };
        for au in enc.encode(&page.view(), opts).unwrap() {
            large += (refine.is_some() && au.data.len() > 1000) as usize;
            coded.push(unsafe { x264_kept::digest_image(&enc.coded.unwrap(), W, H) });
            stream.extend_from_slice(&au.data);
        }
    };
    for n in 0..12 {
        show(&lines(n * 48), None);
        for qp in [24, 16] {
            let max_bytes = Some(20_000);
            show(&lines(n * 48), Some(Refine { qp, max_bytes }));
        }
    }
    assert!(large >= 12, "{large} passes that sharpen");
    let mut decoded = Vec::new();
    decode_each(&stream, Codec::H264, |luma, chroma| {
        decoded.push(x264_kept::digest(luma, chroma))
    });
    assert_eq!(decoded, coded);
}
