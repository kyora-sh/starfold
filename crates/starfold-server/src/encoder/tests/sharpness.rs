//! What a pass takes of a picture, and what the passes before it teach the next one.

use super::super::sharpness::{Parts, Sharpness, UNKNOWN_QP};
use super::Refine;

const COLS: usize = 40;
const ROWS: usize = 25;
const BLOCKS: Parts = Parts {
    area: Some(1),
    steps: 4,
    whole_at: None,
    ends: false,
};
const TILES: Parts = Parts {
    area: Some(4),
    steps: UNKNOWN_QP,
    whole_at: Some(12),
    ends: false,
};
const WHOLE: Parts = Parts {
    area: None,
    steps: 1,
    whole_at: None,
    ends: false,
};

fn at(qp: i32, parts: Parts) -> Sharpness {
    Sharpness::new(COLS, ROWS, qp, parts)
}

fn budget(max_bytes: usize) -> Refine {
    Refine {
        qp: 12,
        max_bytes: Some(max_bytes),
    }
}

/// A page can be read until much of it goes out too coarse. Letters do no harm, and passes or a
/// key picture make it readable again.
#[test]
fn a_picture_can_be_read_until_much_of_it_goes_out_too_coarse() {
    let mut s = at(UNKNOWN_QP, BLOCKS);
    assert!(!s.legible(32));
    let much = COLS * ROWS / 4;
    let out = |s: &mut Sharpness, qp, changed: Option<usize>| {
        s.went_out(qp, changed.is_none());
        let at = changed.map_or(qp, |_| UNKNOWN_QP);
        s.moved(at, changed.map(|n| map(0..n)).as_deref());
        s.legible(32)
    };
    assert!(out(&mut s, 28, None));
    assert!(out(&mut s, 32, Some(COLS * ROWS)));
    assert!(out(&mut s, 28, None));
    assert!(out(&mut s, 45, Some(3)));
    assert!(out(&mut s, 45, Some(much - 1)));
    assert!(!out(&mut s, 45, Some(much)));
    assert!(
        !out(&mut s, 20, Some(much)),
        "what moved may be a copy of what was too coarse"
    );
    s.qp[..much].fill(32);
    assert!(s.legible(32) && !s.legible(31));
    assert!(!out(&mut s, 33, None));
    assert!(out(&mut s, 32, None));
}

/// What a picture only takes along can be read as before, until it changes. Passes still sharpen
/// it.
#[cfg(feature = "libaom")]
#[test]
fn what_a_picture_takes_along_is_as_readable_as_it_was() {
    let all = COLS * ROWS;
    let letter: Vec<u8> = (0..all).map(|i| (i > 2) as u8).collect();
    let take = |s: &mut Sharpness| {
        s.went_out(45, false);
        s.took(UNKNOWN_QP, Some(&vec![0; all]), Some(&letter));
    };
    for parts in [BLOCKS, TILES] {
        let mut s = at(28, parts);
        take(&mut s);
        take(&mut s);
        assert!(s.legible(32) && !s.legible(27));
        assert!(s.qp.iter().all(|&q| q as i32 == UNKNOWN_QP));
        s.took(UNKNOWN_QP, Some(&map(3..5)), None);
        assert!(s.legible(32));
        s.took(UNKNOWN_QP, Some(&map(0..all / 4)), None);
        assert!(!s.legible(32));
        take(&mut s);
        assert!(!s.legible(32), "it was coarse when it was taken along");

        let mut s = at(40, parts);
        take(&mut s);
        assert!(!s.legible(32));

        let mut s = at(28, parts);
        take(&mut s);
        s.back(&vec![40; all]);
        assert!(!s.legible(32), "another picture is back");

        let mut s = at(28, parts);
        let dots = |i: usize| (i % COLS % 8, i / COLS % 8) == (0, 0);
        let along: Vec<u8> = (0..all).map(|i| !dots(i) as u8).collect();
        s.went_out(45, false);
        s.took(UNKNOWN_QP, Some(&vec![0; all]), Some(&along));
        assert!(!s.legible(32), "every coding block has a change in it");
    }
}

/// The blocks the pass just planned takes.
fn taken(s: &Sharpness) -> Vec<usize> {
    let held = s.held().unwrap();
    (0..held.len()).filter(|&i| !held[i]).collect()
}

/// A change map for blocks `changed`.
fn map(changed: std::ops::Range<usize>) -> Vec<u8> {
    let mut m = vec![1; COLS * ROWS];
    m[changed].fill(0);
    m
}

