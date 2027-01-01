//! libaom's paint-over: refinement frames that re-code a still picture, and the references
//! that keep its rate control on the stream's own frames.

use super::super::aom::{
    as_qp, quantizer, references, screen_hash, Aom, Plan, Screen, Screens, SCREENS,
};
use super::*;
use std::os::raw::c_int;

const W: usize = 640;
const H: usize = 384;
const FINE: Refine = Refine {
    qp: 12,
    max_bytes: None,
};

struct Stream {
    enc: Aom,
    pic: Picture,
    pts: i64,
    interval_ms: i64,
    scrolled: usize,
}

impl Stream {
    fn new(kbps: u32) -> Self {
        let mut s = Self::open(W, H, kbps, 1);
        assert!(s.frame(None) > 0);
        s
    }

    fn open(w: usize, h: usize, kbps: u32, threads: u32) -> Self {
        let cfg = EncoderConfig {
            threads,
            ..config(Backend::Libaom, w as u32, h as u32, kbps)
        };
        Stream {
            enc: Aom::new(&cfg).unwrap(),
            pic: Picture::new(w, h),
            pts: 0,
            interval_ms: 33,
            scrolled: 0,
        }
    }

    fn frame(&mut self, refine: Option<Refine>) -> usize {
        let (n, key) = self.encode(refine, false, None);
        assert!(self.pts == 33 || !key, "a keyframe at {} ms", self.pts);
        n
    }

    /// Bytes out, and whether they are a keyframe.
    fn encode(
        &mut self,
        refine: Option<Refine>,
        force_keyframe: bool,
        static_mbs: Option<&mut [u8]>,
    ) -> (usize, bool) {
        self.pts += self.interval_ms;
        let aus = self
            .enc
            .encode(
                &self.pic.view(),
                EncodeOptions {
                    pts_ms: self.pts,
                    force_keyframe,
                    static_mbs,
                    refine,
                    ..Default::default()
                },
            )
            .unwrap();
        (
            aus.iter().map(|a| a.data.len()).sum(),
            aus.iter().any(|a| a.keyframe),
        )
    }

    /// Shows page `seed`, then sharpens it: the refinement stores it. Bytes of its first frame.
    fn page(&mut self, seed: u32) -> usize {
        self.pic.texture(seed << 29, 0, 0, W, H, 0);
        let n = self.frame(None);
        self.frame(None);
        assert!(self.frame(Some(FINE)) > 0, "page {seed} was not refined");
        n
    }

    /// The mean quantizer and bytes of the last ten of `frames` frames of scrolled text.
    fn scroll(&mut self, frames: usize) -> (f64, f64) {
        let (mut q, mut bytes) = (0.0, 0.0);
        for f in 0..frames {
            self.scrolled += 12;
            self.pic.texture(0, 0, 0, W, H, self.scrolled);
            let n = self.frame(None);
            if f + 10 >= frames {
                q += self.enc.last_quantizer().unwrap() as f64 / 10.0;
                bytes += n as f64 / 10.0;
            }
        }
        (q, bytes)
    }

    /// `frames` frames of full-picture motion, which a capped stream codes coarsely; scrolled
    /// text it codes all but losslessly with its screen-content tools.
    fn play(&mut self, frames: usize) {
        for f in 0..frames {
            self.pic.video(f);
            self.frame(None);
        }
    }

    fn psnr(&mut self) -> f64 {
        luma_psnr(&self.enc.reconstruction().unwrap(), W, &self.pic)
    }

    fn refinable(&self, qp: u8) -> bool {
        self.enc.refinable(qp)
    }
}

#[test]
fn a_refused_rate_change_keeps_the_rate_in_force() {
    let mut s = Stream::new(2000);
    s.enc.cap_quantizer(10).unwrap();
    let before = s.enc.rate_state();
    assert!(s.enc.set_rate(RateConfig::new(40.0, 900, 10)).is_err());
    assert_eq!(s.enc.rate_state(), before);
    s.enc.set_rate(RateConfig::new(5.0, 900, 10)).unwrap();
    assert_eq!(s.enc.rate_state(), (900, 5, 100));
    assert!(s.frame(None) > 0);
}

/// 150 / 75 / 90 ms: a link that drops keeps scroll's tail near x264's (1000 / 500 / 600
/// doubled it).
#[test]
fn the_rate_buffer_is_150_ms() {
    assert_eq!(Stream::new(4000).enc.rate_buffer(), (150, 75, 90));
}

#[test]
fn reference_names_and_refresh_masks_in_both_directions() {
    use Screen::{Back, Store};
    let last = [1, 0, 0, 0, 0, 0, 0];
    let both = [1, 0, 0, 1, 0, 0, 0];
    let golden_only = [0, 0, 0, 1, 0, 0, 0];
    for current in [0, 7] {
        let other = 7 - current;
        for (hold, golden, screen, enabled, source) in [
            (false, None, Screen::None, last, None),
            (false, Some(6), Screen::None, both, Some(6)),
            (true, None, Screen::None, last, None),
            (true, Some(6), Screen::None, both, Some(6)),
            (true, Some(other), Screen::None, both, Some(other)),
            (false, None, Back(4), golden_only, Some(4)),
            (true, None, Back(4), golden_only, Some(4)),
            (false, None, Store(6), golden_only, Some(current)),
        ] {
            let refresh = if hold { other } else { current };
            let plan = Plan {
                current,
                refresh,
                golden,
                screen,
                ..Plan::default()
            };
            let store = screen == Store(6);
            let c = references(store, plan);
            let mut mask = [0; 8];
            mask[refresh] = 1;
            mask[6] = i32::from(store);
            assert_eq!(c.refresh, mask);
            assert_eq!(c.reference, enabled);
            let unused = match (refresh, store) {
                (7, true) => 5,
                (7, false) => 6,
                _ => 7,
            };
            let last2 = if hold { refresh } else { unused };
            let altref = if store { 6 } else { unused };
            let golden = source.unwrap_or(unused);
            assert_eq!(
                c.ref_idx,
                [current, last2, unused, golden, unused, unused, altref].map(|k| k as i32)
            );
            assert_eq!(mask[unused], 0);
            for (slot, &write) in mask.iter().enumerate() {
                assert!(write == 0 || c.ref_idx.contains(&(slot as i32)));
            }
        }
    }
}

#[test]
fn passes_map_onto_libaoms_quantizer() {
    let quantizers: Vec<_> = [0u8, 12, 13, 14, 15, 16, 20, 51].map(quantizer).into();
    assert_eq!(quantizers, [4, 4, 8, 12, 16, 20, 25, 63]);
    for qp in 13..=51u8 {
        assert!(quantizer(qp) > quantizer(qp - 1), "qp {qp}");
    }
    for qp in 12..=51u8 {
        assert_eq!(as_qp(quantizer(qp)), qp as i32, "qp {qp}");
    }
    for q in 0..=63 {
        let qp = as_qp(q);
        assert!(quantizer(qp as u8) >= q, "q {q}");
        assert!(qp == 12 || quantizer(qp as u8 - 1) < q, "q {q}");
    }
}

