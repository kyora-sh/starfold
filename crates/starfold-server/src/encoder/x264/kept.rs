use super::FrameView;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Pictures retained besides the working one: with it, all that level 4.2 holds at 1080p.
pub(super) const KEPT: usize = 3;
/// Coded pictures one may live, under the 12-bit frame_num period x264 enforces it with.
pub(super) const MAX_AGE: u64 = 4094;
// Ignore small edits such as a blinking cursor.
const MIN_CHANGE_PERCENT: usize = 2;
// Fewer sampled blocks say too little about the rest, as in a small picture.
const MIN_CHANGE: usize = 8;
// Look back far enough to recognise a scroll or a video in progress.
const WINDOW_MS: i64 = 200;
// A switch must stand out from that motion to be worth keeping the picture before it.
const HOLD_MULTIPLE: usize = 2;
// Offer a picture only where it explains a useful part of the change.
const OFFER_PERCENT: usize = 25;
// Two pictures this close are the same screen: the newer replaces the older.
const SAME_PERCENT: usize = 5;
// One block in this many stands for the others, in a pattern that crosses every row and column.
const SAMPLE: usize = 8;

#[derive(Default)]
struct Picture {
    pts: i64,
    number: u64,
    used: u64,
    blocks: Vec<u64>,
}

#[derive(Default)]
pub(super) struct Kept {
    current: Picture,
    kept: Vec<Picture>,
    /// The slot the working picture returned to, however much it has changed since.
    from: Option<usize>,
    spare: Vec<Vec<u64>>,
    pending: Vec<u64>,
    recent: VecDeque<(i64, usize)>,
    coded: u64,
}

#[derive(Default, Clone, Copy)]
pub(super) struct Plan {
    changed: usize,
    /// The slot the working picture moves to once this one is coded.
    hold: Option<usize>,
    offer: Option<usize>,
    /// Most of the picture changed: what follows is another screen.
    replaced: bool,
}

// Only prediction uses this sample. The residual is always coded, so an unseen
// difference costs bytes, never a wrong picture.
fn block_hash(p: &FrameView<'_>, x: usize, y: usize) -> u64 {
    let w = (p.width as usize - x).min(16);
    let h = (p.height as usize - y).min(16);
    let mix = |h: u64, v: u64| (h ^ v).wrapping_mul(0x9e37_79b1_85eb_ca87).rotate_left(29);
    let mut lanes = [0xcbf2_9ce4_8422_2325, 0x811c_9dc5_9e37_79b1];
    for row in p.y[y * p.stride_y..].chunks(p.stride_y).take(h).step_by(4) {
        let mut edge = [0; 16];
        let row = match row[x..].first_chunk::<16>() {
            Some(row) if w == 16 => row,
            _ => {
                edge[..w].copy_from_slice(&row[x..x + w]);
                &edge
            }
        };
        let v = u128::from_le_bytes(*row);
        lanes = [mix(lanes[0], v as u64), mix(lanes[1], (v >> 64) as u64)];
    }
    mix(lanes[0], lanes[1])
}

