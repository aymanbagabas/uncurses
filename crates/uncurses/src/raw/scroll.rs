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

use super::canvas::Span;
use super::diff::{Cells, MOVE, change_cost};
use super::render::Pass;
use super::{Glyph, Pen};
use crate::renderer::Optimizations;

/// Rows that must change before a render looks for a scroll.
const MIN_CHANGED_ROWS: usize = 3;

/// The most shown rows one hash votes through, which keeps a frame of
/// identical rows from costing a vote per pair.
const MAX_VOTES_PER_ROW: usize = 8;

/// Columns a row hash reads from the start of the row, and again spread
/// across the rest.
const HASH_SAMPLES: usize = 16;

impl Pass<'_> {
    /// Scroll a block of rows that moved, when that is cheaper than
    /// repainting them.
    pub(super) fn scroll_moved_rows(&mut self) {
        let caps = self.term.caps;
        if !caps.has(Optimizations::CSR | Optimizations::SU_SD) && !caps.has(Optimizations::IL_DL) {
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
        self.scratch.repaint.resize(self.h(), u32::MAX);
        // The best-voted distances get a verified block each, best first,
        // until one covers every changed row; the block that saves the most
        // bytes scrolls.
        let w = self.w();
        let mut best: Option<(isize, usize, usize, usize)> = None;
        for distance in candidates.into_iter().flatten() {
            let Some(block) = self.verified_block(distance) else {
                continue;
            };
            let (top, bottom) = region(block.first, block.last, distance);
            let cost = self.term.scroll_cost(top, bottom, distance)
                + self.exposure_cost(block.first, block.last, distance);
            // Repainting a changed row takes at least a move and a cell,
            // which settles most blocks without pricing their rows.
            let mut saved = block.changed * (MOVE + 1);
            if saved <= cost {
                saved = (block.first..=block.last)
                    .map(|y| self.cached_repaint_cost(y))
                    .sum();
            }
            if saved > cost
                && best.is_none_or(|(_, _, _, net)| saved - cost > net)
                && self.term.known(top * w..(bottom + 1) * w)
            {
                best = Some((distance, block.first, block.last, saved - cost));
            }
            // The rows a scroll exposes are painted after it either way.
            if block.changed + distance.unsigned_abs() >= changed {
                break;
            }
        }
        if let Some((distance, first, last, _)) = best {
            self.scroll(first, last, distance);
        }
    }

    /// The distances most changed rows moved by, positive when content
    /// moved up, voted for by row hashes: up to three that share the most
    /// votes, shortest first.
    ///
    /// Each changed row votes for the shown rows nearest it that hash the
    /// same, so in repeating content the short distances collect the votes.
    fn likely_distances(&mut self) -> [Option<isize>; 3] {
        let h = self.h();
        let mut shown_rows = std::mem::take(&mut self.scratch.shown_rows);
        let mut votes = std::mem::take(&mut self.scratch.votes);
        let mut hashes = std::mem::take(&mut self.scratch.hashes);
        let mut hashed = std::mem::take(&mut self.scratch.hashed);
        if hashed.len() != h {
            hashed.clear();
            hashed.resize(h, false);
            hashes.resize(h, (0, 0));
        }
        // A shown row hashes as it did last frame unless it was written to
        // since.
        for y in 0..h {
            if !hashed[y] {
                (hashes[y].0, hashed[y]) = (self.row_hash(y, false), true);
            }
            hashes[y].1 = if self.scratch.changed[y] {
                self.row_hash(y, true)
            } else {
                0
            };
        }
        shown_rows.clear();
        shown_rows.extend(
            hashes
                .iter()
                .enumerate()
                .map(|(y, &(hash, _))| (hash, y as u16)),
        );
        shown_rows.sort_unstable();
        // votes[h - 1 + d] counts distance d in -(h - 1)..=(h - 1).
        votes.clear();
        votes.resize(2 * h - 1, 0);
        for y in (0..h).filter(|&y| self.scratch.changed[y]) {
            let hash = hashes[y].1;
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
        self.scratch.hashes = hashes;
        self.scratch.hashed = hashed;
        // Only a distance with as many votes as the best can beat it.
        let top = best[0].map_or(0, |(count, _)| count);
        best.map(|entry| {
            entry
                .filter(|&(count, _)| count == top)
                .map(|(_, distance)| distance)
        })
    }

    /// The block of rows that the painted frame holds `distance` rows from
    /// where the shown frame has them, with the most changed rows.
    ///
    /// A block worth scrolling holds a changed row, and a changed row that
    /// moved hashes as the shown row it came from does, so blocks grow from
    /// those rows alone, a row comparison at a time, rather than from a
    /// comparison of every row.
    fn verified_block(&self, distance: isize) -> Option<Block> {
        let h = self.scratch.changed.len() as isize;
        let moved = |y: isize| {
            (0..h).contains(&(y + distance)) && self.row_equal(y as usize, (y + distance) as usize)
        };
        let mut best = None::<Block>;
        let mut y = 0;
        while y < h {
            let from = y + distance;
            let seed = self.scratch.changed[y as usize]
                && (0..h).contains(&from)
                && self.scratch.hashes[y as usize].1 == self.scratch.hashes[from as usize].0
                && moved(y);
            if !seed {
                y += 1;
                continue;
            }
            let (mut first, mut last) = (y, y);
            while first > 0 && moved(first - 1) {
                first -= 1;
            }
            while last + 1 < h && moved(last + 1) {
                last += 1;
            }
            let block = Block {
                first: first as usize,
                last: last as usize,
                changed: self.scratch.changed[first as usize..=last as usize]
                    .iter()
                    .filter(|&&c| c)
                    .count(),
            };
            if best.is_none_or(|best| block.changed > best.changed) {
                best = Some(block);
            }
            y = last + 1;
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
        let w = self.w();
        let mut cost = 0;
        for y in exposed {
            let drawn = Cells::of(self.next, y * w..(y + 1) * w)
                .drawn_bytes(Glyph::SPACE.0, Pen::DEFAULT.0);
            cost += (drawn + MOVE).saturating_sub(self.cached_repaint_cost(y));
        }
        cost
    }

    /// Scroll painted rows `first..=last` into place: they are shown
    /// `distance` rows away.
    fn scroll(&mut self, first: usize, last: usize, distance: isize) {
        let (top, bottom) = region(first, last, distance);
        self.term.scroll(&mut self.o, top, bottom, distance);
        self.scratch.forget_hashes(top..bottom + 1);
        let n = distance.unsigned_abs();
        let exposed = if distance > 0 {
            bottom + 1 - n..bottom + 1
        } else {
            top..top + n
        };
        // The block now matches; the exposed rows are blank and are painted
        // by the row pass.
        self.scratch.changed[first..=last].fill(false);
        for y in exposed {
            self.damage[y] = Span {
                lo: 0,
                hi: self.term.width,
            };
            self.scratch.changed[y] = true;
        }
    }

    /// Whether painted row `y` equals shown row `from`.
    fn row_equal(&self, y: usize, from: usize) -> bool {
        let w = self.w();
        let (next, shown) = (y * w..(y + 1) * w, from * w..(from + 1) * w);
        let term = &self.term.shown;
        self.next.glyph_words(next.clone()) == term.glyph_words(shown.clone())
            && self.next.pen_words(next) == term.pen_words(shown)
    }

    /// [`repaint_cost`](Self::repaint_cost) of row `y`, remembered for the
    /// frame; an unchanged row costs nothing.
    fn cached_repaint_cost(&mut self, y: usize) -> usize {
        if !self.scratch.changed[y] {
            return 0;
        }
        if self.scratch.repaint[y] == u32::MAX {
            let mut cost = self.repaint_cost(y);
            if self.blank_row(y).is_some_and(|pen| self.term.erasable(pen)) {
                // A row that ends up blank is a move and an erase.
                cost = cost.min(MOVE + 3);
            }
            self.scratch.repaint[y] = cost as u32;
        }
        self.scratch.repaint[y] as usize
    }

    /// About the bytes repainting row `y` takes: a byte per changed cell
    /// and a cursor move per stretch of them.
    fn repaint_cost(&self, y: usize) -> usize {
        let w = self.w();
        MOVE + change_cost(
            self.next,
            &self.term.shown,
            y * w..(y + 1) * w,
            MOVE,
            usize::MAX,
        )
    }

    /// A hash of row `y` of the painted frame, or of the shown one, over
    /// its first [`HASH_SAMPLES`] columns and as many more spread across
    /// the rest.
    ///
    /// Rows that hash alike only earn a vote; the vote is verified by
    /// comparing whole rows. What tells rows apart is mostly near the
    /// start, as in a list, a log, or a table, so the start is read whole;
    /// the samples catch the rest. Each cell folds to a 32-bit word and is
    /// mixed on its own, salted by its place, so the start of the row
    /// hashes as one vector sum.
    fn row_hash(&self, y: usize, painted: bool) -> u64 {
        const K: u32 = 0x9E37_79B9;
        let w = self.w();
        let planes = if painted { self.next } else { &self.term.shown };
        let glyphs = planes.glyph_words(y * w..(y + 1) * w);
        let pens = planes.pen_words(y * w..(y + 1) * w);
        let mix = |x: usize| {
            let (glyph, pen) = (glyphs[x], pens[x]);
            let cell = glyph ^ pen as u32 ^ ((pen >> 32) as u32).rotate_left(13);
            (cell ^ (x as u32).wrapping_mul(K)).wrapping_mul(K | 1)
        };
        let head = HASH_SAMPLES.min(w);
        let mut hash = (0..head).fold(0u32, |hash, x| hash.wrapping_add(mix(x)));
        let step = (w - head).div_ceil(HASH_SAMPLES).max(1);
        for x in (head..w).step_by(step) {
            hash = hash.wrapping_add(mix(x));
        }
        u64::from(hash.wrapping_mul(K)) | (u64::from(glyphs.first().copied().unwrap_or(0)) << 32)
    }
}

/// Rows `first..=last` of the painted frame, which a scroll would move
/// into place, `changed` of them changed.
#[derive(Debug, Clone, Copy)]
struct Block {
    first: usize,
    last: usize,
    changed: usize,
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