/// Typing leaves a page that can be read. Motion that a thin link codes coarsely does not, until
/// a pass has sharpened the picture.
#[test]
fn a_page_can_be_read_until_a_thin_link_codes_it_coarsely() {
    let mut s = Stream::open(W, H, 20_000, 1);
    s.pic.texture(0, 0, 0, W, H, 0);
    s.frame(None);
    assert!(s.enc.legible(32));
    for i in 0..5 {
        s.pic.texture(1 << 29, 16 * i, 0, 16 * (i + 1), 16, 0);
        let mut still = vec![1; W / 16 * (H / 16)];
        still[i] = 0;
        assert!(s.encode(None, false, Some(&mut still)).0 > 0);
        assert!(s.enc.legible(32), "letter {i}");
    }

    let mut s = Stream::open(W, H, 8000, 1);
    s.enc.cap_quantizer(30).unwrap();
    s.play(5);
    assert!(s.enc.legible(32), "motion that is never coarse");

    let mut s = Stream::new(300);
    s.play(30);
    let q = s.enc.last_quantizer().unwrap();
    assert!(as_qp(q) > 32 && !s.enc.legible(32), "quantizer {q}");
    assert!(s.frame(Some(FINE)) > 0);
    assert!(s.enc.legible(32));
}

/// However coarse the pictures, what they take along stays sharp: libaom only smooths a few edges
/// there, on faint text as well.
#[test]
fn coarse_pictures_leave_what_they_take_along_readable() {
    let blocks = W * H / 256;
    let along: Vec<u8> = (0..blocks).map(|i| (i > 0) as u8).collect();
    for (told, faint) in [(true, 1), (true, 12), (false, 1)] {
        let mut s = Stream::open(W, H, 20_000, 1);
        let page = |s: &mut Stream, letter: u32| {
            s.pic.texture(0, 0, 0, W, H, 0);
            s.pic.texture(letter << 29, 0, 0, 16, 16, 0);
            s.pic
                .y
                .iter_mut()
                .for_each(|y| *y = 220 - (220 - *y) / faint);
        };
        page(&mut s, 0);
        s.frame(None);
        s.enc.set_rate(RateConfig::new(50.0, 1000, 30)).unwrap();
        for letter in 1..6 {
            page(&mut s, letter);
            s.pts += s.interval_ms;
            let mut still = vec![0; blocks];
            let opts = EncodeOptions {
                pts_ms: s.pts,
                static_mbs: Some(&mut still),
                along: told.then_some(&along),
                ..Default::default()
            };
            assert!(!s.enc.encode(&s.pic.view(), opts).unwrap().is_empty());
            let q = s.enc.last_quantizer().unwrap();
            assert!(as_qp(q) > 32, "quantizer {q}");
        }
        let shown = s.enc.reconstruction().unwrap();
        let off = |t: usize| {
            let (x, y) = (t % (W / 64) * 64, t / (W / 64) * 64);
            let tile = (y..y + 64).flat_map(|y| (x..x + 64).map(move |x| y * W + x));
            let off = tile.map(|i| (s.pic.y[i] as f64 - shown[i] as f64).powi(2));
            off.sum::<f64>() / 4096.0
        };
        let worst = (1..blocks / 16).map(off).fold(0.0, f64::max);
        assert!(worst < 6.5, "{worst:.2} is less than 40 dB, faint {faint}");
        assert_eq!(s.enc.legible(32), told);
    }
}

#[test]
fn a_still_picture_is_sharp_after_one_pass_whose_budget_fits() {
    let mut s = Stream::new(1000);
    s.play(30);
    s.frame(None);
    s.frame(None);
    let still = s.psnr();
    assert!(s.refinable(20));
    let n = s.frame(Some(FINE));
    let psnr = s.psnr();
    eprintln!("one pass: {n} bytes, {psnr:.2} dB (still {still:.2})");
    assert!(n > 0);
    assert!(psnr >= still + 3.0, "{psnr:.2} from {still:.2}");
    assert_eq!(s.enc.last_quantizer().unwrap(), 4);
    for qp in [20u8, 16, 12] {
        assert!(!s.refinable(qp), "qp {qp}");
        let n = s.frame(Some(Refine {
            qp,
            max_bytes: None,
        }));
        assert_eq!(n, 0, "qp {qp}");
    }
    assert!((s.psnr() - psnr).abs() < 0.01);
}

type Before = fn(&mut Stream);

/// The quantizer of a page after a sharpened one, with what `before` sends between them. By the map
/// the first `changed` rows of blocks changed, and the first `along` only come along.
fn next_page(roomy: bool, before: Before, changed: usize, along: usize) -> c_int {
    let mut s = Stream::new(16_000);
    for page in 1..=3 {
        s.pic.texture(page << 29, 0, 0, W, H, page as usize * 3);
        s.frame(None);
        for qp in [20, 16, 12] {
            s.frame(Some(Refine {
                qp,
                max_bytes: None,
            }));
        }
    }
    before(&mut s);
    s.enc.set_roomy(roomy);
    s.pic.texture(4 << 29, 0, 0, W, H, 12);
    s.pts += 33;
    let blocks = |rows: usize, inside: u8| -> Vec<u8> {
        let row = |r: usize| if r < rows { inside } else { 1 - inside };
        (0..H / 16).flat_map(|r| [row(r); W / 16]).collect()
    };
    let opts = EncodeOptions {
        pts_ms: s.pts,
        static_mbs: Some(&mut blocks(changed, 0)),
        along: Some(&blocks(along, 1)),
        ..Default::default()
    };
    assert!(!s.enc.encode(&s.pic.view(), opts).unwrap().is_empty());
    s.enc.last_quantizer().unwrap()
}

/// libaom codes a page after a few passes at its coarsest quantizer. On a fast link the page can be
/// read at once.
#[test]
fn a_page_after_a_still_screen_can_be_read_at_once_on_a_fast_link() {
    assert_eq!(next_page(false, |_| (), H / 16, 0), 63);
    assert!(next_page(true, |_| (), H / 16, 0) <= 32);
}

/// The quantizers of page `seed` and of the first pass over it, if all of it is too large for one.
/// Then the page is sharpened to the end.
fn turn(s: &mut Stream, seed: u32, roomy: bool) -> (c_int, c_int) {
    s.enc.set_roomy(roomy);
    s.pic.texture(seed << 29, 0, 0, W, H, seed as usize * 3);
    s.frame(None);
    let first = s.enc.last_quantizer().unwrap();
    s.frame(Some(Refine {
        max_bytes: Some(2000),
        ..FINE
    }));
    let pass = s.enc.last_quantizer().unwrap();
    for qp in [20, 16, 12] {
        let max_bytes = None;
        s.frame(Some(Refine { qp, max_bytes }));
    }
    (first, pass)
}

/// A page that came up blurred is sharpened all over first. One that had the ceiling needs no such
/// stop, whatever came before it.
#[test]
fn only_a_page_without_the_ceiling_is_sharpened_all_over_first() {
    let (finest, stop) = (quantizer(12), quantizer(20));
    let mut s = Stream::new(16_000);
    for seed in 1..=3 {
        turn(&mut s, seed, false);
    }
    for (seed, key) in [(4, false), (5, false), (6, true)] {
        if key {
            assert!(s.encode(None, true, None).1);
            s.frame(Some(FINE));
        }
        let (first, pass) = turn(&mut s, seed, true);
        assert!(first <= 32, "page {seed}: {first}");
        assert_eq!(pass, finest, "page {seed}");
        if !key {
            assert_eq!(
                turn(&mut s, seed + 3, false),
                (63, stop),
                "after page {seed}"
            );
        }
    }
}

