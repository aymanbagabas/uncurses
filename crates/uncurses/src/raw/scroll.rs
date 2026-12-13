//! Scrolling rows that moved instead of repainting them.
//!
//! A log that grows by a line, a list that moves by one entry, and a pager
//! that scrolls all repaint every row they move, unless the terminal moves
//! them. Before the row pass, a render looks for a block of rows that the
//! painted frame holds a fixed distance from where the shown frame has
//! them, scrolls that block inside a scroll region, and leaves the row pass
//! to paint only what scrolling exposed.
//!
//! Candidate distances come from row hashes: every changed row votes for
//! each distance at which a shown row hashes the same. A repeated row, such
//! as a border or a blank, votes for several distances, but the true
//! distance collects the votes of every row in the block. The winner is
//! then verified by comparing planes, so a hash collision costs a wasted
//! comparison and never a wrong frame.

use super::canvas::{Canvas, Cursor, Span};
use super::{Glyph, Pen};
use crate::ansi::emit::{CSI_LEN, CSI2_LEN, Sink};
use crate::ansi::screen::{ScrollRegion, Sd, Su};
use crate::renderer::Optimizations;

/// Rows that must change before a render looks for a scroll.
const MIN_CHANGED_ROWS: usize = 3;

/// The most shown rows one hash votes through, which keeps a frame of
/// identical rows from costing a vote per pair.
const MAX_VOTES_PER_ROW: usize = 8;

/// The bytes a scroll costs beyond the cursor move that follows it: the
/// region, the scroll, and the region reset.
const SCROLL_COST: usize = CSI2_LEN + CSI_LEN + 3;

/// The bytes a typical cursor move to a changed run costs.
const MOVE_COST: usize = 6;

impl Canvas {
    /// Scroll a block of rows that moved, when that is cheaper than
    /// repainting them.
    pub(crate) fn scroll_moved_rows(&mut self, out: &mut Vec<u8>) {
        if !self
            .optimizations
            .contains(Optimizations::CSR | Optimizations::SU_SD)
        {
            return;
        }
        let h = usize::from(self.height);
        let changed: Vec<bool> = (0..h)
            .map(|y| !self.damage[y].is_clean() && !self.row_equal(y, y))
            .collect();
        if changed.iter().filter(|&&c| c).count() < MIN_CHANGED_ROWS {
            return;
        }
        let Some(distance) = self.likely_distance(&changed) else {
            return;
        };
        let Some((first, last, saved)) = self.verified_block(distance, &changed) else {
            return;
        };
        if saved <= SCROLL_COST + self.exposure_cost(first, last, distance) {
            return;
        }
        self.scroll(out, first, last, distance);
    }

    /// The distance most changed rows moved by, positive when content moved
    /// up, voted for by row hashes.
    fn likely_distance(&self, changed: &[bool]) -> Option<isize> {
        let h = changed.len();
        let shown: Vec<u64> = (0..h).map(|y| self.row_hash(y, false)).collect();
        let mut by_hash: rustc_hash::FxHashMap<u64, Vec<usize>> = Default::default();
        for (y, &hash) in shown.iter().enumerate() {
            let rows = by_hash.entry(hash).or_default();
            if rows.len() < MAX_VOTES_PER_ROW {
                rows.push(y);
            }
        }
        // votes[h - 1 + d] counts distance d in -(h - 1)..=(h - 1).
        let mut votes = vec![0u32; 2 * h - 1];
        for (y, _) in changed.iter().enumerate().filter(|&(_, &c)| c) {
            for &from in by_hash.get(&self.row_hash(y, true)).into_iter().flatten() {
                if from != y {
                    votes[h - 1 + from - y] += 1;
                }
            }
        }
        let (best, &count) = votes.iter().enumerate().max_by_key(|&(_, &count)| count)?;
        (count >= 2).then(|| best as isize - (h as isize - 1))
    }

    /// The longest block of rows that the painted frame holds `distance`
    /// rows from where the shown frame has them, and about the bytes
    /// scrolling it saves: what repainting its changed rows would take.
    fn verified_block(&self, distance: isize, changed: &[bool]) -> Option<(usize, usize, usize)> {
        let h = changed.len() as isize;
        let (mut best, mut run_start, mut run_saved) = (None::<(usize, usize, usize)>, None, 0);
        for y in 0..h {
            let from = y + distance;
            let moved = (0..h).contains(&from) && self.row_equal(y as usize, from as usize);
            if moved {
                let start = *run_start.get_or_insert(y as usize);
                if changed[y as usize] {
                    run_saved += self.repaint_cost(y as usize);
                }
                if best.is_none_or(|(_, _, saved)| run_saved > saved) {
                    best = Some((start, y as usize, run_saved));
                }
            } else {
                run_start = None;
                run_saved = 0;
            }
        }
        best
    }

