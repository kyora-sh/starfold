//! What a VA-API session has to show before anything is streamed from it: a scrolling page
//! of text and coloured blocks, coded with two rate changes and a second key frame on the
//! way, decoded again on the same device and compared with its source.

use super::decode::{Decoder, Shown};
use crate::encoder::{
    Codec, EncodeError, EncodeOptions, EncoderConfig, FrameView, RateConfig, VideoEncoder,
};

/// The least a block may look like its source, in dB, luma and chroma. On this page a picture
/// that is grey stays under 8 and 12 in its worst block, the one before under 4 and 10; at
/// [`KBIT`], x264 and x265 stay over 14 and 25, their worst blocks being text.
const FLOOR: (f64, f64) = (12.0, 20.0);
/// The most a plane's dark or light samples may be off on average: x264 and x265 stay under
/// 2.5, a wrong value range is over 14 in luma, colours faded by a third over 14 in chroma.
const OFF: f64 = 5.0;
/// The most an area of [`AREA`] by [`AREA`] blocks may be too bright or too dark on average, and
/// its colours off: x264 and x265 stay under 7 and 5.
const TILT: (f64, f64) = (12.0, 8.0);
const AREA: usize = 4;
/// A picture of the page isn't checked at less than this, nor at a worse quality than
/// [`QUALITY`]: an honest one would look wrong too.
const KBIT: u32 = 1000;
/// The highest rate with a level in both H.264 and HEVC.
const MOST: u32 = 240_000;
const QUALITY: f32 = 30.0;
const BLOCK: usize = 16;
/// The largest size of the text and small blocks in the middle. Around them are blocks that
/// grow with the picture, so that large ones don't need more bits.
const PAGE: (usize, usize) = (512, 256);
/// How far everything moves up from one picture to the next.
const SCROLL: usize = 10;

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Key,
    Next,
    /// A higher rate first, as a stream's first key frame asks for, and a lower quality, for a
    /// session without a rate. It may need a key frame.
    Raise,
    /// The old rate and quality again.
    Lower,
}

const STEPS: [Step; 7] = [
    Step::Key,
    Step::Next,
    Step::Next,
    Step::Raise,
    Step::Lower,
    Step::Key,
    Step::Next,
];

pub struct Page {
    w: usize,
    h: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

fn mix(a: usize, b: usize, salt: u32) -> usize {
    let mut x = (a as u32).wrapping_mul(0x9E37_79B1) ^ (b as u32).wrapping_mul(0x85EB_CA77) ^ salt;
    x ^= x >> 15;
    x = x.wrapping_mul(0x2C1B_3C6D);
    (x ^ x >> 12) as usize
}

/// Blocks of `size`, each far in brightness and colour from grey and from the ones beside it.
fn blocks(x: usize, y: usize, size: usize, salt: u32) -> [u8; 3] {
    let (col, row) = (x / size, y / size);
    let c = mix(col, row, salt);
    let (low, high) = ([60, 80, 100], [156, 176, 196]);
    let (l, u, v) = match (col + row) % 2 {
        0 => ([192, 212, 232], high, low),
        _ => ([24, 44, 64], low, high),
    };
    [l[c % 3], u[(c >> 8) % 3], v[(c >> 16) % 3]]
}

impl Page {
    pub fn new(w: u32, h: u32) -> Page {
        let (w, h) = (w as usize, h as usize);
        let c = w.div_ceil(2) * h.div_ceil(2);
        Page {
            w,
            h,
            y: vec![0; w * h],
            u: vec![0; c],
            v: vec![0; c],
        }
    }

    /// Y, U and V of the middle at `x`, `y`.
    fn at(x: usize, y: usize, width: usize) -> [u8; 3] {
        if x >= width / 2 {
            return blocks(x, y, BLOCK, 2);
        }
        let (col, row) = (x / 4, y / 4);
        let ink = col % 5 < 4 && row % 8 < 6 && mix(col, row, 1) % 5 < 2;
        [if ink { 24 } else { 232 }, 128, 128]
    }

