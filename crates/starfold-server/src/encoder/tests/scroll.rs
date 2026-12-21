use super::super::scroll::Scroll;
use super::Picture;

fn picture(w: usize, h: usize) -> Picture {
    let mut p = Picture::new(w, h);
    p.video(0);
    p
}

fn shift(old: &Picture, dy: usize, width: usize, height: usize) -> Picture {
    let mut next = old.clone();
    for y in 0..height {
        let start = y * old.w;
        let src = start + dy * old.w;
        next.y[start..start + width].copy_from_slice(&old.y[src..src + width]);
    }
    next
}

fn still_map(old: &Picture, next: &Picture) -> Vec<u8> {
    let cols = old.w.div_ceil(16);
    let mut still = vec![1; cols * old.h.div_ceil(16)];
    for (y, (a, b)) in old.y.chunks(old.w).zip(next.y.chunks(next.w)).enumerate() {
        for (x, (a, b)) in a.chunks(16).zip(b.chunks(16)).enumerate() {
            if a != b {
                still[y / 16 * cols + x] = 0;
            }
        }
    }
    still
}

fn hints(old: &Picture, next: &Picture) -> Option<Vec<i16>> {
    let still = still_map(old, next);
    let mut scroll = Scroll::new(old.w, old.h).unwrap();
    scroll.detect(&old.view(), None, false);
    scroll
        .detect(&next.view(), Some(&still), true)
        .map(<[i16]>::to_vec)
}

#[test]
fn row_scrolls() {
    let (w, h) = (640, 1080);
    for (dy, width, repeat) in [(37, 320, false), (504, w, false), (504, w, true)] {
        let mut old = picture(w, h);
        if repeat {
            old.y.copy_within(..(h - 714) * w, 714 * w);
        }
        let next = shift(&old, dy, width, h - dy);
        for (i, hint) in hints(&old, &next).unwrap().into_iter().enumerate() {
            let inside = i % (w / 16) * 16 < width && (i / (w / 16) + 1) * 16 <= h - dy;
            assert_eq!(
                hint,
                if inside { dy as i16 } else { 0 },
                "{dy} {repeat} {i}"
            );
        }
    }
}

#[test]
fn row_tie_follows_neighbor() {
    let mut old = picture(256, 320);
    for y in 64..128 {
        old.y.copy_within(y * 256..y * 256 + 128, (y + 128) * 256);
    }
    let next = shift(&old, 64, 256, 64);
    assert!(hints(&old, &next).unwrap()[..4 * 16]
        .iter()
        .all(|&d| d == 64));
}

#[test]
fn row_gaps() {
    let mut old = picture(256, 192);
    for y in 64..112 {
        if y < 80 {
            old.y[y * 256..(y + 1) * 256].fill(200);
        } else {
            old.y.copy_within(0..256, y * 256);
        }
    }
    let mut next = shift(&old, 32, 256, 160);
    next.y[8 * 256] ^= 1;
    next.y[16] ^= 1;
    assert!(hints(&old, &next).unwrap()[..4 * 16]
        .iter()
        .all(|&d| d == 32));
}

#[test]
fn fill_gaps_but_leave_static_cells_and_the_edge_alone() {
    let (w, h) = (256, 192);
    let mut old = picture(w, h);
    for y in 0..h {
        if y < 64 {
            old.y[y * w + 64..y * w + 96].fill(240);
        }
        old.y.copy_within(192..224, y * w + 192);
    }
    let mut next = shift(&old, 32, w, h - 32);
    for y in 0..16 {
        let src = (y + 16) * w;
        next.y[y * w..y * w + 16].copy_from_slice(&old.y[src..src + 16]);
    }
    next.y[(h - 16) * w] ^= 1;
    let map = hints(&old, &next).unwrap();
    assert_eq!(
        (map[0], map[1], map[4], map[15], map[11 * 16]),
        (32, 32, 0, 32, 0)
    );
}

#[test]
fn fill_uses_each_panes_own_scroll() {
    let (w, h) = (304, 192);
    let mut old = picture(w, h);
    for y in 0..80 {
        for x in [64, 192] {
            old.y[y * w + x..y * w + x + 32].fill(240);
        }
    }
    let mut next = shift(&old, 32, 128, h - 32);
    for y in 0..h - 48 {
        let src = (y + 48) * w;
        next.y[y * w + 128..(y + 1) * w].copy_from_slice(&old.y[src + 128..src + w]);
    }
    let map = hints(&old, &next).unwrap();
    for (c, &hint) in map[..w / 16].iter().enumerate() {
        let dy = match c {
            4 | 5 | 12 | 13 => 0,
            0..=7 => 32,
            _ => 48,
        };
        assert_eq!(hint, dy, "{c}");
    }
}

