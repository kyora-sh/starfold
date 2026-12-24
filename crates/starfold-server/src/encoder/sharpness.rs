//! How coarse each macroblock of a stream's picture still is, for the encoders that sharpen a
//! paint-over by QP.

use super::Refine;

/// What one QP step costs per macroblock, until a frame says otherwise: desktop text is
/// 1.3 to 2, a screen packed with it 5 to 15. Starting high makes the first pass a small one,
/// starting low one that blocks input.
const REFINE_COST: f64 = 5.0;
const REFINE_COST_RANGE: (f64, f64) = (1.0, 15.0);
/// Passes in a row that brought nothing after which the picture is left as it is.
const REFINE_FRUITLESS: u8 = 8;
/// An encoder can't vouch for a macroblock at this QP: it is a step above the coarsest, 51.
pub(crate) const UNKNOWN_QP: i32 = 52;

/// How an encoder takes a pass that is too much for one frame.
#[derive(Clone, Copy)]
pub(crate) struct Parts {
    /// The macroblocks along each side of the areas it codes as one. None: it can't leave any
    /// out, so a pass is always over the whole picture.
    pub(crate) area: Option<usize>,
    /// The QP steps a pass goes down at least.
    pub(crate) steps: i32,
    /// Its frames touch blocks they don't code, so the pass at this QP that takes the last coarse
    /// blocks is over the whole picture.
    pub(crate) whole_at: Option<i32>,
}

/// How coarse each macroblock still is, and what sharpening them costs. A QP step costs the
/// same below 28 and less and less above it, down to almost nothing at 51 (1080p text,
/// measured). A pass takes every macroblock coarser than its QP, changed or not, unless it leaves
/// that one out.
pub(crate) struct Sharpness {
    /// No macroblock is coarser than this.
    pub(crate) qp: Vec<u8>,
    /// What the last pass left out.
    held: Vec<bool>,
    cols: usize,
    parts: Parts,
    /// The rows of the last change.
    changed: (usize, usize),
    cost: f64,
    /// The least all QPs came to since the picture moved, and the passes that left it there.
    lowest: u64,
    fruitless: u8,
    pub(crate) off: bool,
}

/// What a macroblock at each QP costs to sharpen to `qp`, in units of `cost`.
fn costs(qp: i32) -> [f64; 53] {
    let mut c = [0.0; 53];
    for q in qp.max(0) as usize + 1..53 {
        c[q] = c[q - 1] + ((53 - q) as f64 / 24.0).min(1.0);
    }
    c
}

impl Sharpness {
    pub(crate) fn new(cols: usize, rows: usize, qp: i32, parts: Parts) -> Self {
        Sharpness {
            qp: vec![qp as u8; cols * rows],
            held: vec![false; cols * rows],
            cols,
            parts,
            changed: (0, 0),
            cost: REFINE_COST,
            lowest: u64::MAX,
            fruitless: 0,
            off: false,
        }
    }

    fn top(&self) -> i32 {
        self.qp.iter().copied().max().unwrap_or(0) as i32
    }

    /// A frame went out under rate control at `qp`, touching what `static_mbs` doesn't mark and,
    /// where areas are coded as one, all of each area it touched.
    pub(crate) fn moved(&mut self, qp: i32, static_mbs: Option<&[u8]>) {
        (self.lowest, self.fruitless) = (u64::MAX, 0);
        self.changed = (0, 0);
        let Some(m) = static_mbs.filter(|m| m.len() == self.qp.len()) else {
            return self.qp.fill(qp as u8);
        };
        let area = self.parts.area.unwrap_or(1);
        let mut rows = (usize::MAX, 0);
        for i in (0..m.len()).filter(|&i| m[i] == 0) {
            let (x, y) = (i % self.cols, i / self.cols);
            rows = (rows.0.min(y), y);
            // An area is as coarse all over.
            if self.qp[i] != qp as u8 {
                for i in self.area(x / area * area, y / area * area, area) {
                    self.qp[i] = qp as u8;
                }
            }
        }
        if rows.0 <= rows.1 {
            self.changed = rows;
        }
    }

    /// The frame that just moved the picture brought back one that stood at `qps`. It smeared
    /// that one as well, so a block asks for the pass that takes everything.
    #[cfg(feature = "libaom")]
    pub(crate) fn back(&mut self, qps: &[u8]) {
        self.qp.copy_from_slice(qps);
        self.qp[0] = UNKNOWN_QP as u8;
    }

    /// The macroblocks of the area at column `x` and row `y`.
    fn area(&self, x: usize, y: usize, area: usize) -> impl Iterator<Item = usize> + Clone + use<> {
        let (cols, rows) = (self.cols, self.qp.len() / self.cols);
        (y..(y + area).min(rows))
            .flat_map(move |y| (x..(x + area).min(cols)).map(move |x| y * cols + x))
    }