/// Half a page, blocks that only come along to be sharpened, a page in the middle of motion and one
/// right after a key stay as they were.
#[test]
fn only_a_new_page_after_a_still_screen_gets_a_ceiling() {
    let moves = |s: &mut Stream| {
        s.pic.texture(5 << 29, 0, 0, W, H, 15);
        s.frame(None);
    };
    let key = |s: &mut Stream| assert!(s.encode(None, true, None).1);
    let nothing = |_: &mut Stream| ();
    let cases: [(Before, usize, usize); 4] = [
        (nothing, H / 32, 0),
        (nothing, H / 16, H / 32),
        (moves, H / 16, 0),
        (key, H / 16, 0),
    ];
    for (n, (before, changed, along)) in cases.into_iter().enumerate() {
        let q = next_page(false, before, changed, along);
        assert!(q > 32, "case {n}: {q} says nothing");
        assert_eq!(next_page(true, before, changed, along), q, "case {n}");
    }
}

#[test]
fn the_smallest_budget_still_sharpens_an_area() {
    let mut s = Stream::new(300);
    s.play(30);
    s.frame(None);
    let still = s.psnr();
    let n = s.frame(Some(Refine {
        max_bytes: Some(16),
        ..FINE
    }));
    assert!(n > 0 && s.psnr() > still, "{n} bytes");
}

/// A screen of text that needs far more than a slow link carries in one go comes in passes that
/// each keep to their budget, and ends about as sharp as after a single one: libaom leaves out a
/// little of what is near its QP after the first of them.
#[test]
fn a_picture_too_large_for_a_slow_link_sharpens_in_parts() {
    let mut s = Stream::open(1920, 1080, 1000, 1);
    s.pic.texture(0, 0, 0, 1920, 1080, 0);
    s.frame(None);
    let max_bytes = 1000 * 200 / 8 * 55 / 100;
    let mut passes = 0;
    while s.refinable(12) {
        let n = s.frame(Some(Refine {
            max_bytes: Some(max_bytes),
            ..FINE
        }));
        assert!(n > 0 && n <= 2 * max_bytes, "pass {passes}: {n} bytes");
        passes += 1;
        assert!(passes < 200, "not settled");
    }
    let parts = luma_psnr(&s.enc.reconstruction().unwrap(), 1920, &s.pic);
    let mut s = Stream::open(1920, 1080, 1000, 1);
    s.pic.texture(0, 0, 0, 1920, 1080, 0);
    s.frame(None);
    s.frame(Some(FINE));
    let whole = luma_psnr(&s.enc.reconstruction().unwrap(), 1920, &s.pic);
    assert!(passes > 1);
    assert!(
        parts > whole - 2.0,
        "{parts:.2} dB after {passes} passes, {whole:.2} after one"
    );
}

/// On a page a slow link left coarse a frame sharpens still blocks too. What input changed goes out
/// without that, and passes sharpen the rest later.
#[test]
fn an_answer_leaves_what_is_still_as_it_is() {
    let run = |answer| {
        let mut s = Stream::open(W, H, 1000, 1);
        shade(&mut s.pic, 0, W, H);
        s.frame(None);
        s.frame(Some(Refine {
            max_bytes: Some(6_000),
            ..FINE
        }));
        let before = error(&mut s, 64..H);
        let mut still = vec![1; W * H / 256];
        still[..4].fill(0);
        shade(&mut s.pic, 1, 64, 16);
        s.pts += 33;
        let opts = EncodeOptions {
            pts_ms: s.pts,
            static_mbs: Some(&mut still),
            answer,
            ..Default::default()
        };
        let aus = s.enc.encode(&s.pic.view(), opts).unwrap();
        let bytes: usize = aus.iter().map(|a| a.data.len()).sum();
        let after = error(&mut s, 64..H);
        let shown = s.enc.reconstruction().unwrap();
        let letter = |y: &[u8]| y[8 * W + 8..][..32].to_vec();
        let pairs = letter(&shown).into_iter().zip(letter(&s.pic.y));
        let off = pairs.map(|(a, b)| a.abs_diff(b)).max().unwrap();
        // The next picture may change what the answer left out.
        shade(&mut s.pic, 2, W, H);
        s.frame(None);
        let next = error(&mut s, 64..H);
        assert!(off < 60 && next < 2000.0, "{off} off, then {next:.1}");
        settle(&mut s);
        (bytes, after / before, error(&mut s, 0..H))
    };
    let (alone, usual) = (run(true), run(false));
    assert!(alone.0 * 2 < usual.0, "{alone:?}, {usual:?}");
    assert!((0.95..1.05).contains(&alone.1), "{alone:?}, {usual:?}");
    assert!(alone.2 < usual.2 * 1.1, "{alone:?}, {usual:?}");
}

/// How far rows `rows` of the last frame are from the picture, as a mean squared error.
fn error(s: &mut Stream, rows: std::ops::Range<usize>) -> f64 {
    let shown = s.enc.reconstruction().unwrap();
    let rows = rows.start * W..rows.end * W;
    let pairs = s.pic.y[rows.clone()].iter().zip(&shown[rows.clone()]);
    pairs
        .map(|(&a, &b)| (a as f64 - b as f64).powi(2))
        .sum::<f64>()
        / rows.len() as f64
}

/// Shades that libaom can't keep exactly, over the part of the picture left of `x` and above `y`.
fn shade(p: &mut Picture, seed: usize, x: usize, y: usize) {
    for (r, row) in p.y.chunks_exact_mut(p.w).take(y).enumerate() {
        for (c, v) in row[..x].iter_mut().enumerate() {
            let hash = ((c / 2 + r / 3 * 977 + seed * 7919) as u32).wrapping_mul(0x9e37_79b1);
            *v = 40 + ((c + 2 * r) % 80) as u8 + (hash >> 25) as u8;
        }
    }
}

/// Sharpens the picture on a slow link until nothing is left to do.
fn settle(s: &mut Stream) {
    let max_bytes = 6_000;
    let mut passes = 0;
    while s.refinable(12) {
        let n = s.frame(Some(Refine {
            max_bytes: Some(max_bytes),
            ..FINE
        }));
        assert!(n > 0 && n <= 2 * max_bytes, "pass {passes}: {n} bytes");
        passes += 1;
        assert!(passes < 100, "not settled");
    }
}

/// The frames that carry a change deblock edges all over the picture. The pass after them brings
/// those back too.
#[test]
fn what_is_beside_a_change_stays_sharp() {
    let mut s = Stream::open(W, H, 1000, 1);
    for (r, row) in s.pic.y.as_chunks_mut::<W>().0.iter_mut().enumerate() {
        for (c, v) in row.iter_mut().enumerate() {
            let hash = ((c / 32 + r / 16 * 977) as u32).wrapping_mul(0x9e37_79b1);
            *v = 100 + (hash >> 26) as u8;
        }
    }
    s.frame(None);
    settle(&mut s);
    let before = error(&mut s, 64..H);
    let mut still = vec![1; W * H / 256];
    still[..4].fill(0);
    for seed in 1..=20 {
        shade(&mut s.pic, seed, 64, 16);
        s.encode(None, false, Some(&mut still.clone()));
        settle(&mut s);
    }
    let after = error(&mut s, 64..H);
    assert!(after < 0.1, "{before:.3} before, {after:.3} after");
}