#[test]
fn scroll_match_and_agreement_thresholds() {
    let w = 128;
    let block = 32 * w;
    // Each matched block covers two bands. Only the first `agree` share a step.
    for (bands, matched, agree, found) in [
        (32, 4, 2, true),
        (32, 4, 1, false),
        (33, 4, 2, false),
        (96, 10, 9, true),
        (96, 10, 8, false),
    ] {
        let old = picture(w, bands * 16);
        let mut next = old.clone();
        next.y.fill(0);
        for i in 0..matched {
            let step = if i < agree { 1 } else { i + 1 };
            let src = (i + step) * block;
            next.y[i * block..(i + 1) * block].copy_from_slice(&old.y[src..src + block]);
        }
        assert_eq!(hints(&old, &next).is_some(), found, "{bands} {agree}");
    }
}

#[test]
fn repeated_rows_with_conflicting_steps_are_not_a_scroll() {
    let (w, h) = (256, 384);
    let mut old = picture(w, h);
    old.y.copy_within(..32 * w, 160 * w);
    let mut next = old.clone();
    next.y.fill(0);
    for y in [64, 192, 256] {
        next.y[y * w..(y + 32) * w].copy_from_slice(&old.y[..32 * w]);
    }
    assert!(hints(&old, &next).is_none());
}

#[test]
fn panes_scrolling_in_opposite_directions() {
    for h in [384, 400] {
        let w = 256;
        let old = picture(w, h);
        let mut next = old.clone();
        next.y.fill(0);
        for y in 32..128 {
            let left = (y + 32) * w;
            let right = (y - 32) * w + 128;
            next.y[y * w..y * w + 128].copy_from_slice(&old.y[left..left + 128]);
            next.y[y * w + 128..(y + 1) * w].copy_from_slice(&old.y[right..right + 128]);
        }
        let map = hints(&old, &next).unwrap();
        assert_eq!((map[2 * 16], map[2 * 16 + 8]), (32, -32));
    }
}

#[test]
fn small_scrolling_pane_beside_a_large_change() {
    let w = 256;
    for (h, found) in [(128, true), (256, true), (272, false)] {
        let old = picture(w, h);
        let mut next = shift(&old, 32, w, 32);
        next.y[32 * w..].fill(0);
        for row in next.y[..32 * w].chunks_mut(w) {
            row[128..].fill(0);
        }
        assert_eq!(hints(&old, &next).is_some(), found, "{h}");
    }
}

#[test]
fn small_changes_few_votes_and_small_parts_of_the_change() {
    let old = picture(384, 192);
    for (w, h) in [(0, 0), (32, 32), (384, 32), (112, 128)] {
        assert!(hints(&old, &shift(&old, 37, w, h)).is_none());
    }
    for (height, changed, found) in [(23, 96, false), (24, 96, true), (24, 192, true)] {
        let mut next = old.clone();
        next.video(1);
        next.y[..height * 384].copy_from_slice(&old.y[37 * 384..(37 + height) * 384]);
        next.y[changed * 384..].copy_from_slice(&old.y[changed * 384..]);
        assert_eq!(hints(&old, &next).is_some(), found, "{height} of {changed}");
    }
}

#[test]
fn uninformative_rows_do_not_vote() {
    for flat in [false, true] {
        let mut old = picture(256, 192);
        for y in 0..192 {
            if flat {
                old.y[y * 256..(y + 1) * 256].fill(y as u8);
            } else {
                let start = (y % 32) * 256;
                old.y.copy_within(start..start + 256, y * 256);
            }
        }
        assert!(hints(&old, &shift(&old, 37, 256, 144)).is_none());
    }
}

#[test]
fn diagonal_drag_is_not_a_scroll() {
    let old = picture(384, 192);
    let mut next = old.clone();
    for y in 0..144 {
        let dst = (y + 20) * 384 + 52;
        let src = (y + 16) * 384 + 32;
        next.y[dst..dst + 224].copy_from_slice(&old.y[src..src + 224]);
    }
    assert!(hints(&old, &next).is_none());
}

