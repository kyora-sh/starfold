use super::{FrameView, Screen, Screens};
use std::collections::VecDeque;

// Ignore small edits such as a blinking cursor.
const MIN_CHANGE_PERCENT: usize = 2;
// Look back far enough to recognise a scroll in progress.
const WINDOW_MS: i64 = 200;
// A switch must stand out from that motion to be worth a slot.
const HOLD_MULTIPLE: usize = 2;
// On small edits GOLDEN can replace sharpened detail in nearby unchanged blocks.
const OFFER_CHANGE_PERCENT: usize = 10;
// Give libaom a second reference only if it explains a useful part of the change.
const OFFER_PERCENT: usize = 25;
// When most of the picture coming back is known, spare it a coarse repaint.
const CAP_PERCENT: usize = 50;
// With more new content than this, the quantizer ceiling costs more than the match saves.
const NEW_PERCENT: usize = 10;
// On rapid switches, leave subsequent returns to rate control.
const LIMIT_REST_MS: i64 = 2000;

#[derive(Default, Clone, Copy)]
pub(crate) struct Plan {
    pub current: usize,
    pub refresh: usize,
    pub golden: Option<usize>,
    pub cap: bool,
    pub qualifies: bool,
    pub screen: Screen,
    pub hash: u64,
}

#[derive(Default)]
pub(super) struct Kept {
    pub screens: Screens,
    slots: [Vec<u64>; 8],
    current: usize,
    prev_hash: u64,
    pending: Vec<u64>,
    changed: Vec<usize>,
    recent: VecDeque<(i64, usize)>,
    last_qualified: Option<i64>,
    #[cfg(test)]
    pub wrong_match: bool,
}

// Only prediction uses this sample. The residual is always coded, so an unseen
// difference costs bytes, never a wrong picture.
fn block_hash(p: &FrameView<'_>, x: usize, y: usize) -> u64 {
    let w = (p.width as usize - x).min(16);
    let h = (p.height as usize - y).min(16);
    let mut lanes = [0x811c_9dc5u32; 4];
    for r in (y..y + h).step_by(2) {
        let i = r * p.stride_y + x;
        let mut edge = [0; 16];
        let row = if w == 16 {
            &p.y[i..i + 16]
        } else {
            edge[..w].copy_from_slice(&p.y[i..i + w]);
            &edge[..]
        };
        for (lane, word) in lanes.iter_mut().zip(row.chunks_exact(4)) {
            let v = *lane ^ u32::from_le_bytes(word.try_into().unwrap());
            *lane = v.wrapping_mul(0x9e37_79b1).rotate_left(13);
        }
    }
    lanes.into_iter().fold(0xcbf2_9ce4_8422_2325, |h, lane| {
        (h ^ u64::from(lane)).wrapping_mul(0x9e37_79b1_85eb_ca87)
    })
}

impl Kept {
    pub fn new(blocks: usize) -> Self {
        Self {
            pending: vec![0; blocks],
            changed: Vec::with_capacity(blocks),
            slots: std::array::from_fn(|_| Vec::with_capacity(blocks)),
            // Encoder timestamps advance by at least one millisecond.
            recent: VecDeque::with_capacity(WINDOW_MS as usize),
            ..Self::default()
        }
    }

    pub fn clear(&mut self) {
        self.screens.clear();
        self.recent.clear();
        self.changed.clear();
        self.last_qualified = None;
        self.current = 0;
        self.prev_hash = 0;
        for slot in &mut self.slots {
            slot.clear();
        }
    }

    fn find(&self, hash: u64) -> Option<usize> {
        #[cfg(test)]
        if self.wrong_match {
            return self.screens.other(hash);
        }
        self.screens.find(hash)
    }

    // Follow capture even across skipped frames. Only coded pictures advance the slots.
    pub fn update(&mut self, p: &FrameView<'_>, still: Option<&[u8]>) {
        let cols = p.width.div_ceil(16) as usize;
        for (i, hash) in self.pending.iter_mut().enumerate() {
            if still.is_none_or(|m| m[i] == 0) {
                *hash = block_hash(p, i % cols * 16, i / cols * 16);
            }
        }
    }