/// The screen that comes back was stored while its lower part was still coarse. That part is
/// the same on the other screen, where it got sharp.
#[test]
fn a_half_sharp_screen_that_comes_back_gets_sharp() {
    let mut s = Stream::open(W, H, 1000, 1);
    shade(&mut s.pic, 0, W, H);
    let first = s.pic.clone();
    s.frame(None);
    let coarse = error(&mut s, 288..H);
    s.frame(Some(Refine {
        max_bytes: Some(6_000),
        ..FINE
    }));
    let mut still = vec![1; W * H / 256];
    still[..W / 16 * 18].fill(0);
    shade(&mut s.pic, 1, W, 288);
    s.encode(None, false, Some(&mut still.clone()));
    settle(&mut s);
    let sharp = error(&mut s, 288..H);
    s.pic = first;
    s.encode(None, false, Some(&mut still));
    assert!(matches!(s.enc.last_screen(), Screen::Back(_)));
    // The coarse part still asks for a pass that stops short of the finest.
    assert!(s.enc.refinable(20));
    settle(&mut s);
    let back = error(&mut s, 288..H);
    assert!(
        back < sharp * 1.1,
        "{back:.3}, on the other screen {sharp:.3}, coarse {coarse:.3}"
    );
}

#[test]
fn motion_after_refinements_keeps_its_quantizer() {
    let mut s = Stream::new(2000);
    let (q, bytes) = s.scroll(40);
    for _ in 0..3 {
        s.frame(None);
        let n = s.frame(Some(Refine {
            qp: 20,
            max_bytes: None,
        }));
        assert!(n > 0, "no refinement went out");
        let (q_after, bytes_after) = s.scroll(40);
        eprintln!("motion q {q:.1} -> {q_after:.1}, bytes {bytes:.0} -> {bytes_after:.0}");
        assert!(q_after <= q + 6.0, "q {q:.1} -> {q_after:.1}");
        assert!(
            bytes_after >= bytes * 0.5 && bytes_after <= bytes * 2.0,
            "bytes {bytes:.0} -> {bytes_after:.0}"
        );
    }
}

// back-to-back GOLDEN refreshes can make motion start coarser, so check recovery
// over frames 21 to 40. with small edits between returns, check all 40 frames.
#[test]
fn motion_after_alternating_returns_keeps_its_quantizer() {
    let motion = |keep: bool, scroll: bool, edits: usize| {
        let mut s = Stream::new(2000);
        if !keep {
            s.enc.stored_screens(false);
        }
        s.interval_ms = 250;
        for i in 1..=40 {
            s.pic.texture((i % 2) << 29, 0, 0, W, H, 0);
            s.frame(None);
            let plan = s.enc.last_plan;
            assert_eq!(plan.current != plan.refresh, keep);
            assert_eq!(plan.golden, (keep && i > 1).then_some(plan.refresh));
            if i < 40 {
                s.interval_ms = 33;
                for edit in 1..=edits {
                    s.pic.texture(0, 0, 0, 16, 16, edit);
                    s.frame(None);
                }
                s.interval_ms = 250 - edits as i64 * 33;
            }
        }
        s.interval_ms = 33;
        let mut q = [0; 2];
        for f in 0..40 {
            if scroll {
                s.pic.texture(0, 0, 0, W, H, (f + 1) * 12);
            } else {
                s.pic.video(f);
            }
            s.frame(None);
            q[f / 20] += s.enc.last_quantizer().unwrap();
        }
        let [first, last] = q.map(|sum| sum as f64 / 20.0);
        let mean = (first + last) / 2.0;
        eprintln!("{edits} edits, scroll {scroll}, kept {keep}, Q1-20 {first:.2}, Q21-40 {last:.2}, Q1-40 {mean:.3}");
        (mean, last)
    };
    for edits in [5, 0] {
        for scroll in [true, false] {
            let (plain, plain_last) = motion(false, scroll, edits);
            let (kept, kept_last) = motion(true, scroll, edits);
            if edits == 0 {
                assert!((kept_last - plain_last).abs() <= 2.0);
            } else {
                assert!(kept <= plain + 1.0);
            }
        }
    }
}

#[test]
fn a_partial_return_preserves_the_sharpened_rows() {
    for (rows, matched) in [(48, 16), (272, 96)] {
        let run = |keep: bool| {
            let mut s = Stream::new(2000);
            if !keep {
                s.enc.stored_screens(false);
            }
            s.pic.texture(1 << 29, 0, 0, W, H, 3);
            s.frame(None);
            assert!(s.frame(Some(FINE)) > 0);
            let mut untouched = Picture::new(W, H - rows);
            untouched.y.copy_from_slice(&s.pic.y[rows * W..]);
            let psnr = |enc: &mut Aom| {
                luma_psnr(&enc.reconstruction().unwrap()[rows * W..], W, &untouched)
            };
            let before = psnr(&mut s.enc);
            s.pic.texture(0, 0, 0, W, matched, 0);
            s.pic.texture(3 << 29, 0, matched, W, rows, 9);
            let mut still = [1; W * H / 256];
            still[..rows * W / 256].fill(0);
            s.interval_ms = 2250;
            let (bytes, key) = s.encode(None, false, Some(&mut still));
            let plan = s.enc.last_plan;
            assert!(!key && bytes > 0);
            assert_eq!(plan.golden, keep.then_some(plan.refresh));
            (bytes, before, psnr(&mut s.enc))
        };
        let (plain, _, _) = run(false);
        let (bytes, before, after) = run(true);
        eprintln!("{rows} rows, plain {plain} bytes, kept {bytes} bytes, untouched {before:.2} -> {after:.2} dB");
        assert!(bytes * 100 <= plain * 102);
        assert!(after >= before - 0.5);
    }
}

#[test]
fn a_refinement_after_a_partial_return_stays_within_budget() {
    let mut s = Stream::new(2000);
    s.pic.video(0);
    s.frame(None);
    s.interval_ms = 250;
    s.pic.texture(1 << 29, 0, 0, W, 16, 0);
    s.frame(None);
    assert!(s.frame(Some(FINE)) > 0);
    s.pic.video(0);
    let mut still = [1; W * H / 256];
    still[..W / 16].fill(0);
    s.interval_ms = 2250;
    s.encode(None, false, Some(&mut still));
    let plan = s.enc.last_plan;
    assert_ne!(plan.current, plan.refresh);
    assert_eq!(plan.golden, None);
    check_refinement_budget(&mut s);
}

fn check_refinement_budget(s: &mut Stream) {
    let budget = 15_000;
    let bytes = s.frame(Some(Refine {
        max_bytes: Some(budget),
        ..FINE
    }));
    eprintln!("refinement after partial return: {bytes} of {budget} bytes");
    assert!((1..=budget).contains(&bytes), "{bytes} bytes");
}

fn small_return(patches: bool, keep: bool) -> (Stream, usize) {
    let (w, h) = (960, 576);
    let mut s = Stream::open(w, h, if patches { 1500 } else { 2000 }, 4);
    s.enc.stored_screens(keep);
    s.enc.photo_keys = !patches;
    s.pic.video(0);
    s.frame(None);
    let mut still = vec![1; w * h / 256];
    for y in [0, 192, 384] {
        for x in (0..w).step_by(if patches { 64 } else { 16 }) {
            s.pic.texture(1 << 29, x, y, x + 16, y + 16, 3);
            still[y / 16 * (w / 16) + x / 16] = 0;
        }
    }
    s.interval_ms = 250;
    s.frame(None);
    assert!(s.frame(Some(FINE)) > 0);
    s.pic.video(0);
    if !patches {
        for y in [192, 384] {
            s.pic.texture(3 << 29, 0, y, w, y + 16, 9);
        }
    }
    s.interval_ms = 2250;
    let (bytes, key) = s.encode(None, false, Some(&mut still));
    assert!(bytes > 0 && !key);
    (s, bytes)
}