    /// A picture went out coded at `qps`, each macroblock's in the low 7 bits. They hold for the
    /// macroblocks `static_mbs` marks and, without it, for all: one that moved may be a copy of
    /// something coarser.
    #[cfg(feature = "x264")]
    pub(crate) fn coded(&mut self, qps: &[u8], static_mbs: Option<&[u8]>) {
        for (i, (q, &c)) in self.qp.iter_mut().zip(qps).enumerate() {
            if static_mbs.is_none_or(|m| m[i] != 0) {
                *q = (c & 0x7f).min(UNKNOWN_QP as u8);
            }
        }
        self.settle();
    }

    fn sum(&self) -> u64 {
        self.qp.iter().map(|&q| q as u64).sum()
    }

    /// Counts the pass that just went out unless it left the picture sharper than any before.
    fn settle(&mut self) {
        let sum = self.sum();
        self.fruitless = match sum < self.lowest {
            true => 0,
            false => self.fruitless + 1,
        };
        self.lowest = self.lowest.min(sum);
    }

    /// A pass went out, but nothing says what it brought.
    pub(crate) fn missed(&mut self) {
        self.fruitless += 1;
    }

    /// Whether a pass at `qp` would still sharpen something.
    pub(crate) fn refinable(&self, qp: u8) -> bool {
        !self.off && self.fruitless < REFINE_FRUITLESS && (qp as i32) < self.top()
    }

    /// What the pass just planned leaves out, for an encoder that can.
    #[cfg(any(test, feature = "libaom", x264_held))]
    pub(crate) fn held(&self) -> Option<&[bool]> {
        self.parts.area.map(|_| &self.held[..])
    }

    /// The QP of the next pass towards `r`, with `held` set on what it leaves out: what is that
    /// sharp already and, where the rest is too much for one frame, all but the first areas that
    /// fit. It always takes one, so that every pass brings the picture closer.
    pub(crate) fn pass(&mut self, r: Refine) -> Option<i32> {
        if !self.refinable(r.qp) {
            return None;
        }
        self.lowest = self.lowest.min(self.sum());
        let want = r.qp as i32;
        let least = want.max(self.top() - self.parts.steps);
        let most = r.max_bytes.map_or(f64::INFINITY, |b| b as f64 / self.cost);
        let mut blocks = [0; 53];
        self.qp.iter().for_each(|&q| blocks[q as usize] += 1);
        let whole = (want..=least).find(|&qp| {
            let steps = blocks.iter().zip(costs(qp));
            steps.map(|(&n, c): (&u32, f64)| n as f64 * c).sum::<f64>() <= most
        });
        let qp = whole.unwrap_or(least);
        for (h, &q) in self.held.iter_mut().zip(&self.qp) {
            *h = q as i32 <= qp;
        }
        let rest = match (whole, self.parts.area) {
            (None, Some(area)) => self.hold_rest(qp, area, most),
            _ => false,
        };
        if self.parts.whole_at == Some(qp) && !rest {
            self.held.fill(false);
        }
        Some(qp)
    }

    /// Holds back every area after the ones that cost `most` together: the rows of the last
    /// change come first, then those next to them, and among equals the upper ones. Whether that
    /// left out anything coarse.
    fn hold_rest(&mut self, qp: i32, area: usize, most: f64) -> bool {
        let c = costs(qp);
        let mut bands: Vec<usize> = (0..self.qp.len() / self.cols).step_by(area).collect();
        let (first, last) = self.changed;
        bands.sort_by_key(|&y| {
            first
                .saturating_sub(y + area - 1)
                .max(y.saturating_sub(last))
        });
        let (mut sum, mut full, mut rest) = (0.0, false, false);
        for y in bands {
            for x in (0..self.cols).step_by(area) {
                let blocks = self.area(x, y, area);
                let cost: f64 = blocks.clone().map(|i| c[self.qp[i] as usize]).sum();
                full |= sum > 0.0 && sum + cost > most;
                sum += cost;
                if full {
                    rest |= cost > 0.0;
                    blocks.for_each(|i| self.held[i] = true);
                }
            }
        }
        rest
    }

    /// A pass at `qp` went out. A frame larger than expected replaces the estimate at once, a
    /// smaller one by half: passes over the same picture vary several times over, and only too
    /// large a frame hurts. One with next to nothing to sharpen says nothing about the next.
    pub(crate) fn refined(&mut self, qp: i32, bytes: usize) {
        let c = costs(qp);
        let mut steps = 0.0;
        for (q, _) in self.qp.iter_mut().zip(&self.held).filter(|(_, &h)| !h) {
            steps += c[*q as usize];
            *q = (*q).min(qp as u8);
        }
        self.settle();
        if steps >= 100.0 && bytes >= 1024 {
            let seen = bytes as f64 / steps;
            let cost = match seen > self.cost {
                true => seen,
                false => (self.cost + seen) / 2.0,
            };
            self.cost = cost.clamp(REFINE_COST_RANGE.0, REFINE_COST_RANGE.1);
        }
    }
}