    /// Draws picture `n`.
    pub fn draw(&mut self, n: usize) {
        let (w, h, up) = (self.w, self.h, SCROLL * n);
        let size = (h / 16 / BLOCK * BLOCK).max(32);
        let planes = [(&mut self.y, 1), (&mut self.u, 2), (&mut self.v, 2)];
        for (i, (plane, by)) in planes.into_iter().enumerate() {
            let stride = w.div_ceil(by);
            for row in 0..h.div_ceil(by) {
                let (at, y) = (row * stride, row * by + up);
                if row > 0 && y / size == (y - by) / size {
                    plane.copy_within(at - stride..at, at);
                    continue;
                }
                for (x, s) in plane[at..at + stride].iter_mut().enumerate() {
                    *s = blocks(x * by, y, size, 3)[i];
                }
            }
        }
        let (pw, ph) = (w.min(PAGE.0), h.min(PAGE.1));
        let aligned = |v: usize| v / 2 / BLOCK * BLOCK;
        let (left, top) = (aligned(w - pw), aligned(h - ph));
        for y in 0..ph {
            for x in 0..pw {
                let [l, u, v] = Page::at(x, y + up, pw);
                self.y[(top + y) * w + left + x] = l;
                if (x | y) & 1 == 0 {
                    let i = (top + y) / 2 * w.div_ceil(2) + (left + x) / 2;
                    self.u[i] = u;
                    self.v[i] = v;
                }
            }
        }
    }

    pub fn view(&self) -> FrameView<'_> {
        FrameView {
            width: self.w as u32,
            height: self.h as u32,
            y: &self.y,
            u: &self.u,
            v: &self.v,
            stride_y: self.w,
            stride_uv: self.w.div_ceil(2),
        }
    }

    /// Whether `got` shows this picture.
    pub fn compare(&self, got: &Shown) -> Result<(), String> {
        let even = (self.w.next_multiple_of(2), self.h.next_multiple_of(2));
        if (got.width, got.height) != even {
            return Err(format!(
                "a {}x{} picture came back as {}x{}",
                self.w, self.h, got.width, got.height
            ));
        }
        let (luma, chroma) = got.nv12.split_at(even.0 * even.1);
        let half = (self.w.div_ceil(2), self.h.div_ceil(2));
        let (pairs, _) = chroma.as_chunks::<2>();
        let plane = |i: usize| pairs.iter().map(|c| c[i]).collect::<Vec<u8>>();
        let y = distance(&self.y, luma, (self.w, self.h), even.0, BLOCK);
        let u = distance(&self.u, &plane(0), half, half.0, BLOCK / 2);
        let v = distance(&self.v, &plane(1), half, half.0, BLOCK / 2);
        let good = y.worst >= FLOOR.0
            && u.worst.min(v.worst) >= FLOOR.1
            && y.off.max(u.off).max(v.off) <= OFF
            && y.tilt <= TILT.0
            && u.tilt.max(v.tilt) <= TILT.1;
        if !good {
            return Err(format!(
                "it doesn't show what was coded: {:.1}, {:.1} and {:.1} dB in the worst block, \
                 levels off by {:.1}, {:.1} and {:.1}, in the worst area by {:.1}, {:.1} and {:.1}",
                y.worst, u.worst, v.worst, y.off, u.off, v.off, y.tilt, u.tilt, v.tilt
            ));
        }
        Ok(())
    }
}

/// How far a plane is from its source.
struct Distance {
    /// The PSNR of the worst block.
    worst: f64,
    /// How far the samples under or over the middle are off on average, whichever is more.
    off: f64,
    /// How far the worst area is off on average.
    tilt: f64,
}