#[test]
fn small_bands_preserve_the_sharpened_rows() {
    let (mut plain, baseline) = small_return(false, false);
    let (mut kept, bytes) = small_return(false, true);
    assert!(bytes * 100 <= baseline * 102, "{bytes} vs {baseline} bytes");
    let a = plain.enc.reconstruction().unwrap();
    let b = kept.enc.reconstruction().unwrap();
    for y in [0, 192, 384] {
        let rows = (y + 16) * kept.pic.w..(y + 64) * kept.pic.w;
        assert!(a[rows.clone()] == b[rows], "band at {y}");
    }
}

#[test]
fn small_patches_keep_refinement_within_budget() {
    let (mut s, _) = small_return(true, true);
    check_refinement_budget(&mut s);
}

/// Frames now come a third as often: CBR's target is the bitrate times the frame interval,
/// so each gets about three times the bytes (at least twice, with room for the 150 ms
/// buffer's correction), and the stream carries on without a keyframe. The bitrate is low
/// enough that neither rate reaches the quantizer floor, where bytes follow the picture.
#[test]
fn a_lower_frame_rate_budgets_more_per_frame_without_a_keyframe() {
    let mut s = Stream::new(500);
    let run = |s: &mut Stream, from: usize, step: usize| {
        let bytes: Vec<usize> = (0..45)
            .map(|i| {
                s.pic.video(from + i * step);
                s.frame(None)
            })
            .collect();
        let tail = &bytes[15..];
        (
            tail.iter().sum::<usize>() / tail.len(),
            s.enc.last_quantizer().unwrap(),
        )
    };
    let (at30, q30) = run(&mut s, 0, 1);
    s.enc.set_rate(RateConfig::new(24.0, 500, 10)).unwrap();
    s.interval_ms = 100;
    let (at10, q10) = run(&mut s, 45, 3);
    eprintln!(
        "libaom 500 kbps: {at30} bytes a frame at 30 fps (q {q30}), {at10} at 10 fps (q {q10})"
    );
    assert!(q30 > 24 && q10 > 24, "q {q30} and {q10}: on the floor");
    assert!(
        at10 >= at30 * 2,
        "{at30} bytes a frame at 30 fps, {at10} at 10"
    );
}