    // Score only the blocks that changed on this frame.
    fn best(&self) -> (Option<usize>, usize) {
        let mut best = (None, 0);
        for (k, slot) in self.slots.iter().enumerate() {
            if k == self.current || slot.is_empty() {
                continue;
            }
            let hits = self
                .changed
                .iter()
                .filter(|&&i| slot[i] == self.pending[i])
                .count();
            if hits > best.1 {
                best = (Some(k), hits);
            }
        }
        best
    }

    // A hold leaves the working slot in place. The offer may be the slot we are about to write.
    pub fn plan(&mut self, ms: i64, hash: u64, refine: bool) -> Plan {
        let mut plan = Plan {
            hash,
            current: self.current,
            refresh: self.current,
            ..Plan::default()
        };
        self.changed.clear();
        if refine {
            plan.screen = Screen::Store(self.screens.place(hash));
            return plan;
        }
        if hash != 0 && hash != self.prev_hash {
            plan.screen = self.find(hash).map_or(Screen::None, Screen::Back);
        }
        let prev = &self.slots[self.current];
        self.changed.extend(
            prev.iter()
                .zip(&self.pending)
                .enumerate()
                .filter_map(|(i, (a, b))| (a != b).then_some(i)),
        );
        let n = self.changed.len();
        while self
            .recent
            .front()
            .is_some_and(|&(t, _)| ms - t >= WINDOW_MS)
        {
            self.recent.pop_front();
        }
        if n * 100 < self.pending.len() * MIN_CHANGE_PERCENT {
            return plan;
        }
        if self
            .recent
            .iter()
            .all(|&(_, count)| n >= HOLD_MULTIPLE * count)
        {
            plan.refresh = 7 - self.current;
        }
        if plan.screen == Screen::None && n * 100 >= self.pending.len() * OFFER_CHANGE_PERCENT {
            let (best, hits) = self.best();
            if hits * 100 >= n * OFFER_PERCENT {
                plan.golden = best;
                plan.qualifies = hits * 100 >= n * CAP_PERCENT
                    && (n - hits) * 100 <= self.pending.len() * NEW_PERCENT;
                plan.cap =
                    plan.qualifies && self.last_qualified.is_none_or(|t| ms - t >= LIMIT_REST_MS);
            }
        }
        plan
    }

