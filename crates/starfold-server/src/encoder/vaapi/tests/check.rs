use super::*;
use crate::encoder::vaapi::check::{self, Page};
use crate::encoder::vaapi::decode::Shown;

const SIZES: [(u32, u32); 6] = [
    (128, 128),
    (640, 352),
    (801, 601),
    (1366, 768),
    (1920, 1080),
    (3840, 2160),
];

/// `page` as a decoder would give it back, each sample changed by `f(plane, x, y, value)`.
fn shown(page: &Page, f: impl Fn(usize, usize, usize, u8) -> u8) -> Shown {
    let v = page.view();
    let (w, h) = (v.width as usize, v.height as usize);
    let (width, height) = (w.next_multiple_of(2), h.next_multiple_of(2));
    let mut nv12 = vec![0; width * height * 3 / 2];
    for y in 0..height {
        for x in 0..width {
            let s = v.y[y.min(h - 1) * v.stride_y + x.min(w - 1)];
            nv12[y * width + x] = f(0, x, y, s);
        }
    }
    for y in 0..height / 2 {
        for x in 0..width / 2 {
            let (i, o) = (y * v.stride_uv + x, (height + y) * width + 2 * x);
            nv12[o] = f(1, x, y, v.u[i]);
            nv12[o + 1] = f(2, x, y, v.v[i]);
        }
    }
    Shown {
        width,
        height,
        nv12,
    }
}

fn page((w, h): (u32, u32), n: usize) -> Page {
    let mut p = Page::new(w, h);
    p.draw(n);
    p
}

/// As far off as x264 and x265 are at the check's lowest rate, their worst blocks included.
#[test]
fn a_faithful_picture_passes() {
    let noise = |plane: usize, x: usize, y: usize, v: u8| {
        let block = if plane == 0 { 16 } else { 8 };
        let by = match (plane, x / block % 4 == 1 && y / block % 4 == 2) {
            (0, true) => 44,
            (0, false) => 16,
            (_, true) => 13,
            _ => 6,
        };
        match (x + y) % 2 {
            0 => v.saturating_add(by),
            _ => v.saturating_sub(by),
        }
    };
    for size in SIZES {
        for n in 0..7 {
            let p = page(size, n);
            p.compare(&shown(&p, |_, _, _, v| v)).unwrap();
            p.compare(&shown(&p, noise)).unwrap();
        }
    }
}

/// `v` with its distance from `mid` multiplied.
fn scaled(v: u8, mid: f64, by: f64) -> u8 {
    (mid + (v as f64 - mid) * by).clamp(0.0, 255.0) as u8
}

#[test]
fn a_wrong_picture_does_not_pass() {
    type Change = fn(usize, u8) -> u8;
    let changes: [(&str, Change); 10] = [
        ("grey", |_, _| 128),
        ("no colour", |i, v| if i == 0 { v } else { 128 }),
        ("too bright", |i, v| v.saturating_add(10 * (i == 0) as u8)),
        ("too dark", |i, v| v.saturating_sub(10 * (i == 0) as u8)),
        ("half the contrast", |i, v| match i {
            0 => scaled(v, 128.0, 0.5),
            _ => v,
        }),
        ("faded", |i, v| match i {
            0 => v,
            _ => scaled(v, 128.0, 0.7),
        }),
        ("tinted", |i, v| match i {
            0 => v,
            1 => v.saturating_add(12),
            _ => v.saturating_sub(12),
        }),
        ("squeezed to limited range", |i, v| match i {
            0 => 16 + (v as u32 * 219 / 255) as u8,
            _ => scaled(v, 128.0, 224.0 / 255.0),
        }),
        ("stretched to full range", |i, v| match i {
            0 => scaled(v.saturating_sub(16), 0.0, 255.0 / 219.0),
            _ => scaled(v, 128.0, 255.0 / 224.0),
        }),
        ("one bit lost", |_, v| v & 0x7f),
    ];
    for size in SIZES {
        for n in if size.0 > 1000 { 4..5 } else { 1..7 } {
            let p = page(size, n);
            let fails = |what: &str, wrong: &Shown| {
                assert!(p.compare(wrong).is_err(), "{size:?}, picture {n}: {what}");
            };
            for (what, f) in changes {
                fails(what, &shown(&p, |i, _, _, v| f(i, v)));
            }
            fails("the one before", &shown(&page(size, n - 1), |_, _, _, v| v));
            let mut wrong = shown(&p, |_, _, _, v| v);
            let (w, h) = (wrong.width, wrong.height);
            wrong.nv12.copy_within(2 * w..h * w, 0);
            fails("two rows off", &wrong);
            let mut wrong = shown(&p, |_, _, _, v| v);
            wrong.nv12[..w * h].copy_within(2.., 0);
            fails("two columns off", &wrong);
            let mut wrong = shown(&p, |_, _, _, v| v);
            let (pairs, _) = wrong.nv12[w * h..].as_chunks_mut::<2>();
            pairs.iter_mut().for_each(|c| c.swap(0, 1));
            fails("chroma swapped", &wrong);
        }
    }
}