#[test]
fn a_pass_goes_as_low_as_its_budget_allows() {
    let mut s = at(24, BLOCKS);
    assert_eq!(s.pass(budget(1_000_000)), Some(12));
    assert_eq!(s.pass(budget(30_000)), Some(18));
    assert_eq!(s.pass(budget(20_000)), Some(20));
    assert_eq!(taken(&s).len(), COLS * ROWS);
    // A coarse picture sharpens far further for the same bytes.
    assert_eq!(at(48, BLOCKS).pass(budget(30_000)), Some(35));
    let unlimited = Refine {
        qp: 16,
        max_bytes: None,
    };
    assert_eq!(s.pass(unlimited), Some(16));
}

#[test]
fn a_pass_too_large_for_its_budget_takes_what_fits() {
    let mut s = at(24, BLOCKS);
    assert_eq!(s.pass(budget(10_000)), Some(20));
    assert_eq!(taken(&s), Vec::from_iter(0..500));
    assert_eq!(s.pass(budget(1)), Some(20));
    assert_eq!(taken(&s), [0], "one block at least");
    // What it left out comes next.
    s.pass(budget(10_000));
    s.refined(20, 0);
    s.pass(budget(10_000));
    assert_eq!(taken(&s), Vec::from_iter(500..1000));
}

#[test]
fn a_pass_leaves_out_what_is_as_sharp_already() {
    let mut s = at(18, BLOCKS);
    s.moved(24, Some(&map(100..140)));
    assert_eq!(s.pass(budget(800)), Some(20));
    assert_eq!(taken(&s), Vec::from_iter(100..140));
}

#[test]
fn parts_start_at_the_last_change() {
    let mut s = at(24, BLOCKS);
    s.moved(24, Some(&map(10 * COLS..13 * COLS)));
    s.pass(budget(5 * COLS * 4 * 5));
    assert_eq!(taken(&s), Vec::from_iter(9 * COLS..14 * COLS));
}

#[test]
fn an_encoder_that_codes_areas_whole_gets_them_whole() {
    let mut s = at(24, TILES);
    assert_eq!(s.pass(budget(1)), Some(12));
    let tile = (0..4).flat_map(|y| (0..4).map(move |x| y * COLS + x));
    assert_eq!(taken(&s), Vec::from_iter(tile));
}

/// Frames smear the edges of blocks they leave out, so the last pass is over everything.
#[test]
fn the_last_pass_of_an_encoder_that_smears_takes_the_whole_picture() {
    let mut s = at(12, TILES);
    s.moved(24, Some(&map(0..8)));
    let first = Refine {
        qp: 20,
        ..budget(1_000_000)
    };
    assert_eq!(s.pass(first), Some(20));
    assert_eq!(taken(&s).len(), 32, "not the last one yet");
    assert_eq!(s.pass(budget(1)), Some(12));
    assert_eq!(taken(&s).len(), 16, "one of two areas");
    s.refined(12, 0);
    for max_bytes in [1, 1_000_000] {
        assert_eq!(s.pass(budget(max_bytes)), Some(12));
        assert_eq!(taken(&s).len(), COLS * ROWS);
    }
}

#[test]
fn an_encoder_without_parts_takes_the_smallest_step_whatever_it_costs() {
    let mut s = at(24, WHOLE);
    assert_eq!(s.pass(budget(10_000)), Some(22));
    assert_eq!(s.pass(budget(1)), Some(23));
    assert!(s.held().is_none());
    s.refined(23, 0);
    assert!(s.qp.iter().all(|&q| q == 23));
}

/// As long as frames cost what was expected, no pass but one over a single area goes over its
/// budget, and the picture gets there.
#[test]
fn passes_reach_the_finest_qp_within_their_budget() {
    for (parts, area) in [(BLOCKS, 1), (TILES, 16)] {
        for max_bytes in [500, 5_000, 50_000] {
            let mut s = at(0, parts);
            for (i, q) in s.qp.iter_mut().enumerate() {
                *q = 12 + (i * 7919 % 41) as u8;
            }
            let mut passes = 0;
            while s.refinable(12) {
                let before = s.qp.clone();
                let qp = s.pass(budget(max_bytes)).unwrap();
                let mut taken = taken(&s);
                taken.retain(|&i| before[i] as i32 > qp);
                let price = |q: i32| (qp + 1..=q).map(|q| ((53 - q) as f64 / 24.0).min(1.0));
                let cost: f64 = taken.iter().flat_map(|&i| price(before[i] as i32)).sum();
                assert!(
                    taken.len() <= area || cost * 5.0 <= max_bytes as f64 + 1e-6,
                    "pass {passes} at {qp}: {} blocks, {cost}",
                    taken.len()
                );
                s.refined(qp, 0);
                passes += 1;
                assert!(passes < 2_000, "still at it");
            }
            assert!(s.qp.iter().all(|&q| q == 12));
        }
    }
}