    // Only a coded frame changes the reference pictures or restarts the timer.
    pub fn coded(&mut self, ms: i64, plan: Plan, key: bool) {
        if key {
            self.clear();
        } else {
            if !self.changed.is_empty() {
                self.recent.push_back((ms, self.changed.len()));
            }
            if plan.qualifies {
                self.last_qualified = Some(ms);
            }
            self.current = plan.refresh;
            self.prev_hash = plan.hash;
            match plan.screen {
                Screen::Store(k) => {
                    self.slots[k].clone_from(&self.pending);
                    self.screens.store(k, plan.hash);
                }
                Screen::Back(k) => self.screens.used(k),
                Screen::None => {}
            }
        }
        self.slots[self.current].clone_from(&self.pending);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_hash_samples_even_rows_in_order_and_stops_at_the_edge() {
        let hash = |y: &[u8], x, r| {
            block_hash(
                &FrameView {
                    width: 19,
                    height: 17,
                    y,
                    stride_y: 24,
                    u: &[],
                    v: &[],
                    stride_uv: 0,
                },
                x,
                r,
            )
        };
        let mut y = [0; 24 * 17];
        let base = hash(&y, 0, 0);
        y[24] = 1;
        assert_eq!(base, hash(&y, 0, 0));
        y[15] = 1;
        let changed = hash(&y, 0, 0);
        assert_ne!(base, changed);
        y.swap(15, 2 * 24 + 15);
        assert_ne!(changed, hash(&y, 0, 0));
        let edge = hash(&y, 16, 16);
        y[16 * 24 + 19] = 1;
        assert_eq!(edge, hash(&y, 16, 16));
        y[16 * 24 + 18] = 1;
        assert_ne!(edge, hash(&y, 16, 16));
    }

    #[test]
    fn only_changes_on_this_frame_count_towards_an_offer() {
        let mut k = Kept::new(200);
        k.slots[0] = vec![1; 200];
        k.slots[5] = vec![2; 200];
        for (changes, hits, offer, cap) in [
            (3, 3, None, false),
            (19, 19, None, false),
            (20, 5, Some(5), false),
            (20, 10, Some(5), true),
            (21, 5, None, false),
        ] {
            k.pending.fill(1);
            k.pending[..changes].fill(3);
            k.pending[..hits].fill(2);
            let plan = k.plan(250, 0, false);
            assert_eq!((plan.golden, plan.cap), (offer, cap));
            assert_eq!(plan.qualifies, cap);
        }
    }

    #[test]
    fn much_new_content_lifts_the_ceiling_but_keeps_the_offer() {
        let mut k = Kept::new(100);
        k.coded(0, Plan::default(), true);
        k.slots[1] = vec![1; 100];
        for (i, new) in [10, 11, 42].into_iter().enumerate() {
            k.pending.fill(1);
            k.pending[..new].fill(2);
            let plan = k.plan(i as i64 * 250 + 250, 0, false);
            assert_eq!((plan.golden, plan.cap), (Some(1), new == 10), "{new}");
        }
    }

    fn show(k: &mut Kept, ms: i64, picture: u64) -> Plan {
        k.pending.fill(picture);
        let plan = k.plan(ms, 0, false);
        k.coded(ms, plan, false);
        plan
    }

    #[test]
    fn slot_seven_is_never_offered_before_its_first_write() {
        let mut k = Kept::new(100);
        k.coded(0, Plan::default(), true);
        k.pending[0] = 1;
        let blink = k.plan(50, 0, false);
        assert_eq!((blink.refresh, blink.golden), (0, None));
        k.coded(50, blink, false);
        k.pending.fill(2);
        let first = k.plan(100, 0, false);
        assert_eq!((first.refresh, first.golden), (7, None));
        assert!(k.slots[7].is_empty());
        k.coded(100, first, false);
        assert_eq!(show(&mut k, 300, 3).golden, None);
        assert_eq!(show(&mut k, 500, 2).golden, Some(7));
    }

    #[test]
    fn a_hold_needs_twice_the_largest_change_in_the_last_200_ms() {
        let mut k = Kept::new(100);
        k.coded(0, Plan::default(), true);
        k.pending[..10].fill(1);
        let first = k.plan(10, 0, false);
        assert_eq!(first.refresh, 7);
        k.coded(10, first, false);
        k.pending[..4].fill(2);
        let small = k.plan(110, 0, false);
        assert_eq!(small.refresh, 7);
        k.coded(110, small, false);
        k.pending[..19].fill(3);
        assert_eq!(k.plan(209, 0, false).refresh, 7);
        k.pending[19] = 3;
        assert_eq!(k.plan(209, 0, false).refresh, 0);
        k.pending[19] = 0;
        assert_eq!(k.plan(210, 0, false).refresh, 0);
    }

    #[test]
    fn only_coded_qualifying_frames_restart_the_two_seconds() {
        let mut k = Kept::new(100);
        k.coded(0, Plan::default(), true);
        show(&mut k, 250, 1);
        assert!(show(&mut k, 500, 0).cap);
        for (ms, picture) in [(2000, 1), (3500, 0), (5499, 1)] {
            let plan = show(&mut k, ms, picture);
            assert!(plan.qualifies && !plan.cap);
        }
        k.pending.fill(0);
        let dropped = k.plan(6000, 0, false);
        assert!(dropped.qualifies && !dropped.cap);
        assert!(show(&mut k, 7499, 0).cap);
        k.coded(7500, Plan::default(), true);
        show(&mut k, 7750, 1);
        assert!(show(&mut k, 8000, 0).cap);
    }

    #[test]
    fn a_partial_return_does_not_make_a_stored_screen_recent() {
        let mut k = Kept::new(100);
        for i in 1..=6 {
            k.pending.fill(i);
            let plan = k.plan(i as i64, i, true);
            k.coded(i as i64, plan, false);
        }
        k.pending.fill(1);
        k.pending[0] = 7;
        let back = k.plan(300, 7, false);
        assert_eq!(back.golden, Some(1));
        k.coded(300, back, false);
        assert_eq!(k.plan(350, 7, true).screen, Screen::Store(1));
    }
}
