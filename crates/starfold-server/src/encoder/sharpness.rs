//! How coarse each macroblock of a stream's picture still is, for the encoders that sharpen a
//! paint-over by QP.

use super::Refine;

/// What one QP step costs per macroblock, until a frame says otherwise: desktop text is
/// 1.3 to 2, a screen packed with it 5 to 15. Starting high makes the first pass a small one,
/// starting low one that blocks input.
const REFINE_COST: f64 = 5.0;
const REFINE_COST_RANGE: (f64, f64) = (1.0, 15.0);
/// The same for macroblocks no pass took yet, on a picture that left detail out: ordinary text
/// about 0.5, a screen packed with it 1.3 to 2 (x264, measured).
const FIRST_COST: f64 = 1.0;
const FIRST_COST_RANGE: (f64, f64) = (0.1, 15.0);
/// A macroblock coarser than this was in no pass yet, where one goes down 4 steps or more.
const PASSED_QP: u8 = 48;
/// From here on a picture of text is blurred (measured with libaom at 1080p: 39 dB at 45, 31 at 51).
/// A finer one can be read, and a pass that stops at [`Parts::first`] brings it next to nothing.
const BLURRED_QP: i32 = 46;
/// Passes in a row that brought nothing after which the picture is left as it is.
const REFINE_FRUITLESS: u8 = 8;
/// An encoder can't vouch for a macroblock at this QP: it is a step above the coarsest, 51.
pub(crate) const UNKNOWN_QP: i32 = 52;

/// The side of libaom's largest coding block, in macroblocks.
#[cfg(feature = "libaom")]
const LARGEST_BLOCK: usize = 8;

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
    /// While much of the picture is blurred, a pass that is too large for one frame stops here, so
    /// that all of it can be read before any part gets sharper. The steps from here on have a price
    /// of their own.
    pub(crate) first: i32,
    /// It ends a pass at the bytes planned for it, so a guess that is too low costs nothing.
    pub(crate) ends: bool,
}

/// How coarse each macroblock still is, and what sharpening them costs. A QP step costs the
/// same below 28 (but see [`Parts::first`]) and less and less above it, down to almost nothing at
/// 51 (1080p text, measured). A pass takes every macroblock coarser than its QP, changed or not,
/// unless it leaves that one out.
///
/// A picture that is at 51 nearly all over left detail out to keep to the rate, and the first
/// steps bring that back: they are not almost free, but cost `first` each.
pub(crate) struct Sharpness {
    /// No macroblock is coarser than this.
    pub(crate) qp: Vec<u8>,
    /// The coarsest QP any picture since the last key was coded at under rate control.
    roughest: u8,
    /// The QP of the picture under rate control that last changed each macroblock: about what it
    /// looks like, while nobody can vouch for it.
    shown: Vec<u8>,
    /// The QP of the one that just went out, until [`Self::moved`] says what it changed.
    out: Option<u8>,
    /// The QP that macroblocks were at before a frame took them along unchanged.
    before: Option<Vec<u8>>,
    /// What the last pass left out.
    held: Vec<bool>,
    cols: usize,
    parts: Parts,
    /// The rows of the last change.
    changed: (usize, usize),
    cost: f64,
    /// `cost` for the steps below `parts.first`.
    fine: f64,
    first: f64,
    starved: bool,
    /// The least all QPs came to since the picture moved, and the passes that left it there.
    lowest: u64,
    fruitless: u8,
    pub(crate) off: bool,
}

