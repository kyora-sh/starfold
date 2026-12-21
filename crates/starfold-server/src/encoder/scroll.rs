//! Find vertical motion from 32 luma samples per row in each strip.

use super::FrameView;
use std::sync::atomic::{AtomicBool, Ordering};

static HINTS: AtomicBool = AtomicBool::new(false);

const PITCH: usize = 128;
const X: usize = 64;
const MIN_VOTES: u16 = 24;
const COPIES: usize = 4;

#[cfg(test)]
fn signature(p: &FrameView<'_>, x: usize, y: usize) -> u64 {
    row_key(p.y[y * p.stride_y + x..].first_chunk().unwrap())
}

fn row_key(row: &[u8; 32]) -> u64 {
    let words = |i: usize| u64::from_ne_bytes(row[i..i + 8].try_into().unwrap());
    let (a, b, c, d) = (words(0), words(8), words(16), words(24));
    if a == a.rotate_left(8) && a == b && a == c && a == d {
        return 0;
    }
    let v = a.wrapping_add(b.rotate_left(13)) ^ c.rotate_left(31) ^ d.rotate_left(47);
    let v = (v ^ (v >> 31)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (v ^ (v >> 32)) | 1
}

#[derive(Clone, Copy)]
struct Run {
    start: u16,
    end: u16,
    dy: i16,
}

#[derive(Clone, Copy, Default)]
struct Pick {
    len: u16,
    dy: i16,
}

struct Strip {
    keys: Vec<u64>,
    runs: Vec<Run>,
    picks: Vec<Pick>,
    dominant: Option<i16>,
    changed: Vec<usize>,
}

struct Votes {
    head: Vec<u16>,
    next: Vec<u16>,
    old: Vec<u64>,
    count: Vec<u16>,
    last: Vec<usize>,
}

impl Votes {
    fn new(h: usize) -> Self {
        Self {
            head: vec![0; (4 * h).next_power_of_two()],
            next: vec![0; h],
            old: vec![0; h],
            count: vec![0; 2 * h],
            last: vec![0; 2 * h],
        }
    }

    // One-based links let a single fill clear all buckets between strips.
    fn index(&mut self, keys: &mut Vec<u64>, full: bool) {
        if full {
            std::mem::swap(keys, &mut self.old);
        } else {
            self.old.copy_from_slice(keys);
        }
        self.head.fill(0);
        let mask = self.head.len().checked_sub(1).unwrap();
        for (y, (&key, next)) in self.old.iter().zip(&mut self.next).enumerate() {
            if key != 0 {
                let head = &mut self.head[(key >> 1) as usize & mask];
                *next = *head;
                *head = y as u16 + 1;
            }
        }
    }

    // Only informative rows interrupt a run. A fifth occurrence makes the
    // whole row ambiguous, including its first four matches.
    fn vote(&mut self, runs: &mut Vec<Run>, prev: u16, y: u16, key: u64, mut link: u16) -> u16 {
        let mut matches = [0; COPIES];
        let mut n = 0;
        while link != 0 {
            let row = link - 1;
            if self.old[row as usize] == key {
                if n == COPIES {
                    return prev;
                }
                matches[n] = row;
                n += 1;
            }
            link = self.next[row as usize];
        }
        for &row in &matches[..n] {
            if row == y {
                continue;
            }
            let dy = row as i16 - y as i16;
            let i = self.old.len() + row as usize - y as usize;
            if runs.is_empty() {
                self.count.fill(0);
            }
            if self.count[i] == 0 || runs[self.last[i]].end != prev {
                self.last[i] = runs.len();
                runs.push(Run {
                    start: y,
                    end: y + 1,
                    dy,
                });
            } else {
                runs[self.last[i]].end = y + 1;
            }
            self.count[i] += 1;
        }
        y + 1
    }
}

impl Strip {
    fn update(&mut self, work: &mut Votes, now: &FrameView<'_>, x: usize, search: bool) {
        if !self.runs.is_empty() {
            self.runs.clear();
            self.picks.fill(Pick::default());
        }
        let Some(&last) = self.changed.last() else {
            return;
        };
        // Each changed row can vote at most once for any given displacement.
        let rows = (self.changed.len() - 1) * 16 + (self.keys.len() - last * 16).min(16);
        let search = search && rows >= MIN_VOTES as usize;
        if search {
            let full = rows == self.keys.len();
            work.index(&mut self.keys, full);
        }
        let stride = now.stride_y;
        assert!(x <= stride && stride - x >= 32);
        let mask = work.head.len().checked_sub(1).unwrap();
        let mut prev = 0;
        for &b in &self.changed {
            let y = b * 16;
            let end = (y + 16).min(self.keys.len());
            let rows = now.y[y * stride..].chunks(stride);
            for (r, (row, slot)) in rows.zip(&mut self.keys[y..end]).enumerate() {
                let key = row_key(row[x..].first_chunk().unwrap());
                *slot = key;
                if search && key != 0 {
                    let link = work.head[(key >> 1) as usize & mask];
                    let r = (y + r) as u16;
                    prev = if link == 0 {
                        r + 1
                    } else {
                        work.vote(&mut self.runs, prev, r, key, link)
                    };
                }
            }
        }
        let h = self.keys.len() as isize;
        self.runs
            .retain(|r| work.count[(h + r.dy as isize) as usize] >= MIN_VOTES);
        for run in &self.runs {
            let len = run.end - run.start;
            for pick in &mut self.picks[run.start as usize / 16..(run.end as usize).div_ceil(16)] {
                if len > pick.len {
                    *pick = Pick { len, dy: run.dy };
                }
            }
        }
    }

    fn ties(&mut self, left: Option<&Strip>, right: Option<&Strip>) {
        for run in &self.runs {
            for b in run.start as usize / 16..(run.end as usize).div_ceil(16) {
                let pick = &mut self.picks[b];
                if pick.len == run.end - run.start && pick.dy != run.dy {
                    let support = |dy| {
                        usize::from(left.is_some_and(|s| s.picks[b].dy == dy))
                            + usize::from(right.is_some_and(|s| s.picks[b].dy == dy))
                    };
                    if support(run.dy) > support(pick.dy) {
                        pick.dy = run.dy;
                    }
                }
            }
        }
    }
}

pub(super) struct Scroll {
    w: usize,
    h: usize,
    strips: Vec<Strip>,
    work: Votes,
    hints: Vec<i16>,
    #[cfg(test)]
    pub(super) wrong: bool,
}

/// `--scroll-hints`: whether new encoders that take hints look for vertical scrolls.
pub fn set_scroll_hints(on: bool) {
    HINTS.store(on, Ordering::Relaxed);
}

impl Scroll {
    /// None with the flag off.
    pub(super) fn enabled(w: usize, h: usize) -> Option<Box<Self>> {
        HINTS
            .load(Ordering::Relaxed)
            .then(|| Self::new(w, h))
            .flatten()
    }

    pub(super) fn new(w: usize, h: usize) -> Option<Box<Self>> {
        if h > i16::MAX as usize || w < PITCH {
            return None;
        }
        let bands = h.div_ceil(16);
        let strips = (X..=w - 32)
            .step_by(PITCH)
            .map(|_| Strip {
                keys: vec![0; h],
                runs: Vec::with_capacity(COPIES * h),
                picks: vec![Pick::default(); bands],
                dominant: None,
                changed: Vec::with_capacity(bands),
            })
            .collect();
        Some(Box::new(Self {
            w,
            h,
            strips,
            work: Votes::new(h),
            hints: vec![0; w.div_ceil(16) * bands],
            #[cfg(test)]
            wrong: false,
        }))
    }

    fn damage(&mut self, still: &[u8], cols: usize, search: bool) -> bool {
        let mut large = false;
        let (mut top, mut left, mut right) = (self.h, self.w, 0);
        for (b, cells) in still.chunks_exact(cols).enumerate() {
            if !cells.contains(&0) {
                continue;
            }
            if search && !large {
                let first = cells.iter().position(|&s| s == 0).unwrap();
                top = top.min(b * 16);
                left = left.min(first * 16);
                right = right.max((cells.iter().rposition(|&s| s == 0).unwrap() + 1) * 16);
                large = right.min(self.w) - left >= PITCH && ((b + 1) * 16).min(self.h) - top >= 48;
            }
            if b * 16 >= self.h {
                continue;
            }
            for (i, strip) in self.strips.iter_mut().enumerate() {
                let c = (X + i * PITCH) / 16;
                if cells[c] == 0 || cells[c + 1] == 0 {
                    strip.changed.push(b);
                }
            }
        }
        large
    }

    // After ties the run tables are free to count bands by displacement.
    fn dominants(&mut self) -> Option<i16> {
        let picture = &mut self.work.last;
        let local = &mut self.work.count;
        picture.fill(0);
        let mut dominant = None;
        let mut most = 0;
        for strip in &mut self.strips {
            strip.dominant = None;
            if strip.runs.is_empty() {
                continue;
            }
            local.fill(0);
            let mut best = 0;
            for &Pick { dy, .. } in &strip.picks {
                if dy == 0 {
                    continue;
                }
                let i = self.h.wrapping_add_signed(dy.into());
                local[i] += 1;
                picture[i] += 1;
                if local[i] > best {
                    best = local[i];
                    strip.dominant = Some(dy);
                }
                if picture[i] > most {
                    most = picture[i];
                    dominant = Some(dy);
                }
            }
        }
        dominant
    }

    // Repeated rows can match by chance, so look for a common step in each strip.
    // A small scrolling pane can still count if nearly all its matches agree.
    fn scrolled(&self) -> bool {
        let (mut changed, mut read, mut agree) = (0usize, 0usize, 0usize);
        for strip in &self.strips {
            changed += strip.changed.len();
            for &Pick { dy, .. } in &strip.picks {
                if dy != 0 {
                    read += 1;
                    agree += usize::from(Some(dy) == strip.dominant);
                }
            }
        }
        (4 * read >= changed && 2 * agree >= read)
            || (16 * read >= changed && 10 * agree >= 9 * read)
    }

    /// For each 16x16 cell, row-major, how many rows further down its content was in the picture
    /// before; 0 where unknown. Every picture has to come by, also one that can use no hint
    /// (`search` false), to keep the signatures current.
    pub(super) fn detect(
        &mut self,
        now: &FrameView<'_>,
        still: Option<&[u8]>,
        search: bool,
    ) -> Option<&[i16]> {
        let cols = self.w.div_ceil(16);
        if still.is_some_and(|m| !m.contains(&0)) {
            return None;
        }
        for strip in &mut self.strips {
            strip.changed.clear();
            if still.is_none() {
                strip.changed.extend(0..strip.picks.len());
            }
        }
        let search = still.map_or(search && self.h >= 48, |m| self.damage(m, cols, search));
        for (i, strip) in self.strips.iter_mut().enumerate() {
            strip.update(&mut self.work, now, X + i * PITCH, search);
        }
        if !search || self.strips.iter().all(|s| s.runs.is_empty()) {
            return None;
        }
        for i in 0..self.strips.len() {
            let (left, rest) = self.strips.split_at_mut(i);
            let (strip, right) = rest.split_first_mut().unwrap();
            strip.ties(left.last(), right.first());
        }
        let dominant = self.dominants()?;
        if !self.scrolled() {
            return None;
        }
        self.hints.fill(0);
        for (b, hints) in self.hints.chunks_exact_mut(cols).enumerate() {
            let y = b * 16;
            let h = (self.h - y).min(16);
            let changed = |c: usize| still.is_none_or(|m| m[b * cols + c] == 0);
            let mut i = 0;
            while i < self.strips.len() {
                let dy = self.strips[i].picks[b].dy;
                if dy == 0 {
                    i += 1;
                    continue;
                }
                let start = if i > 0 && self.strips[i - 1].picks[b].dy == 0 {
                    ((i - 1) * PITCH + X + 32) / 16
                } else {
                    i * (PITCH / 16)
                };
                while i < self.strips.len() && self.strips[i].picks[b].dy == dy {
                    i += 1;
                }
                let sy = y.wrapping_add_signed(dy.into());
                if sy > self.h - h {
                    continue;
                }
                let end = if i == self.strips.len() {
                    cols
                } else if self.strips[i].picks[b].dy == 0 {
                    (i * PITCH + X) / 16
                } else {
                    i * (PITCH / 16)
                };
                for (offset, hint) in hints[start..end].iter_mut().enumerate() {
                    if changed(start + offset) {
                        *hint = dy;
                    }
                }
            }
            for (c, hint) in hints.iter_mut().enumerate() {
                if *hint != 0 || !changed(c) {
                    continue;
                }
                let i = (c / (PITCH / 16)).min(self.strips.len() - 1);
                let dy = self.strips[i].dominant.unwrap_or(dominant);
                if y.wrapping_add_signed(dy.into()) <= self.h - h {
                    *hint = dy;
                }
            }
        }
        #[cfg(test)]
        if self.wrong {
            for dy in &mut self.hints {
                *dy = -*dy;
            }
        }
        Some(&self.hints)
    }
}

#[test]
fn dimensions() {
    assert!(Scroll::new(PITCH - 1, 1080).is_none());
    assert!(Scroll::new(PITCH, 1080).is_some());
    assert!(Scroll::new(1920, i16::MAX as usize + 1).is_none());
}

#[test]
fn partial_damage_cache() {
    let (w, h, stride) = (623usize, 237usize, 649usize);
    let mut seed = 41u32;
    let mut random = |n: usize| {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (seed >> 8) as usize % n
    };
    let mut data = vec![0; h * stride];
    let mut rows = Scroll::new(w, h).unwrap();
    let cols = w.div_ceil(16);
    for f in 0..20 {
        let mut still = vec![1; cols * h.div_ceil(16)];
        let x = random(w);
        let y = random(h);
        let end = (x + 1 + random(if f % 2 == 0 { 40 } else { w })).min(w);
        let bottom = (y + 1 + random(h)).min(h);
        for r in y..bottom {
            for c in x..end {
                data[r * stride + c] = random(256) as u8;
                still[r / 16 * cols + c / 16] = 0;
            }
        }
        let now = FrameView {
            width: w as u32,
            height: h as u32,
            y: &data,
            stride_y: stride,
            u: &[],
            v: &[],
            stride_uv: 0,
        };
        rows.detect(&now, Some(&still), true);
        for (i, strip) in rows.strips.iter().enumerate() {
            for (r, &key) in strip.keys.iter().enumerate() {
                assert_eq!(key, signature(&now, X + i * PITCH, r), "picture {f}");
            }
        }
    }
}