#[test]
fn the_estimate_learns_from_what_frames_cost() {
    let mut s = at(24, WHOLE);
    assert_eq!(s.pass(budget(10_000)), Some(22));
    // More than expected counts at once, up to the most a screen costs.
    s.refined(22, 80_000);
    assert_eq!(s.pass(budget(30_000)), Some(20));
    // Cheaper than expected counts by half; next to nothing doesn't count.
    s.refined(20, 2_000);
    assert_eq!(s.pass(budget(16_000)), Some(18));
    s.refined(18, 13);
    assert_eq!(s.pass(budget(16_000)), Some(16));
}

/// A pass that reached its limit leaves the rest to the next one, as coarse as it was, and has
/// learned what the blocks it took cost.
#[test]
#[cfg(x264_held)]
fn the_next_pass_takes_what_the_limit_left_out() {
    let mut s = at(24, BLOCKS);
    assert_eq!(s.pass(budget(20_000)), Some(20));
    s.cut((0..COLS * ROWS).map(|i| i >= 400));
    s.refined(20, 20_000);
    assert!(s.qp[..400].iter().all(|&q| q == 20));
    assert!(s.qp[400..].iter().all(|&q| q == 24));
    assert_eq!(s.pass(budget(20_000)), Some(20));
    assert_eq!(taken(&s), Vec::from_iter(400..800));
}

#[test]
fn the_estimate_counts_every_block_still_coarse() {
    let mut s = at(12, WHOLE);
    s.moved(24, Some(&map(0..100)));
    assert_eq!(s.pass(budget(1_000)), Some(22));
    // A region that went still earlier still counts when another one stops later.
    s.moved(24, Some(&map(100..1000)));
    assert_eq!(s.pass(budget(10_000)), Some(22));
    // A pass that only got part of the way leaves all of it that coarse, however small
    // the next stop is.
    s.refined(20, 0);
    s.moved(24, Some(&map(0..1)));
    assert_eq!(s.pass(budget(5_000)), Some(20));
    assert_eq!(s.pass(budget(5_020)), Some(19));
    // A map that doesn't match counts as everything.
    let mut s = at(12, WHOLE);
    s.moved(24, Some(&[0; 10]));
    assert!(s.qp.iter().all(|&q| q == 24));
    s.pass(budget(1_000_000));
    s.refined(12, 0);
    assert_eq!(s.pass(budget(1_000_000)), None, "nothing left to sharpen");
}

/// What changes in an area coded as one leaves all of it coarser, still blocks included.
#[test]
fn a_change_counts_for_all_of_its_area() {
    let mut s = at(12, TILES);
    s.moved(UNKNOWN_QP, Some(&map(5 * COLS + 6..5 * COLS + 7)));
    let tile = (4..8).flat_map(|y| (4..8).map(move |x| y * COLS + x));
    let coarse = (0..COLS * ROWS).filter(|&i| s.qp[i] > 12);
    assert_eq!(Vec::from_iter(coarse), Vec::from_iter(tile));
}

/// An encoder may never get a block to the QP it was asked for. Passes end once enough of them
/// in a row brought nothing, until the picture moves again.
#[test]
fn passes_that_bring_nothing_end() {
    let passes = |s: &mut Sharpness| {
        (0..100)
            .take_while(|_| s.refinable(12).then(|| s.missed()).is_some())
            .count()
    };
    let mut s = at(24, BLOCKS);
    assert_eq!(passes(&mut s), 8);
    s.moved(24, None);
    assert_eq!(passes(&mut s), 8);
}

/// The first pass after the picture moved counts like every other.
#[cfg(feature = "x264")]
#[test]
fn passes_that_leave_every_qp_as_it_was_end() {
    let mut s = at(24, BLOCKS);
    s.moved(24, None);
    let mut passes = 0;
    while s.pass(budget(1_000_000)).is_some() {
        s.coded(&[24; COLS * ROWS], None);
        passes += 1;
        assert!(passes < 100);
    }
    assert_eq!(passes, 8);
}