#[test]
fn refinement_without_stored_screens_uses_slot_zero_alone() {
    let c = references(true, Plan::default());
    assert_eq!(c.refresh, [1, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(c.reference, [0, 0, 0, 1, 0, 0, 0]);
    assert_eq!(c.ref_idx, [0, 7, 7, 0, 7, 7, 7]);
}

#[test]
fn screens_fill_empty_slots_first_then_evict_the_least_recently_used() {
    let mut s = Screens::default();
    for h in 1..=SCREENS as u64 {
        let k = s.place(h * 10 + 1);
        assert_eq!(k, h as usize);
        s.store(k, h * 10 + 1);
    }
    assert_eq!(s.place(21), 2, "a stored screen keeps its slot");
    s.used(1);
    s.used(3);
    assert_eq!(s.place(99), 2);
    s.store(2, 99);
    assert_eq!(s.place(98), 4);
    s.store(4, 98);
    assert_eq!(s.hashes(), [11, 99, 31, 98, 51, 61]);
    s.clear();
    assert_eq!(s.hashes(), [0; SCREENS]);
    assert_eq!(s.place(7), 1);
}

#[test]
fn a_return_to_a_stored_screen_costs_a_fraction_of_the_page() {
    let bytes = [false, true].map(|on| {
        let mut s = Stream::new(4000);
        s.enc.stored_screens(on);
        s.page(1);
        s.page(2);
        s.pic.texture(1 << 29, 0, 0, W, H, 0);
        let b = s.frame(None);
        let psnr = s.psnr();
        eprintln!("stored screens {on}: back to page 1 in {b} bytes, {psnr:.2} dB");
        assert!(psnr > 30.0, "{psnr:.2} dB");
        b
    });
    assert!(bytes[1] * 4 < bytes[0], "{bytes:?}");
}

/// Text with moving noise over its first `rows` rows.
fn partly_photo(rows: usize) -> Picture {
    let (mut p, mut noise) = (Picture::new(W, H), Picture::new(W, H));
    noise.video(0);
    p.y[..rows * W].copy_from_slice(&noise.y[..rows * W]);
    p
}

#[test]
fn a_partly_photo_key_picture_takes_the_finer_quantizer_for_itself_alone() {
    let mut s = Stream::open(W, H, 4000, 1);
    let lowest = config(Backend::Libaom, W as u32, H as u32, 4000)
        .rate
        .quality as c_int;
    s.pic = partly_photo(H / 3);
    s.frame(None);
    assert_eq!(s.enc.last_quantizer().unwrap(), lowest * 13 / 24);
    s.pic = partly_photo(H / 4);
    s.frame(None);
    assert!(s.enc.last_quantizer().unwrap() >= lowest);
}

#[test]
fn a_requested_partly_photo_key_is_coded_at_its_own_speed_and_the_next_at_the_streams() {
    let keys = |photo_keys: bool| {
        let mut enc = Stream::open(W, H, 0, 1).enc;
        enc.photo_keys = photo_keys;
        let mut pts_ms = 0;
        let mut code = |enc: &mut Aom, rows: usize| {
            pts_ms += 33;
            let opts = EncodeOptions {
                pts_ms,
                force_keyframe: true,
                ..Default::default()
            };
            let units = enc.encode(&partly_photo(rows).view(), opts).unwrap();
            (units[0].data.to_vec(), enc.last_quantizer().unwrap())
        };
        code(&mut enc, 0);
        if !photo_keys {
            enc.cap_quantizer(13).unwrap();
        }
        let photo = code(&mut enc, H / 3);
        enc.cap_quantizer(63).unwrap();
        enc.set_rate(RateConfig::new(63.0, 0, 30)).unwrap();
        (photo, code(&mut enc, 0))
    };
    let ((fast, q), after) = keys(true);
    let ((plain, plain_q), plain_after) = keys(false);
    assert_eq!((q, plain_q), (13, 13));
    assert!(fast != plain);
    assert!(after == plain_after);
}

#[test]
fn a_partly_photo_key_at_quality_0_is_not_lossless() {
    let mut s = Stream::open(W, H, 0, 1);
    s.enc.set_rate(RateConfig::new(0.0, 0, 30)).unwrap();
    s.pic = partly_photo(H / 3);
    s.frame(None);
    assert_eq!(s.enc.last_quantizer().unwrap(), 13);
}

#[test]
fn text_and_full_screen_photo_keep_their_key_picture() {
    for rows in [0, H] {
        let key = |photo_keys: bool| {
            let mut enc = Stream::open(W, H, 4000, 1).enc;
            enc.photo_keys = photo_keys;
            let opts = EncodeOptions::default();
            let units = enc.encode(&partly_photo(rows).view(), opts).unwrap();
            units[0].data.to_vec()
        };
        assert!(key(true) == key(false), "{rows} rows of photo");
    }
}

#[test]
fn a_partly_photo_key_picture_too_large_for_its_rate_stays_as_it_is() {
    let key = |photo_keys: bool, kbps: u32| {
        let mut enc = Stream::open(W, H, 4000, 1).enc;
        enc.photo_keys = photo_keys;
        enc.set_target(kbps, (W * H) as u64);
        let opts = EncodeOptions::default();
        let units = enc.encode(&partly_photo(H / 3).view(), opts).unwrap();
        units[0].data.to_vec()
    };
    let enough = (W * H).div_ceil(2100) as u32;
    assert!(key(true, enough - 1) == key(false, enough - 1));
    assert!(key(true, enough) != key(false, enough));
}

/// With the key's sharpness unknown, a small budget buys a pass coarser than the key.
#[test]
fn a_pass_after_a_key_is_finer_than_the_key() {
    for rows in [0, H / 3] {
        let mut s = Stream::open(W, H, 4000, 1);
        s.pic = partly_photo(rows);
        for what in ["first", "requested"] {
            assert!(s.encode(None, true, None).1);
            let key = s.enc.last_quantizer().unwrap();
            s.frame(Some(Refine {
                max_bytes: Some(12_000),
                ..FINE
            }));
            let pass = s.enc.last_quantizer().unwrap();
            assert!(
                pass < key,
                "{what} key, {rows} rows of photo: {pass} after {key}"
            );
        }
    }
}

#[test]
fn a_keyframe_clears_the_stored_screens() {
    let mut s = Stream::new(4000);
    s.enc.stored_screens(true);
    s.page(1);
    s.page(2);
    assert_eq!(
        s.enc.screens().unwrap().iter().filter(|&&h| h != 0).count(),
        2
    );
    s.pic.texture(1 << 29, 0, 0, W, H, 0);
    s.frame(None);
    let (_, key) = s.encode(None, true, None);
    assert!(key);
    assert_eq!(s.enc.screens().unwrap(), [0; SCREENS]);
}

/// A viewer that joins, or loses a frame, asks for a keyframe while the stream predicts from
/// a stored screen: the keyframe empties the table, so no later frame references a slot the
/// viewer never received, and a return to an old page is coded as a new one.
#[test]
fn after_a_requested_keyframe_no_frame_references_a_screen_from_before_it() {
    let mut s = Stream::new(4000);
    s.enc.stored_screens(true);
    s.page(1);
    let first = s.page(2);
    s.pic.texture(1 << 29, 0, 0, W, H, 0);
    let back = s.frame(None);
    assert!(matches!(s.enc.last_screen(), Screen::Back(_)));
    assert!(back * 4 < first, "back {back}, page {first}");
    assert!(s.encode(None, true, None).1);
    assert_eq!(s.enc.screens().unwrap(), [0; SCREENS]);
    s.pic.texture(2 << 29, 0, 0, W, H, 0);
    let again = s.frame(None);
    assert_eq!(s.enc.last_screen(), Screen::None);
    let psnr = s.psnr();
    eprintln!("page 2 again after the keyframe: {again} bytes, {psnr:.2} dB");
    assert!(
        again > back * 4,
        "{again} bytes, as if page 2 were still stored"
    );
    assert!(psnr > 30.0, "{psnr:.2} dB");
}

/// A hash that matches the wrong screen: the frame predicts from another page, and the
/// residual still codes this one.
#[test]
fn a_wrong_match_decodes_to_the_right_picture() {
    let mut s = Stream::new(4000);
    s.enc.stored_screens(true);
    s.page(1);
    s.page(2);
    let page2 = s.pic.clone();
    s.page(3);
    s.enc.force_wrong_match();
    s.pic.texture(1 << 29, 0, 0, W, H, 0);
    let n = s.frame(None);
    let Screen::Back(k) = s.enc.last_screen() else {
        panic!(
            "{:?}: the frame did not predict from a stored screen",
            s.enc.last_screen()
        );
    };
    assert_eq!(s.enc.screens().unwrap()[k - 1], screen_hash(&page2.view()));
    let recon = s.enc.reconstruction().unwrap();
    let right = luma_psnr(&recon, W, &s.pic);
    let wrong = luma_psnr(&recon, W, &page2);
    eprintln!("wrong match: {n} bytes, {right:.2} dB against the source, {wrong:.2} against the page predicted from");
    assert!(right > 30.0, "{right:.2} dB");
    assert!(right > wrong + 10.0, "{right:.2} vs {wrong:.2}");
}

#[test]
fn the_hash_runs_only_when_most_of_the_screen_changed() {
    let mbs = W.div_ceil(16) * H.div_ceil(16);
    let mut s = Stream::new(4000);
    s.enc.stored_screens(true);
    s.frame(None);
    let before = s.enc.hashed();
    let mut map = vec![1u8; mbs];
    map[..mbs / 2].fill(0);
    s.pic.texture(4 << 29, 0, 0, W, H / 2, 0);
    s.encode(None, false, Some(&mut map));
    assert_eq!(s.enc.hashed(), before, "half the screen changed");
    let mut map = vec![0u8; mbs];
    map[..mbs / 4].fill(1);
    s.pic.texture(5 << 29, 0, 0, W, H, 0);
    s.encode(None, false, Some(&mut map));
    assert_eq!(s.enc.hashed(), before + 1, "three quarters changed");
    s.enc.stored_screens(false);
    s.pic.texture(6 << 29, 0, 0, W, H, 0);
    s.frame(None);
    assert_eq!(s.enc.hashed(), before + 1, "stored screens off");
}

#[test]
fn the_hash_tells_pages_apart() {
    let a = Picture::new(W, H);
    let mut b = a.clone();
    assert_eq!(screen_hash(&a.view()), screen_hash(&b.view()));
    b.texture(1 << 29, 0, 0, W, H, 0);
    assert_ne!(screen_hash(&a.view()), screen_hash(&b.view()));
    assert_ne!(screen_hash(&a.view()), 0);
}

/// `cargo test --release -- --ignored stored_screen_hash_cost`: the hash's cost at 1080p.
#[test]
#[ignore]
fn stored_screen_hash_cost_at_1080p() {
    let mut p = Picture::new(1920, 1080);
    let mut us: Vec<f64> = (0..2000)
        .map(|f| {
            p.texture((f as u32 % 7) << 29, 0, 0, 1920, 1080, f % 64);
            let t = std::time::Instant::now();
            std::hint::black_box(screen_hash(&p.view()));
            t.elapsed().as_secs_f64() * 1e6
        })
        .collect();
    us.sort_by(f64::total_cmp);
    println!(
        "stored-screen hash 1080p: p50 {:.0} us, p95 {:.0} us, max {:.0} us (n={})",
        us[us.len() / 2],
        us[us.len() * 95 / 100],
        us[us.len() - 1],
        us.len()
    );
}

/// Whether the AV1 frame in `unit` has allow_intrabc set, which libaom clears when no block uses
/// intra block copy.
fn copies_blocks(unit: &[u8]) -> bool {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new("ffmpeg")
        .args(["-hide_banner", "-f", "obu", "-i", "-", "-c", "copy"])
        .args(["-bsf:v", "trace_headers", "-f", "null", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("starting ffmpeg");
    let mut input = child.stdin.take().unwrap();
    let data = unit.to_vec();
    let writer = std::thread::spawn(move || input.write_all(&data));
    let done = child.wait_with_output().unwrap();
    writer.join().unwrap().unwrap();
    let trace = String::from_utf8_lossy(&done.stderr);
    let bit = trace
        .lines()
        .find(|l| l.contains(" allow_intrabc "))
        .unwrap_or_else(|| panic!("no allow_intrabc in the frame's header: {trace}"));
    bit.trim_end().ends_with("= 1")
}

/// libaom's reference is the picture an independent decoder shows, at every thread count. The
/// keyframe's tiles are six superblocks wide, the least that lets a tile's right half copy its
/// left one (intra block copy), and the next picture, one pixel to the right, predicts from
/// beyond the keyframe's left border.
#[test]
fn a_decoder_agrees_after_an_intra_block_copy_keyframe_at_any_thread_count() {
    if without_ffmpeg("a_decoder_agrees_after_an_intra_block_copy_keyframe_at_any_thread_count") {
        return;
    }
    const HEIGHT: usize = 128;
    let mut drifted = Vec::new();
    for (threads, tiles) in [(1, 2), (2, 2), (3, 2), (4, 4), (8, 8)] {
        let width = 320 * tiles + 2;
        let cfg = EncoderConfig {
            threads,
            ..config(Backend::Libaom, width as u32, HEIGHT as u32, 1000)
        };
        let mut enc = Aom::new(&cfg).unwrap();
        let mut pic = Picture::new(width, HEIGHT);
        for row in pic.y.chunks_exact_mut(width) {
            row.copy_within(..320, 320);
        }
        let (mut stream, mut references) = (Vec::new(), Vec::new());
        for frame in 0..3 {
            let aus = enc
                .encode(
                    &pic.view(),
                    EncodeOptions {
                        pts_ms: frame * 33,
                        ..Default::default()
                    },
                )
                .unwrap();
            assert_eq!(aus.len(), 1);
            assert_eq!(aus[0].keyframe, frame == 0);
            assert!(
                frame > 0 || copies_blocks(&aus[0].data),
                "the keyframe copies nothing"
            );
            stream.extend_from_slice(&aus[0].data);
            references.push(enc.reconstruction().unwrap());
            for row in pic.y.chunks_exact_mut(width) {
                row.copy_within(..width - 1, 1);
                row[0] = 16;
            }
        }
        let mut shown = 0;
        let size = decode_each(&stream, Codec::Av1, |luma, chroma| {
            if references[shown] != [luma, chroma].concat() {
                drifted.push(format!("{threads} threads, frame {shown}"));
            }
            shown += 1;
        });
        assert_eq!((size, shown), ((width, HEIGHT), references.len()));
    }
    assert!(
        drifted.is_empty(),
        "the decoder shows another picture: {drifted:?}"
    );
}

// a 128x128 sheet of 5x7 glyphs repeats across superblocks and tile columns.
// every 97th cell holds the same unique noise in both pictures.
fn glyph_screen(repeated: bool) -> Picture {
    let mut pic = Picture::new(1920, 1080);
    pic.y.fill(220);
    let mut noise = 41u32;
    for y in 0..pic.h / 8 {
        for x in 0..pic.w / 8 {
            let cell = y * (pic.w / 8) + x;
            let start = 8 * y * pic.w + 8 * x;
            if cell.is_multiple_of(97) {
                for row in pic.y[start..].chunks_mut(pic.w).take(8) {
                    for pixel in &mut row[..8] {
                        noise = noise.wrapping_mul(1664525).wrapping_add(1013904223);
                        *pixel = (noise >> 24) as u8;
                    }
                }
                continue;
            }
            let id = if repeated {
                (y % 16) * 16 + x % 16
            } else {
                cell
            };
            let glyph = (id as u64 + 1) * 0x9e37_79b1;
            for bit in 0..35 {
                if glyph & (1 << bit) != 0 {
                    pic.y[start + bit / 5 * pic.w + bit % 5 + 1] = 30;
                }
            }
        }
    }
    pic
}

#[test]
fn a_repeated_screen_keyframe_uses_intra_block_copy_at_any_thread_count() {
    if without_ffmpeg("a_repeated_screen_keyframe_uses_intra_block_copy_at_any_thread_count") {
        return;
    }
    let repeated = glyph_screen(true);
    let unique = glyph_screen(false);
    for threads in [1, 2, 4] {
        let open = || {
            let mut s = Switches::sized(33, threads, repeated.w, repeated.h);
            s.enc.cap_quantizer(24).unwrap();
            s
        };
        let plain = open().show(&unique);
        let mut s = open();
        let bytes = s.show(&repeated);
        assert!(
            copies_blocks(&s.data),
            "{threads} threads, no intra block copy"
        );
        assert!(
            5 * bytes <= 4 * plain,
            "{threads} threads, {bytes} vs {plain}"
        );

        let mut pic = repeated.clone();
        for _ in 0..2 {
            for row in pic.y.chunks_exact_mut(pic.w) {
                row.copy_within(..pic.w - 1, 1);
                row[0] = 220;
            }
            s.show(&pic);
        }
        s.check();
    }
}

struct Switches {
    enc: Aom,
    size: (usize, usize),
    step: i64,
    data: Vec<u8>,
    frames: Vec<Vec<u8>>,
}

impl Switches {
    fn new(step: i64) -> Self {
        Self::with_threads(step, 1)
    }

    fn with_threads(step: i64, threads: u32) -> Self {
        Self::sized(step, threads, W, H)
    }

    fn sized(step: i64, threads: u32, w: usize, h: usize) -> Self {
        Self {
            enc: Aom::new(&EncoderConfig {
                threads,
                ..config(Backend::Libaom, w as u32, h as u32, 6000)
            })
            .unwrap(),
            size: (w, h),
            step,
            data: Vec::new(),
            frames: Vec::new(),
        }
    }

    fn push(&mut self, p: &Picture, mut opts: EncodeOptions<'_>) -> usize {
        opts.pts_ms = self.frames.len() as i64 * self.step;
        let key = self.frames.is_empty() || opts.force_keyframe;
        let out = self.enc.encode(&p.view(), opts).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].keyframe, key);
        self.data.extend_from_slice(&out[0].data);
        self.frames.push(self.enc.reconstruction().unwrap());
        out[0].data.len()
    }

    fn show(&mut self, p: &Picture) -> usize {
        self.push(p, EncodeOptions::default())
    }

    fn settle(&mut self, p: &Picture) -> usize {
        self.push(
            p,
            EncodeOptions {
                refine: Some(FINE),
                ..Default::default()
            },
        );
        let Screen::Store(k) = self.enc.last_screen() else {
            panic!("no refinement")
        };
        k
    }

    fn held(&self) -> bool {
        let plan = self.enc.last_plan;
        plan.current != plan.refresh
    }

    fn check(&self) {
        if without_ffmpeg("window switches") {
            return;
        }
        let mut shown = 0;
        let size = decode_each(&self.data, Codec::Av1, |y, uv| {
            assert!(self.frames[shown] == [y, uv].concat(), "frame {shown}");
            shown += 1;
        });
        assert_eq!((size, shown), (self.size, self.frames.len()));
    }
}

fn page(seed: usize, clock: usize) -> Picture {
    let mut p = Picture::new(W, H);
    p.texture((seed as u32) << 29, 0, 0, W, H, seed * 3);
    for row in p.y.as_chunks_mut::<W>().0.iter_mut().take(16) {
        row[..16].fill(40 + clock as u8);
    }
    p.u.fill(90 + seed as u8 * 8);
    p.v.fill(170 - seed as u8 * 6);
    p
}

#[test]
fn switches_and_a_key_in_slot_seven_decode_at_every_thread_count() {
    for threads in [1, 2, 4, 8] {
        let mut s = Switches::with_threads(250, threads);
        let a = page(1, 0);
        let b = page(2, 0);
        s.show(&a);
        s.show(&b);
        assert_eq!(s.enc.last_plan.refresh, 7);
        assert_eq!(s.enc.last_plan.golden, None);
        for p in [&a, &b, &a, &b] {
            s.show(p);
            assert!(s.held());
            assert_eq!(s.enc.last_plan.golden, Some(s.enc.last_plan.refresh));
        }
        for i in 1..=SCREENS {
            let p = page(i, 0);
            s.show(&p);
            assert_eq!(s.settle(&p), i);
        }
        s.show(&a);
        assert_eq!(s.enc.last_screen(), Screen::Back(1));
        assert_eq!(s.settle(&a), 1);
        s.show(&b);
        assert_eq!(s.enc.last_screen(), Screen::Back(2));
        assert_eq!(s.enc.last_plan.refresh, 7);
        s.push(
            &page(3, 0),
            EncodeOptions {
                force_keyframe: true,
                ..Default::default()
            },
        );
        assert_eq!(s.enc.screens().unwrap(), [0; SCREENS]);
        s.show(&a);
        let plan = s.enc.last_plan;
        assert_eq!((plan.current, plan.refresh, plan.golden), (0, 7, None));
        assert_eq!(plan.screen, Screen::None);
        s.show(&page(3, 0));
        assert_eq!(s.enc.last_plan.golden, Some(0));
        s.show(&a);
        assert_eq!(s.enc.last_plan.golden, Some(7));
        s.check();
    }
}

#[test]
fn switching_back_to_edited_windows_costs_less_than_a_third() {
    let mut s = Switches::new(250);
    let mut first = [0; 2];
    for round in 0..5 {
        for (i, initial) in first.iter_mut().enumerate() {
            let mut p = page(i + 1, round);
            p.texture(0, 0, 32, W, 64, round * 12);
            let bytes = s.show(&p);
            if round == 0 {
                *initial = bytes;
            } else {
                assert_eq!(s.enc.last_plan.golden, Some(s.enc.last_plan.refresh));
                assert!(
                    3 * bytes < *initial,
                    "window {i}, round {round}: {bytes} vs {initial}"
                );
            }
        }
    }
    s.check();
}

#[test]
fn continuous_scrolling_holds_at_most_once() {
    let mut s = Switches::new(33);
    let mut p = Picture::new(W, H);
    for f in 0..60 {
        p.texture(0, 0, 0, W, H, f * 12);
        s.show(&p);
        assert_eq!(s.held(), f == 1, "frame {f}");
    }
    s.check();
}

#[test]
fn the_offer_and_quantizer_ceiling_last_one_frame() {
    let mut s = Switches::new(33);
    s.show(&page(1, 0));
    let b = page(2, 1);
    for _ in 0..10 {
        s.show(&b);
    }
    s.show(&page(1, 2));
    assert_eq!(s.enc.last_plan.golden, Some(0));
    assert!(s.enc.last_quantizer().unwrap() <= 50);
    let mut p = page(1, 3);
    for y in &mut p.y {
        *y = 255 - *y;
    }
    s.show(&p);
    assert_eq!(s.enc.last_plan.golden, None);
    assert!(s.enc.last_quantizer().unwrap() > 50);
    s.check();
}

#[test]
fn skipped_damage_reaches_the_next_coded_picture() {
    let mut s = Switches::new(33);
    let a = page(1, 0);
    s.show(&a);
    s.show(&page(2, 1));
    let mut still = [0; W.div_ceil(16) * H.div_ceil(16)];
    let skip = EncodeOptions {
        // Nothing is that coarse, so nothing goes out.
        refine: Some(Refine { qp: 52, ..FINE }),
        static_mbs: Some(&mut still),
        ..Default::default()
    };
    assert!(s.enc.encode(&a.view(), skip).unwrap().is_empty());
    still.fill(1);
    still[0] = 0;
    s.push(
        &page(1, 2),
        EncodeOptions {
            static_mbs: Some(&mut still),
            ..Default::default()
        },
    );
    assert_eq!(s.enc.last_plan.golden, Some(0));
    s.check();
}

#[test]
fn six_settled_pages_return_exactly() {
    let mut s = Switches::new(250);
    let mut slots = [0; 6];
    for turn in 0..18 {
        let i = turn % 6;
        let p = page(i + 1, 0);
        s.show(&p);
        if turn >= 6 {
            assert_eq!(s.enc.last_screen(), Screen::Back(slots[i]));
        }
        slots[i] = s.settle(&p);
    }
    s.check();
}

#[test]
fn a_rejected_ceiling_restore_retries_before_encoding() {
    let mut s = Stream::new(500);
    let a = s.pic.clone();
    s.pic = page(2, 0);
    s.frame(None);
    s.enc.set_restore_max(64);
    for _ in 0..2 {
        let err = s
            .enc
            .encode(&a.view(), EncodeOptions::default())
            .err()
            .unwrap();
        assert!(err.0.contains("quantizer restore"), "{err}");
        // A rejected retry must leave the capped return as the last frame sent to libaom.
        assert!(s.enc.last_plan.cap);
        assert_eq!(s.enc.applied_max(), 50);
    }
    s.enc.set_restore_max(63);
    assert!(s.encode(None, false, None).1);
    assert_eq!(s.enc.applied_max(), 63);
}

#[test]
fn a_failed_return_restores_rate_control_and_forgets_the_pictures() {
    for resize in [false, true] {
        let mut s = Stream::new(500);
        let a = s.pic.clone();
        s.pic = page(2, 0);
        s.frame(None);
        assert_eq!(s.enc.last_plan.refresh, 7);
        s.frame(Some(FINE));
        assert_eq!(s.enc.last_screen(), Screen::Store(1));
        if resize {
            let resized = Picture::new(W / 2, H);
            assert!(s
                .enc
                .encode(&resized.view(), EncodeOptions::default())
                .is_err());
        } else {
            let duration = s.enc.replace_duration(0);
            assert!(s.enc.encode(&a.view(), EncodeOptions::default()).is_err());
            assert!(s.enc.last_plan.cap);
            s.enc.replace_duration(duration);
        }
        assert_eq!(s.enc.screens().unwrap(), [0; SCREENS]);
        s.pic = page(3, 0);
        assert!(s.encode(None, false, None).1);
        s.pic = a;
        s.frame(None);
        assert_eq!(s.enc.last_plan.current, 0);
        assert_eq!(s.enc.last_plan.golden, None);
        for (i, y) in s.pic.y.iter_mut().enumerate() {
            *y = ((i as u32).wrapping_mul(0x9e37_79b1) >> 13) as u8;
        }
        s.frame(None);
        let q = s.enc.last_quantizer().unwrap();
        assert!(q > 50, "resize {resize}, q {q}");
    }
}

fn changed(s: &Switches) -> [bool; 2] {
    let [.., before, after] = s.frames.as_slice() else {
        unreachable!()
    };
    [0..80 * W, 80 * W..H * W].map(|rows| before[rows.clone()] != after[rows])
}

#[test]
fn an_active_map_holds_until_it_is_cleared() {
    for threads in [1, 2, 4] {
        let mut s = Switches::with_threads(33, threads);
        s.show(&page(1, 0));
        let mut map = vec![1; W * H / 256];
        map[80 / 16 * W / 16..].fill(0);
        s.enc.set_active_map(Some(&mut map)).unwrap();
        let mut p = page(1, 0);
        p.y.fill(90);
        for _ in 0..2 {
            s.show(&p);
            assert!(!changed(&s)[1], "{threads} threads");
        }
        s.enc.set_active_map(None).unwrap();
        s.show(&p);
        assert!(changed(&s)[1], "{threads} threads");
        s.check();
    }
}