/// `cost` after a frame that came to `seen`. One larger than expected replaces it at once, a
/// smaller one moves it `share` of half the way: passes over the same picture vary several times
/// over, and only too large a frame hurts.
fn learned(cost: f64, seen: f64, share: f64, range: (f64, f64)) -> f64 {
    let cost = match seen > cost {
        true => seen,
        false => cost + (seen - cost) * share / 2.0,
    };
    cost.clamp(range.0, range.1)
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
            roughest: UNKNOWN_QP as u8,
            shown: vec![UNKNOWN_QP as u8; cols * rows],
            out: None,
            before: None,
            held: vec![false; cols * rows],
            cols,
            parts,
            changed: (0, 0),
            cost: REFINE_COST,
            fine: REFINE_COST,
            first: FIRST_COST,
            starved: false,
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
        let shown = self.out.take().unwrap_or(UNKNOWN_QP as u8);
        let Some(m) = static_mbs.filter(|m| m.len() == self.qp.len()) else {
            self.shown.fill(shown);
            return self.qp.fill(qp as u8);
        };
        let area = self.parts.area.unwrap_or(1);
        let mut rows = (usize::MAX, 0);
        for i in (0..m.len()).filter(|&i| m[i] == 0) {
            let (x, y) = (i % self.cols, i / self.cols);
            rows = (rows.0.min(y), y);
            // An area is as coarse all over.
            if (self.qp[i], self.shown[i]) != (qp as u8, shown) {
                for i in self.area(x / area * area, y / area * area, area) {
                    (self.qp[i], self.shown[i]) = (qp as u8, shown);
                }
            }
        }
        if rows.0 <= rows.1 {
            self.changed = rows;
        }
    }

    /// [`Self::moved`] by a frame that also took along what `along` marks. Nothing changed there,
    /// so however coarse the frame was, that is no harder to read than before. A coding block that
    /// something changed in may be predicted from another picture as a whole.
    #[cfg(feature = "libaom")]
    pub(crate) fn took(&mut self, qp: i32, static_mbs: Option<&[u8]>, along: Option<&[u8]>) {
        let mut before = self.before.take();
        if let Some(m) = static_mbs.filter(|_| along.is_some() || before.is_some()) {
            let b = before.get_or_insert_with(|| vec![UNKNOWN_QP as u8; m.len()]);
            let along = |i: usize| along.is_some_and(|a| a[i] != 0);
            let rows = self.qp.len() / self.cols;
            for y in (0..rows).step_by(LARGEST_BLOCK) {
                for x in (0..self.cols).step_by(LARGEST_BLOCK) {
                    let blocks = self.area(x, y, LARGEST_BLOCK);
                    let changed = blocks.clone().any(|i| m[i] == 0 && !along(i));
                    for i in blocks {
                        b[i] = match changed {
                            true => UNKNOWN_QP as u8,
                            false if along(i) => b[i].min(self.qp[i]),
                            false => b[i],
                        };
                    }
                }
            }
            self.before = before;
        }
        self.moved(qp, static_mbs);
    }

    /// A picture went out under rate control, no part of it coarser than `qp`.
    pub(crate) fn went_out(&mut self, qp: i32, key: bool) {
        self.out = Some(qp as u8);
        self.roughest = match key {
            true => qp as u8,
            false => self.roughest.max(qp as u8),
        };
    }

    /// Whether all but less than a quarter of the picture is at `qp` or finer: a letter typed on
    /// a busy link may be coarse on a page that isn't. What moved is new or a copy, so it is no
    /// coarser than the pictures since the last key were.
    pub(crate) fn legible(&self, qp: u8) -> bool {
        let before = |i| self.before.as_ref().map_or(UNKNOWN_QP as u8, |b| b[i]);
        let qps = self.qp.iter().enumerate().map(|(i, &q)| q.min(before(i)));
        let coarse = qps.filter(|&q| match q as i32 {
            UNKNOWN_QP => self.roughest > qp,
            _ => q > qp,
        });
        coarse.count() * 4 < self.qp.len()
    }

    /// The frame that just moved the picture brought back one that stood at `qps`. It smeared
    /// that one as well, so a block asks for the pass that takes everything.
    #[cfg(feature = "libaom")]
    pub(crate) fn back(&mut self, qps: &[u8]) {
        self.before = None;
        self.qp.copy_from_slice(qps);
        self.qp[0] = UNKNOWN_QP as u8;
    }

    /// The macroblocks of the area at column `x` and row `y`.
    fn area(&self, x: usize, y: usize, area: usize) -> impl Iterator<Item = usize> + Clone + use<> {
        let (cols, rows) = (self.cols, self.qp.len() / self.cols);
        (y..(y + area).min(rows))
            .flat_map(move |y| (x..(x + area).min(cols)).map(move |x| y * cols + x))
    }

    /// A picture went out coded at `qps`, each macroblock's in the low 7 bits. One that x264 only
    /// moved has the QP at which nothing was left to add, so it is no coarser than that. One that
    /// changed, as `static_mbs` says, and took a residual (the high bit) counts a step coarser:
    /// another look at the same QP still brings it closer.
    #[cfg(feature = "x264")]
    pub(crate) fn coded(&mut self, qps: &[u8], static_mbs: Option<&[u8]>) {
        for (i, (q, &c)) in self.qp.iter_mut().zip(qps).enumerate() {
            let changed = static_mbs.is_some_and(|m| m[i] == 0);
            *q = ((c & 0x7f) + (changed as u8 & c >> 7)).min(UNKNOWN_QP as u8);
        }
        self.settle();
    }

    /// A frame coded what `static_mbs` doesn't mark at `qps`. If that is much of the picture, it
    /// tells whether that is starved.
    #[cfg(feature = "x264")]
    pub(crate) fn turned(&mut self, qps: &[u8], static_mbs: Option<&[u8]>) {
        let (mut blocks, mut above) = (0, 0);
        for (i, &q) in qps.iter().enumerate() {
            if static_mbs.is_none_or(|m| m[i] == 0) {
                blocks += 1;
                above += 51 - (q & 0x7f).min(51) as usize;
            }
        }
        if blocks * 4 >= self.qp.len() {
            self.starved = above * 2 <= blocks;
        }
    }

    /// What a macroblock at each QP costs to sharpen to `qp`, in bytes.
    fn bytes(&self, qp: i32) -> [f64; 53] {
        let c = costs(qp);
        let mut c = std::array::from_fn(|q| {
            let fine = c[q.min(self.parts.first as usize)];
            (c[q] - fine) * self.cost + fine * self.fine
        });
        if self.starved {
            for (q, c) in c.iter_mut().enumerate().skip(PASSED_QP as usize + 1) {
                *c = c.max(self.first * (q as i32 - qp).max(0) as f64);
            }
        }
        c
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

    /// Whether a pass can leave out what is sharp enough.
    #[cfg(feature = "x264")]
    pub(crate) fn by_area(&self) -> bool {
        self.parts.area.is_some()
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
        let top = self.top();
        let mut least = want.max(top - self.parts.steps);
        let most = r.max_bytes.map_or(f64::INFINITY, |b| b as f64);
        if self.much_is_blurred(want, most) {
            least = least.max(self.parts.first);
        }
        let mut blocks = [0; 53];
        self.qp.iter().for_each(|&q| blocks[q as usize] += 1);
        let whole = (want..=least).find(|&qp| {
            let bytes = blocks.iter().zip(self.bytes(qp));
            bytes.map(|(&n, c): (&u32, f64)| n as f64 * c).sum::<f64>() <= most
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

    /// Whether macroblock `i` looks blurred. Unlike [`Self::legible`], this may be wrong: it only
    /// decides what is sharpened first.
    fn blurred(&self, i: usize) -> bool {
        let qp = match self.qp[i] as i32 {
            UNKNOWN_QP => (self.before.as_ref()).map_or(self.shown[i], |b| b[i].min(self.shown[i])),
            _ => self.qp[i],
        };
        self.parts.first > 0 && qp as i32 >= BLURRED_QP
    }

    /// Whether the part that is blurred is too much to get to `qp` for `most` bytes. A cursor or a
    /// clock isn't: it would hold up all that stands still beside it.
    fn much_is_blurred(&self, qp: i32, most: f64) -> bool {
        let (c, area) = (self.bytes(qp), self.parts.area.unwrap_or(1));
        let (mut blocks, mut cost) = (0, 0.0);
        for i in (0..self.qp.len()).filter(|&i| self.blurred(i)) {
            blocks += 1;
            cost += c[self.qp[i] as usize];
        }
        blocks > area * area && cost > most
    }

    /// Holds back every area after the ones that cost `most` together: what is blurred comes first,
    /// then the rows of the last change, then those next to them, and among equals the upper ones.
    /// Whether that left out anything coarse.
    fn hold_rest(&mut self, qp: i32, area: usize, most: f64) -> bool {
        let c = self.bytes(qp);
        let mut bands: Vec<usize> = (0..self.qp.len() / self.cols).step_by(area).collect();
        let (first, last) = self.changed;
        bands.sort_by_key(|&y| {
            first
                .saturating_sub(y + area - 1)
                .max(y.saturating_sub(last))
        });
        let (mut sum, mut full, mut rest) = (0.0, false, false);
        let rounds = [true, false].into_iter();
        for (blurred, y) in rounds.flat_map(|b| bands.iter().map(move |&y| (b, y))) {
            for x in (0..self.cols).step_by(area) {
                let blocks = self.area(x, y, area);
                if blocks.clone().any(|i| self.blurred(i)) != blurred {
                    continue;
                }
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

    /// The pass that just went out reached the bytes it may take, and left out what `left` says
    /// as well.
    #[cfg(x264_held)]
    pub(crate) fn cut(&mut self, left: impl Iterator<Item = bool>) {
        self.held.iter_mut().zip(left).for_each(|(h, l)| *h |= l);
    }

    /// A pass at `qp` went out. One with next to nothing to sharpen says nothing about the next,
    /// one that was to be large and came out empty lets it take more where a pass ends at its bytes.
    /// One over many steps of both prices only raises them, as nobody knows which of the two was
    /// cheaper.
    /// One over macroblocks of a starved picture that no pass took yet teaches `first`, and
    /// lowers `cost` only by its share of them.
    pub(crate) fn refined(&mut self, qp: i32, bytes: usize) {
        let c = costs(qp);
        let (mut steps, mut fine, mut down, mut new) = (0.0, 0.0, 0, 0);
        let (mut took, mut left) = (0, 0);
        for (q, &held) in self.qp.iter_mut().zip(&self.held) {
            let untouched = (*q > PASSED_QP) as i32;
            left += untouched;
            if held {
                continue;
            }
            let d = (*q as i32 - qp).max(0);
            steps += c[*q as usize];
            fine += c[(*q as usize).min(self.parts.first as usize)];
            down += d;
            new += d * untouched;
            took += untouched;
            *q = (*q).min(qp as u8);
        }
        self.settle();
        let mut share = 1.0;
        if self.starved && new * 2 > down {
            share = took as f64 / left as f64;
            // One that was to be large and came out empty says they are cheap.
            if down >= 100 && (bytes >= 1024 || down as f64 * self.first >= 4096.0) {
                let seen = bytes as f64 / down as f64;
                self.first = learned(self.first, seen, 1.0, FIRST_COST_RANGE);
            }
        }
        if fine > 0.0 {
            let coarse = steps - fine;
            let thought = coarse * self.cost + fine * self.fine;
            let more = bytes as f64 / thought;
            let learn = |of: f64, price: &mut f64| {
                let alone = steps - of < 100.0;
                if bytes >= 1024 && of >= 100.0 && (alone || more > 1.0) {
                    *price = learned(*price, *price * more, 1.0, REFINE_COST_RANGE);
                }
            };
            learn(coarse, &mut self.cost);
            learn(fine, &mut self.fine);
            return;
        }
        let empty = self.parts.ends && steps * self.cost >= 2048.0;
        if steps >= 100.0 && (bytes >= 1024 || empty) {
            self.cost = learned(self.cost, bytes as f64 / steps, share, REFINE_COST_RANGE);
        }
    }
}
