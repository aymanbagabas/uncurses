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
use crate::ansi::emit::Emit;
use crate::ansi::emit::{CSI_LEN, CSI2_LEN, Sink};
use crate::ansi::screen::{El, ScrollRegion, Sd, Su};
use crate::renderer::Optimizations;

/// Rows that must change before a render looks for a scroll.
const MIN_CHANGED_ROWS: usize = 3;

/// The most shown rows one hash votes through, which keeps a frame of
/// identical rows from costing a vote per pair.
const MAX_VOTES_PER_ROW: usize = 8;

/// The bytes a scroll costs beyond the cursor move that follows it: the
/// region, the scroll, and the region reset.
const SCROLL_COST: usize = CSI2_LEN + CSI_LEN + 3;

/// Columns a row hash samples.
const HASH_SAMPLES: usize = 24;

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
        let changed = self.scratch.changed.iter().filter(|&&c| c).count();
        if changed < MIN_CHANGED_ROWS {
            return;
        }
        let candidates = self.likely_distances();
        if candidates[0].is_none() {
            return;
        }
        // What repainting each row would take, worked out once per frame
        // for the rows a candidate block reaches.
        self.scratch.repaint.clear();
        self.scratch
            .repaint
            .resize(usize::from(self.height), u32::MAX);
        // The best-voted distances get a verified block each, best first,
        // until one covers every changed row; the block that saves the most
        // bytes scrolls.
        let w = usize::from(self.width);
        let mut best: Option<(isize, usize, usize, usize)> = None;
        for distance in candidates.into_iter().flatten() {
            let Some((first, last, saved)) = self.verified_block(distance) else {
                continue;
            };
            let (top, bottom) = region(first, last, distance);
            let cost = SCROLL_COST + self.exposure_cost(first, last, distance);
            if saved > cost
                && best.is_none_or(|(_, _, _, net)| saved - cost > net)
                && self.known(top * w..(bottom + 1) * w)
            {
                best = Some((distance, first, last, saved - cost));
            }
            // The rows a scroll exposes are painted after it either way.
            let covered = self.scratch.changed[first..=last]
                .iter()
                .filter(|&&c| c)
                .count();
            if covered + distance.unsigned_abs() >= changed {
                break;
            }
        }
        if let Some((distance, first, last, _)) = best {
            self.scroll(out, first, last, distance);
        }
    }

    /// The distances most changed rows moved by, positive when content
    /// moved up, voted for by row hashes: up to three that share the most
    /// votes, shortest first.
    ///
    /// Each changed row votes for the shown rows nearest it that hash the
    /// same, so in repeating content the short distances collect the votes.
    fn likely_distances(&mut self) -> [Option<isize>; 3] {
        let h = usize::from(self.height);
        let mut shown_rows = std::mem::take(&mut self.scratch.shown_rows);
        let mut votes = std::mem::take(&mut self.scratch.votes);
        shown_rows.clear();
        shown_rows.extend((0..h).map(|y| (self.row_hash(y, false), y as u16)));
        shown_rows.sort_unstable();
        // votes[h - 1 + d] counts distance d in -(h - 1)..=(h - 1).
        votes.clear();
        votes.resize(2 * h - 1, 0);
        for y in (0..h).filter(|&y| self.scratch.changed[y]) {
            let hash = self.row_hash(y, true);
            let first = shown_rows.partition_point(|&(other, _)| other < hash);
            if shown_rows
                .get(first)
                .is_none_or(|&(other, _)| other != hash)
            {
                continue;
            }
            let last = first + shown_rows[first..].partition_point(|&(other, _)| other == hash);
            // Rows of one hash are sorted by row: start where `y` would be.
            let at =
                first + shown_rows[first..last].partition_point(|&(_, row)| usize::from(row) < y);
            let below = at.saturating_sub(MAX_VOTES_PER_ROW / 2).max(first);
            let above = (at + MAX_VOTES_PER_ROW / 2).min(last);
            for &(_, from) in &shown_rows[below..above] {
                let from = usize::from(from);
                if from != y {
                    votes[h - 1 + from - y] += 1;
                }
            }
        }
        let mut best = [None::<(u32, isize)>; 3];
        for (index, &count) in votes.iter().enumerate().filter(|&(_, &count)| count >= 2) {
            let distance = index as isize - (h as isize - 1);
            // More votes first, then the shorter distance.
            let rank = |(c, d): (u32, isize)| (c, std::cmp::Reverse(d.unsigned_abs()));
            let mut entry = (count, distance);
            for slot in &mut best {
                match slot {
                    None => {
                        *slot = Some(entry);
                        break;
                    }
                    Some(held) if rank(entry) > rank(*held) => std::mem::swap(held, &mut entry),
                    Some(_) => {}
                }
            }
        }
        self.scratch.shown_rows = shown_rows;
        self.scratch.votes = votes;
        // Only a distance with as many votes as the best can beat it.
        let top = best[0].map_or(0, |(count, _)| count);
        best.map(|entry| {
            entry
                .filter(|&(count, _)| count == top)
                .map(|(_, distance)| distance)
        })
    }

    /// The longest block of rows that the painted frame holds `distance`
    /// rows from where the shown frame has them, and about the bytes
    /// scrolling it saves: what repainting its changed rows would take.
    fn verified_block(&mut self, distance: isize) -> Option<(usize, usize, usize)> {
        let h = self.scratch.changed.len() as isize;
        let (mut best, mut run_start, mut run_saved) = (None::<(usize, usize, usize)>, None, 0);
        for y in 0..h {
            let from = y + distance;
            let moved = (0..h).contains(&from) && self.row_equal(y as usize, from as usize);
            if moved {
                let start = *run_start.get_or_insert(y as usize);
                run_saved += self.cached_repaint_cost(y as usize);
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
    fn exposure_cost(&mut self, first: usize, last: usize, distance: isize) -> usize {
        let n = distance.unsigned_abs();
        let exposed = if distance > 0 {
            last + 1..last + 1 + n
        } else {
            first - n..first
        };
        let w = usize::from(self.width);
        let mut cost = 0;
        for y in exposed {
            let row = y * w..(y + 1) * w;
            let drawn = self.next.glyphs[row.clone()]
                .iter()
                .zip(&self.next.pens[row])
                .filter(|&(&g, &p)| g != Glyph::SPACE || p != Pen::DEFAULT)
                .count();
            cost += (drawn + MOVE_COST).saturating_sub(self.cached_repaint_cost(y));
        }
        cost
    }

    /// Scroll painted rows `first..=last` into place: they are shown
    /// `distance` rows away.
    fn scroll(&mut self, out: &mut Vec<u8>, first: usize, last: usize, distance: isize) {
        let (top, bottom) = region(first, last, distance);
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
            ((top + n) * w..(bottom + 1) * w, bottom + 1 - n..bottom + 1)
        } else {
            (top * w..(bottom + 1 - n) * w, top..top + n)
        };
        let dest = if distance > 0 { top * w } else { (top + n) * w };
        glyphs.copy_within(moved.clone(), dest);
        pens.copy_within(moved, dest);
        glyphs[exposed.start * w..exposed.end * w].fill(Glyph::SPACE);
        pens[exposed.start * w..exposed.end * w].fill(Pen::DEFAULT);
        // The block now matches; the exposed rows are blank and are painted
        // by the row pass.
        self.scratch.changed[first..=last].fill(false);
        for y in exposed {
            self.damage[y] = Span {
                lo: 0,
                hi: self.width,
            };
            self.scratch.changed[y] = true;
        }
    }

    /// Whether painted row `y` equals shown row `from`.
    fn row_equal(&self, y: usize, from: usize) -> bool {
        let w = usize::from(self.width);
        let (next, shown) = (y * w..(y + 1) * w, from * w..(from + 1) * w);
        self.next.glyph_words(next.clone()) == self.shown.glyph_words(shown.clone())
            && self.next.pen_words(next) == self.shown.pen_words(shown)
    }

    /// [`repaint_cost`](Self::repaint_cost) of row `y`, remembered for the
    /// frame; an unchanged row costs nothing.
    fn cached_repaint_cost(&mut self, y: usize) -> usize {
        if !self.scratch.changed[y] {
            return 0;
        }
        if self.scratch.repaint[y] == u32::MAX {
            let mut cost = self.repaint_cost(y);
            if self
                .blank_tail(y * usize::from(self.width))
                .is_some_and(|(from, _)| from == 0)
            {
                // A row that ends up blank is a move and an erase.
                cost = cost.min(MOVE_COST + El::Right.max_len());
            }
            self.scratch.repaint[y] = cost as u32;
        }
        self.scratch.repaint[y] as usize
    }

    /// About the bytes repainting row `y` takes: a byte per changed cell
    /// and a cursor move per run of them.
    ///
    /// The count is a branch-free fold over the planes, which vectorizes.
    fn repaint_cost(&self, y: usize) -> usize {
        let w = usize::from(self.width);
        let row = y * w..(y + 1) * w;
        let (glyphs, shown_glyphs) = (
            self.next.glyph_words(row.clone()),
            self.shown.glyph_words(row.clone()),
        );
        let (pens, shown_pens) = (self.next.pen_words(row.clone()), self.shown.pen_words(row));
        let (mut cells, mut starts, mut previous) = (0, 0, 0);
        for x in 0..w {
            let changed = usize::from(glyphs[x] != shown_glyphs[x] || pens[x] != shown_pens[x]);
            cells += changed;
            starts += changed & !previous;
            previous = changed;
        }
        cells + MOVE_COST * starts
    }

    /// A hash of row `y` of the painted frame, or of the shown one, over a
    /// sample of its columns.
    ///
    /// Rows that hash alike only earn a vote; the vote is verified by
    /// comparing whole rows. Sampling a fixed number of columns keeps the
    /// cost of a vote independent of the width.
    fn row_hash(&self, y: usize, painted: bool) -> u64 {
        const K: u64 = 0x9E37_79B9_7F4A_7C15;
        let w = usize::from(self.width);
        if w == 0 {
            return 0;
        }
        let planes = if painted { &self.next } else { &self.shown };
        let row = y * w;
        let step = w.div_ceil(HASH_SAMPLES).max(1);
        let mut hash = K;
        for x in (0..w).step_by(step).chain([w - 1]) {
            let (g, p) = (planes.glyphs[row + x].0, planes.pens[row + x].0);
            hash = (hash ^ u64::from(g) ^ p.rotate_left(29)).wrapping_mul(K);
        }
        hash ^ (hash >> 32)
    }
}

/// The scroll region for moving painted rows `first..=last` that are shown
/// `distance` rows away: it spans the rows the block moves between.
fn region(first: usize, last: usize, distance: isize) -> (usize, usize) {
    if distance > 0 {
        (first, last + distance as usize)
    } else {
        (first - distance.unsigned_abs(), last)
    }
}