#[cfg(feature = "x264")]
#[test]
fn passes_that_end_no_sharper_than_the_best_one_end() {
    let mut s = at(24, BLOCKS);
    s.moved(UNKNOWN_QP, None);
    s.coded(&[20; COLS * ROWS], None);
    let mut passes = 0;
    while s.refinable(12) {
        s.coded(&[[19, 20][passes % 2]; COLS * ROWS], None);
        passes += 1;
        assert!(passes < 100);
    }
    assert_eq!(passes, 9);
    // Bit 7 marks a residual, and emergency QPs are above 51.
    s.coded(&[0x80 | 14; COLS * ROWS], None);
    assert!(s.qp.iter().all(|&q| q == 14));
    s.coded(&[69; COLS * ROWS], None);
    assert!(s.qp.iter().all(|&q| q as i32 == UNKNOWN_QP));
}

/// The first pass over a picture that dropped detail to keep to the rate goes by what the first
/// ones on the last such picture cost, and the later ones by what they always did.
#[cfg(feature = "x264")]
#[test]
fn the_first_steps_on_a_picture_without_its_detail_are_not_free() {
    let all = COLS * ROWS;
    let turn = |s: &mut Sharpness, qp: u8, changed: Option<&[u8]>| {
        s.moved(UNKNOWN_QP, None);
        s.turned(&[qp; COLS * ROWS], changed);
        (s.pass(budget(5000)).unwrap(), taken(s).len())
    };
    let mut s = at(51, BLOCKS);
    assert_eq!(turn(&mut s, 44, None), (46, all));
    // 5 steps at a byte each.
    assert_eq!(turn(&mut s, 51, None), (47, all));
    s.refined(47, 10_000);
    assert_eq!(turn(&mut s, 51, None), (48, 625));
    // A line that changed says nothing about what is around it.
    assert_eq!(turn(&mut s, 44, Some(&map(0..COLS))), (48, 625));
    // A pass that brings nothing says they are cheaper, and what the others cost stands.
    s.refined(48, 0);
    assert_eq!(turn(&mut s, 51, None), (48, 800));
}

/// A game teaches that sharpening is dear, and once it stops the first steps cost next to nothing.
/// Where a pass ends at its budget anyway, one that came out empty lets the next take more.
#[test]
fn an_empty_pass_lets_the_next_take_more() {
    let passes = |ends| {
        let mut s = at(28, Parts { ends, ..BLOCKS });
        s.pass(budget(1_000_000));
        s.refined(12, 240_000);
        s.moved(44, None);
        let mut n = 0;
        while s.refinable(40) {
            let qp = s.pass(budget(4096)).unwrap();
            s.refined(qp, 100);
            n += 1;
        }
        n
    };
    assert_eq!((passes(true), passes(false)), (3, 7));
}

/// Another pass at the QP of a macroblock that changed brings it closer if it took a residual.
#[cfg(feature = "x264")]
#[test]
fn what_changed_and_took_a_residual_gets_a_pass_at_its_own_qp() {
    let mut s = at(24, BLOCKS);
    let mut picture = |qp: u8, changed: std::ops::Range<usize>| {
        s.moved(UNKNOWN_QP, Some(&map(changed.clone())));
        s.coded(&[qp; COLS * ROWS], Some(&map(changed)));
        s.refinable(20)
    };
    assert!(!picture(20, 0..3), "nothing left to add");
    assert!(picture(0x80 | 20, 0..3));
    assert!(!picture(0x80 | 20, 0..0), "still, so a pass had its go");
    assert!(!picture(0x80 | 19, 0..3), "finer than the pass");
}

/// Where a link leaves x264 too few bits it codes above 51, and a pass at 51 has something to do.
#[cfg(feature = "x264")]
#[test]
fn a_picture_coded_above_51_gets_a_pass_at_51() {
    let mut s = at(24, BLOCKS);
    let last = Refine {
        qp: 51,
        max_bytes: None,
    };
    for (qp, gets) in [(51, false), (60, true)] {
        s.moved(UNKNOWN_QP, None);
        s.coded(&[qp; COLS * ROWS], None);
        assert_eq!(s.refinable(51), gets, "{qp}");
    }
    assert!(s.pass(last).is_some());
    s.refined(51, 100);
    assert!(!s.refinable(51));
}