/// Damage in one place: a grey macroblock, or an area that shows the picture before.
#[test]
fn a_broken_part_does_not_pass() {
    for size in SIZES {
        let (now, before) = (page(size, 3), page(size, 2));
        let old = shown(&before, |_, _, _, v| v);
        let mut got = shown(&now, |_, _, _, v| v);
        let (w, h) = (got.width, got.height);
        let good = got.nv12.clone();
        let area = if h > 1088 { 128 } else { 64 };
        for (side, step, stale) in [(16, 16, false), (area, area / 2, true)] {
            let last = |all: usize| (all / 16 * 16).saturating_sub(side);
            let places = |all: usize| (0..last(all)).step_by(step).chain([last(all)]);
            let probes = places(h).flat_map(|y| places(w).map(move |x| (x, y)));
            let every = (w * h / (step * step)).div_ceil(if w > 1000 { 7 } else { 40 });
            for (x, y) in probes.step_by(every) {
                let rows = (y..y + side).chain((0..side / 2).map(|r| h + y / 2 + r));
                for row in rows.clone() {
                    let part = row * w + x..row * w + (x + side).min(w);
                    match stale {
                        true => got.nv12[part.clone()].copy_from_slice(&old.nv12[part]),
                        false => got.nv12[part].fill(128),
                    }
                }
                assert!(now.compare(&got).is_err(), "{size:?}: {side} at {x}, {y}");
                for row in rows {
                    let part = row * w + x..row * w + (x + side).min(w);
                    got.nv12[part.clone()].copy_from_slice(&good[part]);
                }
            }
        }
        now.compare(&got).unwrap();
    }
}

/// Rows of blocks that are too dark or have the wrong colour, everything else being right.
#[test]
fn a_damaged_band_does_not_pass() {
    for size in SIZES {
        let p = page(size, 3);
        let last = size.1 as usize / 16 * 16 - 64;
        for top in (0..last).step_by((last / 80).max(1) * 16).chain([last]) {
            for luma in [true, false] {
                let band = |plane: usize, _: usize, y: usize, v: u8| {
                    let y = if plane == 0 { y } else { 2 * y };
                    match (top..top + 64).contains(&y) && luma == (plane == 0) {
                        true if luma => v.saturating_sub(60),
                        true => v + 24,
                        false => v,
                    }
                };
                let e = p.compare(&shown(&p, band));
                assert!(e.is_err(), "{size:?}: luma {luma} from row {top}");
            }
        }
    }
}

/// The check asks for no rate that has no level where the stream's own has one.
#[test]
fn a_session_opens_for_the_check_wherever_a_stream_does() {
    for (codec, profile, extra) in [
        (Codec::H264, ffi::PROFILE_H264_HIGH, vec![]),
        (Codec::Hevc, ffi::PROFILE_HEVC_MAIN, vec![]),
        (
            Codec::Av1,
            ffi::PROFILE_AV1_0,
            vec![Some(0x1f), Some(3 << 2 | 4 << 4)],
        ),
    ] {
        let mut opened = 0;
        for fps in [30, 60, 165, 250, 500] {
            let open = |c: &EncoderConfig| {
                let (mut fake, _) = Fake::new(profile, |_| vec![0xa5; 24]);
                fake.extra = extra.clone();
                session(Box::new(fake), c).map(|_| ())
            };
            let c = at_fps(cfg(codec, 1280, 720), fps);
            if open(&c).is_ok() {
                open(&check::config(&c)).unwrap_or_else(|e| panic!("{codec:?} at {fps}: {e}"));
                opened += 1;
            }
        }
        assert!(opened >= 3, "{codec:?}: {opened}");
    }
}

#[test]
fn another_size_does_not_pass() {
    let p = page((640, 352), 0);
    let e = p.compare(&shown(&page((640, 368), 0), |_, _, _, v| v));
    assert_eq!(e.unwrap_err(), "a 640x352 picture came back as 640x368");
}