pub(super) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// `--x264-stored-screens`: whether new x264 encoders keep pictures to return to.
pub fn set_x264_stored_screens(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

impl Kept {
    // Follow capture even across pictures that code nothing.
    pub fn update(&mut self, p: &FrameView<'_>, still: Option<&[u8]>) {
        let rows = p.height.div_ceil(16) as usize;
        let cols = p.width.div_ceil(16) as usize;
        let spots =
            (0..rows).flat_map(|y| (y * 3 % SAMPLE..cols).step_by(SAMPLE).map(move |x| (x, y)));
        if self.pending.is_empty() {
            self.pending = vec![0; spots.clone().count()];
        }
        for (slot, (x, y)) in self.pending.iter_mut().zip(spots) {
            if still.is_none_or(|m| m[y * cols + x] == 0) {
                *slot = block_hash(p, x * 16, y * 16);
            }
        }
    }

    fn young(&self, p: &Picture) -> bool {
        self.coded - p.number < MAX_AGE
    }

    /// A scroll leaves a screen nobody returns to, so it holds none.
    pub fn plan(&mut self, ms: i64, refine: bool, scrolls: bool) -> Plan {
        let mut plan = Plan::default();
        if refine || self.current.blocks.is_empty() {
            return plan;
        }
        let blocks = self.pending.len();
        let changed: Vec<usize> = (0..blocks)
            .filter(|&i| self.current.blocks[i] != self.pending[i])
            .collect();
        let n = changed.len();
        plan.changed = n;
        plan.replaced = 2 * n > blocks;
        while self
            .recent
            .front()
            .is_some_and(|&(t, _)| ms - t >= WINDOW_MS)
        {
            self.recent.pop_front();
        }
        if n < MIN_CHANGE || n * 100 < blocks * MIN_CHANGE_PERCENT {
            return plan;
        }
        let hits = |k: &Picture| {
            changed
                .iter()
                .filter(|&&i| k.blocks[i] == self.pending[i])
                .count()
        };
        let best = self
            .kept
            .iter()
            .enumerate()
            .filter(|(_, k)| self.young(k))
            .map(|(i, k)| (hits(k), i))
            .max();
        plan.offer = best.filter(|b| b.0 * 100 >= n * OFFER_PERCENT).map(|b| b.1);
        if !scrolls && self.recent.iter().all(|&(_, c)| n >= HOLD_MULTIPLE * c) {
            let same = |k: &Picture| {
                let d = k
                    .blocks
                    .iter()
                    .zip(&self.current.blocks)
                    .filter(|(a, b)| a != b)
                    .count();
                d * 100 <= blocks * SAME_PERCENT
            };
            let older = self.from.filter(|&i| plan.offer != Some(i));
            plan.hold = Some(match self.kept.iter().position(same).or(older) {
                Some(i) => i,
                None if self.kept.len() < KEPT => self.kept.len(),
                // never the one on offer: this picture still reads it, but the next return wants it
                None => (0..KEPT)
                    .filter(|&i| plan.offer != Some(i))
                    .min_by_key(|&i| (self.young(&self.kept[i]), self.kept[i].used))
                    .unwrap(),
            });
        }
        plan
    }

    /// What x264 retains once this picture is coded.
    pub fn retained(&self, plan: Plan) -> impl Iterator<Item = i64> + '_ {
        let old = self.kept.iter().enumerate();
        old.filter(move |&(i, k)| plan.hold != Some(i) && self.young(k))
            .map(|(_, k)| k.pts)
            .chain(plan.hold.map(|_| self.current.pts))
    }

    pub fn offered(&self, plan: Plan) -> Option<i64> {
        plan.offer.map(|i| self.kept[i].pts)
    }

    // Only a coded picture changes the references.
    pub fn coded(&mut self, ms: i64, pts: i64, plan: Plan, key: bool) {
        self.coded += 1;
        if key {
            self.recent.clear();
            self.from = None;
            self.spare.extend(self.kept.drain(..).map(|k| k.blocks));
        } else {
            if plan.changed > 0 {
                self.recent.push_back((ms, plan.changed));
            }
            if plan.offer.is_some() || plan.hold.is_some() || plan.replaced {
                self.from = plan.offer;
            }
            if let Some(i) = plan.hold {
                let blocks = self.spare.pop().unwrap_or_default();
                let mut old = std::mem::replace(
                    &mut self.current,
                    Picture {
                        blocks,
                        ..Picture::default()
                    },
                );
                old.used = self.coded;
                if i == self.kept.len() {
                    self.kept.push(old);
                } else {
                    let gone = std::mem::replace(&mut self.kept[i], old);
                    self.spare.push(gone.blocks);
                }
            }
        }
        self.current.pts = pts;
        self.current.number = self.coded;
        self.current.blocks.clone_from(&self.pending);
    }
}