#[test]
fn detector_output_is_pinned() {
    const DIGEST: u64 = 0xf508f94e66307fb8;
    const FOUND: usize = 75;

    let mut digest = 0xcbf2_9ce4_8422_2325u64;
    let mut found = 0usize;
    let mut fold = |hints: Option<&[i16]>| {
        let mut byte = |b: u8| digest = (digest ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
        byte(u8::from(hints.is_some()));
        if let Some(hints) = hints {
            found += 1;
            for &dy in hints {
                for b in dy.to_le_bytes() {
                    byte(b);
                }
            }
        }
    };

    // Keep an independent signature history for each kind of damage information.
    let (w, h) = (638usize, 365usize);
    let [mut exact, mut coarse, mut blind] = [(); 3].map(|_| Scroll::new(w, h).unwrap());
    let mut previous = None::<Picture>;
    let mut play = |next: &Picture, search: bool| {
        let mut still = previous.as_ref().map(|old| still_map(old, next));
        let view = next.view();
        fold(exact.detect(&view, still.as_deref(), search));
        if let Some(map) = &mut still {
            for row in map.chunks_mut(w.div_ceil(16)) {
                if row.contains(&0) {
                    row.fill(0);
                }
            }
        }
        fold(coarse.detect(&view, still.as_deref(), search));
        fold(blind.detect(&view, None, search));
        previous = Some(next.clone());
    };

    let base = picture(w, h);
    play(&base, false);
    play(&base, true);

    // Returning to the original scrolls back down. The last two steps leave
    // exactly 24 and 23 votes per strip, straddling the minimum.
    for dy in [1, 7, 16, 17, 37, 96, 193, 237, h - 24, h - 23] {
        let mut up = shift(&base, dy, w, h - dy);
        up.y[(h - dy) * w..].fill(220);
        play(&up, true);
        play(&base, true);
    }

    // Still margins on both sides, a fixed gutter and a lone dirty edge cell.
    let mut pane = base.clone();
    for y in 32..320 {
        for x in [128..240, 256..384] {
            let dst = y * w + x.start;
            let src = dst + 21 * w;
            pane.y[dst..dst + x.len()].copy_from_slice(&base.y[src..src + x.len()]);
        }
    }
    pane.y[(h - 1) * w + 592] ^= 1;
    play(&pane, true);
    play(&base, true);

    // Even a skipped search must refresh both panes for the reverse motion.
    let mut panes = shift(&base, 37, 256, h - 37);
    for y in 19..h {
        let src = (y - 19) * w;
        panes.y[y * w + 256..(y + 1) * w].copy_from_slice(&base.y[src + 256..src + w]);
    }
    play(&panes, false);
    play(&base, true);

    let mut typed = base.clone();
    for x in [64, 72, 80, 88] {
        typed.texture(1, x, 80, x + 7, 92, 0);
        play(&typed, true);
    }
    let mut video = shift(&typed, 29, w, h - 29);
    play(&video, true);

    // Use Picture::video's seeded xorshift inside a window, then drag it diagonally.
    let mut noise = base.clone();
    for f in 1..=3 {
        noise.video(f);
        for y in 64..288 {
            let start = y * w + 160;
            video.y[start..start + 320].copy_from_slice(&noise.y[start..start + 320]);
        }
        play(&video, true);
    }
    let mut drag = video.clone();
    for y in 64..288 {
        let src = y * w + 160;
        let dst = src + 20 * w + 52;
        drag.y[dst..dst + 320].copy_from_slice(&video.y[src..src + 320]);
    }
    play(&drag, true);

    // Two matching bands out of 115 fail even with unanimous votes. Eight
    // pass the 1/16 agreement exception but fall short of the usual 1/4.
    for height in [32, 128] {
        noise.video(height);
        for y in 0..height {
            let src = (y + 32) * w;
            noise.y[y * w..y * w + 128].copy_from_slice(&drag.y[src..src + 128]);
        }
        play(&noise, true);
        drag.clone_from(&noise);
    }

    // More than four copies on the left, flat samples on the right.
    let mut rows = base.clone();
    for y in 0..h {
        let src = (y % 32) * w;
        rows.y.copy_within(src..src + 256, y * w);
        rows.y[y * w + 256..(y + 1) * w].fill(y as u8);
    }
    play(&rows, false);
    play(&shift(&rows, 37, w, h - 37), true);

    // Four copies still vote. A fifth makes every textured row ambiguous.
    for copies in [4, 5] {
        let mut rows = base.clone();
        let block = 64 * w;
        for i in 1..copies {
            rows.y.copy_within(..block, i * block);
        }
        rows.y[copies * block..].fill(0);
        play(&rows, false);
        play(&shift(&rows, 16, w, h - 16), true);
    }

    // Two copies make a tie in the first strip that its neighbor can break.
    let mut ties = base.clone();
    for y in 64..128 {
        ties.y.copy_within(y * w..y * w + 128, (y + 128) * w);
    }
    play(&ties, false);
    let tied = shift(&ties, 64, w, 64);
    play(&tied, true);

    // Cover the test-only sign reversal with a full-width scroll.
    blind.wrong = true;
    let last = shift(&tied, 17, w, h - 17);
    fold(blind.detect(&last.view(), None, true));

    assert_eq!(
        (digest, found),
        (DIGEST, FOUND),
        "const DIGEST: u64 = {digest:#018x}; const FOUND: usize = {found};"
    );
}

#[cfg(x264_scroll_hints)]
mod x264 {
    use super::super::*;
    use crate::encoder::x264::X264;

    const DY: usize = 320;

    fn textured(w: usize, h: usize) -> Picture {
        let mut p = Picture::new(w, h);
        let mut seed = 41u32;
        for row in p.y.chunks_exact_mut(p.w) {
            for run in row.chunks_mut(4) {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                run.fill(32 + (seed >> 25) as u8);
            }
        }
        p
    }

    fn stream(old: &Picture, next: &Picture, hints: Hints, dy: i16) -> Vec<u8> {
        let cfg = EncoderConfig {
            threads: 2,
            rate: RateConfig::new(16.0, 0, 30),
            ..config(Backend::X264, old.w as u32, old.h as u32, 0)
        };
        let mut enc = X264::new(&cfg).unwrap();
        enc.scroll_hints(hints != Hints::Off, hints == Hints::Wrong);
        let key = encode_one(&mut enc, old, 0, true);
        assert_eq!(enc.last_scroll, None);
        let frame = encode_one(&mut enc, next, 33, false);
        assert!(!frame[0].keyframe);
        let expected = match hints {
            Hints::Off => None,
            _ if dy == 0 => None,
            Hints::On => Some(dy),
            Hints::Wrong => Some(-dy),
        };
        assert_eq!(enc.last_scroll, expected);
        assert!(enc.drain().unwrap().is_empty());
        [key[0].data.as_slice(), frame[0].data.as_slice()].concat()
    }

    #[test]
    fn a_scroll_past_the_search_range_saves_at_least_twenty_percent() {
        let old = textured(478, 798);
        let next = super::shift(&old, DY, old.w, old.h - DY);
        let bytes = |hints| stream(&old, &next, hints, DY as i16).len();
        let plain = bytes(Hints::Off);
        let hinted = bytes(Hints::On);
        assert!(5 * hinted <= 4 * plain, "{hinted} vs {plain}");
    }

    #[test]
    fn scroll_hints_stop_above_4000_rows() {
        for (h, active) in [(4000, true), (4002, false)] {
            let old = textured(128, h);
            let next = super::shift(&old, DY, old.w, h - DY);
            let plain = stream(&old, &next, Hints::Off, DY as i16);
            let hinted = stream(&old, &next, Hints::On, DY as i16);
            assert_eq!(hinted != plain, active, "height {h}");
        }
    }

    #[test]
    fn no_scroll_is_byte_identical() {
        let old = textured(478, 798);
        let mut next = old.clone();
        next.video(1);
        for p in [&old, &next] {
            assert!(stream(&old, p, Hints::Off, 0) == stream(&old, p, Hints::On, 0));
        }
    }

    #[test]
    fn wrong_hints_decode_close_and_stay_within_25_percent_of_off() {
        if without_ffmpeg("x264 scroll hints") {
            return;
        }
        let old = textured(478, 798);
        let next = super::shift(&old, DY, old.w, old.h - DY);
        let data = stream(&old, &next, Hints::Wrong, DY as i16);
        let off = stream(&old, &next, Hints::Off, DY as i16).len();
        let wrong = data.len();
        let on = stream(&old, &next, Hints::On, DY as i16).len();
        eprintln!("off {off} bytes, wrong {wrong} bytes, on {on} bytes");
        assert!(
            wrong * 100 <= off * 125,
            "wrong hints {wrong} bytes, off {off}: more than 25 % above off"
        );
        let (size, frames, y) = decode_as(&data, Codec::H264);
        assert_eq!((size, frames), ((next.w, next.h), 2));
        let psnr = luma_psnr(&y, size.0, &next);
        assert!(psnr > 35.0, "{psnr} dB");
    }
}