    /// About the bytes that scrolling `first..=last` by `distance` makes the
    /// row pass write beyond what it writes anyway: a row the scroll exposes
    /// starts blank, so each of its painted cells that is not blank is
    /// drawn, where without the scroll only its changed cells would be.
    fn exposure_cost(&self, first: usize, last: usize, distance: isize) -> usize {
        let n = distance.unsigned_abs();
        let exposed = if distance > 0 {
            last + 1..last + 1 + n
        } else {
            first - n..first
        };
        let w = usize::from(self.width);
        exposed
            .map(|y| {
                let row = y * w..(y + 1) * w;
                let drawn = self.next.glyphs[row.clone()]
                    .iter()
                    .zip(&self.next.pens[row])
                    .filter(|&(&g, &p)| g != Glyph::SPACE || p != Pen::DEFAULT)
                    .count();
                (drawn + MOVE_COST).saturating_sub(self.repaint_cost(y))
            })
            .sum()
    }

    /// Scroll painted rows `first..=last` into place: they are shown
    /// `distance` rows away.
    fn scroll(&mut self, out: &mut Vec<u8>, first: usize, last: usize, distance: isize) {
        // The region spans the rows the block moves between.
        let (top, bottom) = if distance > 0 {
            (first, last + distance as usize)
        } else {
            (first - distance.unsigned_abs(), last)
        };
        let n = distance.unsigned_abs() as u16;
        // Scrolled-in rows take the pen's background; keep them default.
        if self.wire != Pen::DEFAULT {
            self.set_pen(out, Pen::DEFAULT);
        }
        let region = ScrollRegion {
            top: top as u16,
            bottom: bottom as u16,
        };
        if distance > 0 {
            out.emit((region, Su::new(n), *b"\x1b[r"));
        } else {
            out.emit((region, Sd::new(n), *b"\x1b[r"));
        }
        // Setting the region homes the cursor.
        self.cursor = Cursor::Unknown;

        let w = usize::from(self.width);
        let n = usize::from(n);
        let (glyphs, pens) = (&mut self.shown.glyphs, &mut self.shown.pens);
        let (moved, exposed) = if distance > 0 {
            (
                (top + n) * w..(bottom + 1) * w,
                (bottom + 1 - n) * w..(bottom + 1) * w,
            )
        } else {
            (top * w..(bottom + 1 - n) * w, top * w..(top + n) * w)
        };
        let dest = if distance > 0 { top * w } else { (top + n) * w };
        glyphs.copy_within(moved.clone(), dest);
        pens.copy_within(moved, dest);
        glyphs[exposed.clone()].fill(Glyph::SPACE);
        pens[exposed].fill(Pen::DEFAULT);
        for span in &mut self.damage[top..=bottom] {
            *span = Span {
                lo: 0,
                hi: self.width,
            };
        }
    }

    /// Whether painted row `y` equals shown row `from`.
    fn row_equal(&self, y: usize, from: usize) -> bool {
        let w = usize::from(self.width);
        let (next, shown) = (y * w..(y + 1) * w, from * w..(from + 1) * w);
        self.next.glyphs[next.clone()] == self.shown.glyphs[shown.clone()]
            && self.next.pens[next] == self.shown.pens[shown]
    }

    /// About the bytes repainting row `y` takes: a byte per changed cell
    /// and a cursor move per run of them.
    fn repaint_cost(&self, y: usize) -> usize {
        let w = usize::from(self.width);
        let row = y * w..(y + 1) * w;
        let changed = self.next.glyphs[row.clone()]
            .iter()
            .zip(&self.shown.glyphs[row.clone()])
            .zip(
                self.next.pens[row.clone()]
                    .iter()
                    .zip(&self.shown.pens[row]),
            )
            .map(|((a, b), (p, q))| a != b || p != q);
        let (mut cells, mut runs, mut in_run) = (0, 0, false);
        for changed in changed {
            cells += usize::from(changed);
            runs += usize::from(changed && !in_run);
            in_run = changed;
        }
        cells + MOVE_COST * runs
    }

    /// A hash of row `y` of the painted frame, or of the shown one.
    ///
    /// Four independent lanes keep the multiply chains from serializing.
    fn row_hash(&self, y: usize, painted: bool) -> u64 {
        const K: u64 = 0x9E37_79B9_7F4A_7C15;
        let w = usize::from(self.width);
        let planes = if painted { &self.next } else { &self.shown };
        let (glyphs, pens) = (
            &planes.glyphs[y * w..(y + 1) * w],
            &planes.pens[y * w..(y + 1) * w],
        );
        let mut lanes = [K, K.rotate_left(16), K.rotate_left(32), K.rotate_left(48)];
        for (i, (g, p)) in glyphs.iter().zip(pens).enumerate() {
            let lane = &mut lanes[i % 4];
            *lane = (*lane ^ u64::from(g.0) ^ p.0.rotate_left(29)).wrapping_mul(K);
        }
        lanes.iter().fold(0, |h: u64, &lane| {
            (h.rotate_left(23) ^ lane).wrapping_mul(K)
        })
    }
}