/// Compares `got`, with rows of `pitch`, with `src`.
fn distance(
    src: &[u8],
    got: &[u8],
    (w, h): (usize, usize),
    pitch: usize,
    block: usize,
) -> Distance {
    let areas = |all: usize| (all / (block * AREA)).max(1);
    let (across, down) = (areas(w), areas(h));
    let mut tilts = vec![(0i64, 0i64); across * down];
    let (mut most, mut sides) = (0f64, [(0i64, 0i64); 2]);
    for (n, top) in (0..h).step_by(block).enumerate() {
        let bottom = (top + block).min(h);
        let mut sums = vec![(0u32, 0i32); w.div_ceil(block)];
        for y in top..bottom {
            let (a, b) = (&src[y * w..][..w], &got[y * pitch..][..w]);
            let mut row = [(0i32, 0i32); 2];
            for (sum, (a, b)) in sums.iter_mut().zip(a.chunks(block).zip(b.chunks(block))) {
                for (&a, &b) in a.iter().zip(b) {
                    let (d, dark, light) = (b as i32 - a as i32, a < 128, a > 128);
                    *sum = (sum.0 + (d * d) as u32, sum.1 + d);
                    row[0] = (row[0].0 + d * dark as i32, row[0].1 + dark as i32);
                    row[1] = (row[1].0 + d * light as i32, row[1].1 + light as i32);
                }
            }
            for (side, row) in sides.iter_mut().zip(row) {
                *side = (side.0 + row.0 as i64, side.1 + row.1 as i64);
            }
        }
        for (i, &(squares, by)) in sums.iter().enumerate() {
            let samples = (bottom - top) * block.min(w - i * block);
            most = most.max(squares as f64 / samples as f64);
            let area = (n / AREA).min(down - 1) * across + (i / AREA).min(across - 1);
            tilts[area].0 += by as i64;
            tilts[area].1 += samples as i64;
        }
    }
    let mean = |&(sum, n): &(i64, i64)| sum.abs() as f64 / n.max(1) as f64;
    Distance {
        worst: match most {
            0.0 => 99.0,
            m => 10.0 * (65025.0 / m).log10(),
        },
        off: sides.iter().map(mean).fold(0.0, f64::max),
        tilt: tilts.iter().map(mean).fold(0.0, f64::max),
    }
}

/// `cfg` as a session to check is opened: at a rate the page can be judged at. AV1 pictures
/// aren't judged, and keep theirs.
pub fn config(cfg: &EncoderConfig) -> EncoderConfig {
    let r = &cfg.rate;
    let kbps = match r.max_kbps {
        k if k == 0 || cfg.codec == Codec::Av1 => k,
        k => k.max(r.fps.max(1).saturating_mul(KBIT).min(MOST)),
    };
    EncoderConfig {
        rate: RateConfig::new(r.quality.min(QUALITY), kbps, r.fps),
        ..cfg.clone()
    }
}

fn raised(r: &RateConfig) -> RateConfig {
    RateConfig::new(r.quality + 6.0, r.max_kbps.saturating_mul(2), r.fps)
}

/// Runs the check on `enc`, a new session for `cfg`, which is from [`config`]. Without a
/// `decoder` (AV1, which [`Decoder`] doesn't read) it ends at the units' shape.
pub fn run(
    enc: &mut dyn VideoEncoder,
    cfg: &EncoderConfig,
    mut decoder: Option<Decoder>,
) -> Result<(), EncodeError> {
    let mut page = Page::new(cfg.width, cfg.height);
    for (n, &step) in STEPS.iter().enumerate() {
        page.draw(n);
        let failed = |e: String| EncodeError(format!("picture {}: {e}", n + 1));
        let rate = match step {
            Step::Raise => Some(raised(&cfg.rate)),
            Step::Lower => Some(cfg.rate),
            _ => None,
        };
        if let Some(r) = rate {
            enc.set_rate(r)
                .map_err(|e| failed(format!("a rate change: {e}")))?;
        }
        let key = step == Step::Key;
        let opts = EncodeOptions {
            pts_ms: n as i64 * 1000 / cfg.fps.max(1) as i64,
            force_keyframe: key,
            ..Default::default()
        };
        let units = enc.encode(&page.view(), opts).map_err(|e| failed(e.0))?;
        let [unit] = units.as_slice() else {
            return Err(failed(format!("came out as {} units", units.len())));
        };
        if (key && !unit.keyframe) || (!key && step != Step::Raise && unit.keyframe) {
            return Err(failed("came out as the wrong kind of picture".into()));
        }
        if n == 0 && unit.config.is_none() {
            return Err(failed("came out without a stream config".into()));
        }
        if let Some(d) = &mut decoder {
            let shown = d.decode(&unit.data).map_err(|e| failed(e.0))?;
            page.compare(&shown).map_err(failed)?;
        }
    }
    Ok(())
}
