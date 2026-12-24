//! Scrolling rows that moved instead of repainting them.
//!
//! A log that grows by a line, a list that moves by one entry, and a pager
//! that scrolls all repaint every row they move, unless the terminal moves
//! them. Before the row pass, a render looks for a block of rows that the
//! painted frame holds a fixed distance from where the shown frame has
//! them, scrolls that block inside a scroll region, and leaves the row pass
//! to paint what scrolling exposed or failed to line up. When frames are
//! presented at once, separate stretches moving the same distance can share
//! one scroll when repairing the rows between them costs less than the extra
//! rows saved.
//!
//! Candidate distances come from row hashes: every changed row votes for
//! each distance at which a displaced row hashes the same. A repeat, such
//! as a border or a blank, votes for several distances, but the true
//! distance collects the votes of every row in the block. The winner is
//! then verified by comparing planes, so a hash collision costs a wasted
//! comparison and never a wrong frame.

use std::ops::Range;

use super::super::canvas::{Span, View};
use super::super::term::PaneForm;
use super::super::{Glyph, Pen};
use super::Pass;
use super::diff::{Cells, MOVE, change_cost, cost_between, last_difference};
use crate::renderer::Optimizations;

/// The most shown rows one hash votes through, which keeps a frame of
/// identical rows from costing a vote per pair.
const MAX_VOTES_PER_ROW: usize = 8;

/// Columns a row hash reads from the start of the row, and again spread
/// across the rest.
const HASH_SAMPLES: usize = 16;

/// The fewest unchanged cells in a row that read as content the frame
/// keeps, rather than a few its new text shares by chance.
const MIN_KEPT: usize = 3;

/// The scrolls a frame may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scrolls {
    /// None: rows that moved are repainted.
    None,
    /// Blocks whose every row lands where it belongs. A scroll moves every
    /// column of its rows, so these move nothing that should stay, and a
    /// terminal showing the frame as it arrives shows nothing out of place.
    Exact,
    /// Also blocks joined across rows that the scroll leaves to repair,
    /// which only a frame presented at once hides.
    Repaired,
}

impl Pass<'_> {
    /// Scroll a block of rows that moved, when that is cheaper than
    /// repainting them.
    pub(super) fn scroll_moved_rows(&mut self, changed: usize, scrolls: Scrolls) {
        // A screen scrolls whole on any terminal; a band only by lines.
        if self.term.band() && !self.term.caps.has(Optimizations::IL_DL) {
            return;
        }
        // Two changed rows can never cast two votes for a common
        // distance. Check the source directly, keeping the lower row
        // last so the usual drawing pass sets the outgoing cursor.
        let pair = if changed == 2 {
            let y = self.damage.iter().position(|s| s.changed()).unwrap();
            if !self.damage[y + 1].changed() || !self.row_equal(y, y + 1) {
                return;
            }
            Some(Block {
                first: y,
                last: y,
                changed: 1,
                gain: None,
            })
        } else {
            None
        };
        let candidates = if pair.is_some() {
            [Some(1), None, None]
        } else {
            self.likely_distances()
        };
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
        let joined = scrolls == Scrolls::Repaired;
        let mut best: Option<(isize, Block, usize)> = None;
        for distance in candidates.into_iter().flatten() {
            let Some(block) = pair.or_else(|| self.verified_block(distance, joined)) else {
                continue;
            };
            if !joined && self.blanks_kept_cells(block, distance) {
                continue;
            }
            let (top, bottom) = region(block.first, block.last, distance);
            let Some(cost) = self.term.scroll_cost(top, bottom, distance) else {
                continue;
            };
            let cost = cost + self.exposure_cost(block.first, block.last, distance);
            // Repainting a changed row takes at least a move and a cell,
            // which settles most blocks without pricing their rows.
            let floor = block.changed * (MOVE + 1);
            let saved = if block.gain.is_some() || floor <= cost {
                self.block_gain(block)
            } else {
                floor
            };
            // On equal savings a patched block that opens downward
            // leaves the last repair at the end of the reading order.
            let rank = |d, b: Block, net| (net, b.gain.is_some() && d > 0);
            if saved > cost
                && best
                    .is_none_or(|(d, b, net)| rank(distance, block, saved - cost) > rank(d, b, net))
                && self.owned(top * w..(bottom + 1) * w)
            {
                best = Some((distance, block, saved - cost));
            }
            // The rows a scroll exposes are painted after it either way.
            if block.changed + distance.unsigned_abs() >= changed {
                break;
            }
        }
        if let Some((distance, block, _)) = best {
            // Opening the bottom row can satisfy a trailing blank for
            // free. Preserve the old right endpoint as a demand so a
            // repair still advances through that blank.
            let bottom = region(block.first, block.last, distance).1;
            let endpoint = ((pair.is_some() || block.gain.is_some())
                && distance > 0
                && self.damage[bottom].changed())
            .then(|| {
                let row = bottom * w;
                last_difference(self.next, &self.term.shown, row, row + w) - 1
            })
            .filter(|&i| self.next.glyphs[i] == Glyph::SPACE && self.next.pens[i] == Pen::DEFAULT);
            self.scratch.repaired |=
                joined && (block.gain.is_some() || self.blanks_kept_cells(block, distance));
            self.scroll(block, distance);
            if let Some(i) = endpoint {
                self.term.shown.glyphs[i] = Glyph::UNKNOWN;
            }
        }
    }

    /// Scroll the columns of each pane whose rows moved, where the terminal
    /// confines a scroll to columns: a file tree beside an editor, a
    /// message list beside its channels, one side of a split.
    ///
    /// Panes are found as bands of columns that changed on some row, with
    /// unchanged columns between them, such as a border. Each band that is
    /// not the whole width votes for the distance its rows moved, by the
    /// hashes of their cells in the band, and the best-voted distance is
    /// verified by comparing those cells, so the scroll moves exactly the
    /// rows that land where they belong, as one that goes out without
    /// synchronized output must.
    ///
    /// Any other terminal scrolls whole rows, and what stood still beside
    /// the pane is drawn again, when `scrolls` allows for repairs.
    pub(super) fn scroll_panes(&mut self, scrolls: Scrolls) {
        let caps = self.term.caps;
        // Rectangles and margins name rows, which a band's have not.
        let confined = !self.term.band()
            && (caps.has(Optimizations::RECT)
                || caps.has(Optimizations::SLRM | Optimizations::CSR | Optimizations::SU_SD));
        let whole =
            caps.has(Optimizations::CSR | Optimizations::SU_SD) || caps.has(Optimizations::IL_DL);
        if !confined && !(whole && scrolls == Scrolls::Repaired) {
            return;
        }
        let w = self.w();
        let mut columns = std::mem::take(&mut self.scratch.columns);
        columns.clear();
        columns.resize(w, false);
        for (y, span) in self.damage.iter().enumerate() {
            if span.changed() {
                let (lo, hi) = (usize::from(span.lo), usize::from(span.hi));
                for (x, column) in columns.iter_mut().enumerate().take(hi).skip(lo) {
                    *column |= !self.same(y * w + x);
                }
            }
        }
        let mut x = 0;
        while x < w {
            let Some(start) = (x..w).find(|&c| columns[c]) else {
                break;
            };
            let end = (start..w).find(|&c| !columns[c]).unwrap_or(w);
            x = end;
            if end - start >= MIN_PANE
                && end - start < w
                && let Some(distance) = self.pane_distance(start, end)
            {
                if confined {
                    self.scroll_pane_block(start, end, distance);
                } else {
                    self.scroll_around_pane(distance);
                }
            }
        }
        self.scratch.columns = columns;
    }

    /// How far most changed rows of columns `left..right` moved, leaving
    /// those rows in the scratch space.
    fn pane_distance(&mut self, left: usize, right: usize) -> Option<isize> {
        let (w, h) = (self.w(), self.h());
        let mut hashes = std::mem::take(&mut self.scratch.pane_hashes);
        hashes.clear();
        hashes.resize(h, (0, 0));
        let mut moved = std::mem::take(&mut self.scratch.pane_rows);
        moved.clear();
        for (y, entry) in hashes.iter_mut().enumerate() {
            if self.damage[y].changed() && !self.band_equal(y, y, left, right) {
                *entry = (
                    band_hash(&self.term.shown.view(), y * w + left..y * w + right),
                    band_hash(self.next, y * w + left..y * w + right),
                );
                moved.push(y);
            }
        }
        // votes[h - 1 + d] counts distance d.
        let mut votes = std::mem::take(&mut self.scratch.votes);
        votes.clear();
        votes.resize(2 * h - 1, 0);
        for &y in &moved {
            for &from in &moved {
                if from != y && hashes[y].1 == hashes[from].0 {
                    votes[h - 1 + from - y] += 1;
                }
            }
        }
        let best = votes
            .iter()
            .enumerate()
            .filter(|&(_, &count)| count >= 2)
            .max_by_key(|&(i, &count)| {
                (
                    count,
                    std::cmp::Reverse((i as isize - (h as isize - 1)).abs()),
                )
            })
            .map(|(i, _)| i as isize - (h as isize - 1));
        self.scratch.votes = votes;
        self.scratch.pane_hashes = hashes;
        self.scratch.pane_rows = moved;
        best
    }

    /// Scroll the whole rows that moving `distance` rows saves the most
    /// bytes on, though what stood still in them is drawn again: a file
    /// tree costs less than the text of the editor beside it.
    fn scroll_around_pane(&mut self, distance: isize) {
        let (w, h) = (self.w(), self.h());
        self.scratch.repaint.clear();
        self.scratch.repaint.resize(h, u32::MAX);
        // The stretch of rows with the highest sum of savings.
        let (mut best, mut first, mut sum) = (None, 0, 0isize);
        for y in 0..h {
            let Some(from) = y.checked_add_signed(distance).filter(|&from| from < h) else {
                continue;
            };
            if sum <= 0 {
                (first, sum) = (y, 0);
            }
            let before = self.cached_repaint_cost(y);
            sum += before as isize - self.repair(y, from, usize::MAX) as isize;
            if best.is_none_or(|(most, _, _)| sum > most) {
                best = Some((sum, first, y));
            }
        }
        let Some((gain @ 1.., first, last)) = best else {
            return;
        };
        let (top, bottom) = region(first, last, distance);
        let Some(cost) = self.term.scroll_cost(top, bottom, distance) else {
            return;
        };
        let cost = cost + self.exposure_cost(first, last, distance);
        if gain as usize > cost && self.owned(top * w..(bottom + 1) * w) {
            let block = Block {
                first,
                last,
                changed: last + 1 - first,
                gain: Some(gain as usize),
            };
            // What stood still beside the pane moves too, to be drawn again.
            self.scratch.repaired = true;
            self.scroll(block, distance);
        }
    }

    /// About the bytes that drawing row `y` over what row `from` shows
    /// takes, or some price above `limit`.
    fn repair(&self, y: usize, from: usize, limit: usize) -> usize {
        let w = self.w();
        if self.row_equal(y, from) {
            return 0;
        }
        MOVE + cost_between(
            Cells::of(self.next, y * w..(y + 1) * w),
            Cells::of(&self.term.shown, from * w..(from + 1) * w),
            MOVE,
            limit,
        )
    }

    /// Scroll columns `left..right` of the longest stretch of rows that
    /// moved `distance` rows, when that saves bytes.
    fn scroll_pane_block(&mut self, left: usize, right: usize, distance: isize) {
        let (w, h) = (self.w(), self.h());
        let moved = &self.scratch.pane_rows;
        // The longest stretch of rows whose cells in the band are those
        // shown `distance` rows away, seeded on a changed row.
        let lands = |y: usize| {
            y.checked_add_signed(distance)
                .is_some_and(|from| from < h && self.band_equal(y, from, left, right))
        };
        let mut block: Option<(usize, usize)> = None;
        let mut y = 0;
        while y < h {
            if !(moved.binary_search(&y).is_ok() && lands(y)) {
                y += 1;
                continue;
            }
            let (first, mut last) = (y, y);
            while last + 1 < h && lands(last + 1) {
                last += 1;
            }
            let mut first = first;
            while first > 0 && lands(first - 1) {
                first -= 1;
            }
            if block.is_none_or(|(a, b)| last - first > b - a) {
                block = Some((first, last));
            }
            y = last + 1;
        }
        let Some((first, last)) = block else {
            return;
        };
        let (top, bottom) = region(first, last, distance);
        // Neither edge of the band may split a wide glyph, in what is shown
        // or in what is painted.
        let splits = |planes: &View<'_>, y: usize| {
            planes.glyphs[y * w + left].is_continuation()
                || (right < w && planes.glyphs[y * w + right].is_continuation())
        };
        let shown = self.term.shown.view();
        if (top..=bottom).any(|y| {
            splits(&shown, y) || splits(self.next, y) || !self.owned(y * w + left..y * w + right)
        }) {
            return;
        }
        let Some((cost, form)) = self
            .term
            .pane_scroll_plan(top, bottom, left, right - 1, distance)
        else {
            return;
        };
        let band = |y: usize| y * w + left..y * w + right;
        let saved: usize = (first..=last)
            .filter(|&y| moved.binary_search(&y).is_ok())
            .map(|y| MOVE + change_cost(self.next, &self.term.shown, band(y), MOVE, usize::MAX))
            .sum();
        // Blank opened rows draw every cell that is not blank; copied rows
        // keep what they showed, and draw what changed either way.
        let exposure: usize = if form == PaneForm::Margins {
            exposed(first, last, distance)
                .map(|y| {
                    let drawn =
                        Cells::of(self.next, band(y)).drawn_bytes(Glyph::SPACE.0, Pen::DEFAULT.0);
                    let before =
                        MOVE + change_cost(self.next, &self.term.shown, band(y), MOVE, usize::MAX);
                    (drawn + MOVE).saturating_sub(before)
                })
                .sum()
        } else {
            0
        };
        if saved <= cost + exposure {
            return;
        }
        self.flush();
        self.term.scroll_pane(
            &mut self.o,
            (top, bottom),
            (left, right - 1),
            distance,
            form,
        );
        self.moved_under(top..bottom + 1, left..right);
    }

    /// Note that the terminal moved the cells in `cols` of rows `rows`:
    /// each row that changed, or now does, is looked at there.
    pub(super) fn moved_under(&mut self, rows: Range<usize>, cols: Range<usize>) {
        for y in rows {
            if self.damage[y].changed() || !self.band_equal(y, y, cols.start, cols.end) {
                let span = &mut self.damage[y];
                let (lo, hi) = (cols.start as u16, cols.end as u16);
                (span.lo, span.hi) = if span.changed() {
                    (span.lo.min(lo), span.hi.max(hi))
                } else {
                    (lo, hi)
                };
            }
        }
    }

    /// Whether columns `left..right` of painted row `y` equal those of
    /// shown row `from`.
    fn band_equal(&self, y: usize, from: usize, left: usize, right: usize) -> bool {
        let w = self.w();
        let (next, shown) = (
            y * w + left..y * w + right,
            from * w + left..from * w + right,
        );
        let term = &self.term.shown;
        self.next.glyph_words(next.clone()) == term.glyph_words(shown.clone())
            && self.next.pen_words(next) == term.pen_words(shown)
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
        // A row that stays in place is weak evidence for motion. Only
        // displaced sources vote. Equal neighbors can still extend a
        // verified block. Both hashes now live for just this pass.
        shown_rows.clear();
        hashes.resize(h, (0, 0));
        for (y, hashes) in hashes.iter_mut().enumerate() {
            if self.damage[y].changed() {
                let shown = match self.term.row_hashes.get(y) {
                    Some(&kept) if kept != 0 => kept,
                    _ => self.row_hash(y, false),
                };
                *hashes = (shown, self.row_hash(y, true));
                shown_rows.push((hashes.0, y as u16));
            }
        }
        self.scratch.hashed = true;
        shown_rows.sort_unstable();
        // votes[h - 1 + d] counts distance d in -(h - 1)..=(h - 1).
        votes.clear();
        votes.resize(2 * h - 1, 0);
        for y in (0..h).filter(|&y| self.damage[y].changed()) {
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
        // Only a distance with as many votes as the best can beat it.
        let top = best[0].map_or(0, |(count, _)| count);
        best.map(|entry| {
            entry
                .filter(|&(count, _)| count == top)
                .map(|(_, distance)| distance)
        })
    }

    /// Keep the painted hashes this frame worked out as those of the rows
    /// the terminal now shows, for the next frame's votes.
    pub(super) fn keep_row_hashes(&mut self) {
        if !std::mem::take(&mut self.scratch.hashed) {
            return;
        }
        for &(_, y) in &self.scratch.shown_rows {
            let y = usize::from(y);
            if let Some(kept) = self.term.row_hashes.get_mut(y) {
                *kept = self.scratch.hashes[y].1;
            }
        }
    }

    /// The next contiguous stretch of exact matches. Only a changed
    /// destination with a matching source hash can seed one. Grow it
    /// in both directions by comparing whole rows, including clean rows.
    fn next_stretch(&self, distance: isize, start: usize) -> Option<Block> {
        let changed = &self.damage;
        let hashes = &self.scratch.hashes;
        let source = |y: usize| {
            y.checked_add_signed(distance)
                .filter(|&i| i < changed.len())
        };
        let seed = (start..changed.len()).find(|&y| {
            changed[y].changed()
                && source(y).is_some_and(|i| {
                    changed[i].changed() && hashes[y].1 == hashes[i].0 && self.row_equal(y, i)
                })
        })?;
        let moved = |y| source(y).is_some_and(|i| y < changed.len() && self.row_equal(y, i));
        let (mut first, mut last) = (seed, seed);
        while first > start && moved(first - 1) {
            first -= 1;
        }
        while moved(last + 1) {
            last += 1;
        }
        Some(Block {
            first,
            last,
            gain: None,
            changed: changed[first..=last].iter().filter(|s| s.changed()).count(),
        })
    }

    /// Maximum savings over intervals of consecutive stretches, `joined`
    /// across the rows between them, or over single stretches. An interval
    /// ending here either starts here or extends the best one ending at the
    /// previous stretch. A single contiguous scroll never enters the loop
    /// and needs no row prices.
    fn verified_block(&mut self, distance: isize, joined: bool) -> Option<Block> {
        let mut best = self.next_stretch(distance, 0)?;
        let mut suffix = best;
        while let Some(mut next) = self.next_stretch(distance, suffix.last + 1) {
            if joined {
                let credit = self.block_gain(suffix);
                let repair = self.repair_cost(suffix.last + 1..next.first, distance, credit);
                if repair < credit {
                    next.gain = Some(self.block_gain(next) + credit - repair);
                    next.first = suffix.first;
                    next.changed += suffix.changed;
                }
            }
            if self.block_gain(next) > self.block_gain(best) {
                best = next;
            }
            suffix = next;
        }
        if joined {
            best = self.extend_block(best, distance);
        }
        Some(best)
    }

    /// Grow `block` by the rows beside it that its scroll leaves cheaper
    /// to repair than they are to repaint, as rows of text that move beside
    /// a list that stays are: the text comes along and only the list is
    /// redrawn. Each side grows as far as the rows it takes in save the
    /// most bytes together.
    fn extend_block(&mut self, mut block: Block, distance: isize) -> Block {
        let h = self.h() as isize;
        let mut gain = self.block_gain(block);
        let mut grown = false;
        for step in [-1isize, 1] {
            let edge = if step < 0 { block.first } else { block.last } as isize;
            let (mut net, mut best, mut reach) = (0isize, 0isize, edge);
            let mut y = edge + step;
            while (0..h).contains(&y) && (0..h).contains(&(y + distance)) {
                let (row, from) = (y as usize, (y + distance) as usize);
                let before = self.cached_repaint_cost(row);
                let after = self.repair(row, from, before + MOVE * 8);
                net += before as isize - after as isize;
                if net > best {
                    (best, reach) = (net, y);
                }
                y += step;
            }
            if reach != edge {
                let rows = if step < 0 {
                    reach..edge
                } else {
                    edge + 1..reach + 1
                };
                block.changed += rows.filter(|&r| self.damage[r as usize].changed()).count();
                if step < 0 {
                    block.first = reach as usize;
                } else {
                    block.last = reach as usize;
                }
                gain += best as usize;
                grown = true;
            }
        }
        if grown {
            block.gain = Some(gain);
        }
        block
    }

    fn block_gain(&mut self, block: Block) -> usize {
        block.gain.unwrap_or_else(|| {
            (block.first..=block.last)
                .map(|y| self.cached_repaint_cost(y))
                .sum()
        })
    }

    /// Charge only the extra work of repairing each intervening row
    /// after the move. A row that needed repainting anyway is cheaper
    /// to cross. Stop as soon as starting a new interval wins.
    fn repair_cost(
        &mut self,
        rows: std::ops::Range<usize>,
        distance: isize,
        limit: usize,
    ) -> usize {
        let mut cost = 0;
        for y in rows {
            let before = self.cached_repaint_cost(y);
            let from = y
                .checked_add_signed(distance)
                .expect("between two verified rows");
            let after = self.repair(y, from, before + limit - cost);
            cost += after.saturating_sub(before);
            if cost >= limit {
                break;
            }
        }
        cost
    }

    /// About the bytes that scrolling `first..=last` by `distance` makes the
    /// row pass write beyond what it writes anyway: a row the scroll exposes
    /// starts blank, so each of its painted cells that is not blank is
    /// drawn, where without the scroll only its changed cells would be.
    fn exposure_cost(&mut self, first: usize, last: usize, distance: isize) -> usize {
        let w = self.w();
        let mut cost = 0;
        for y in exposed(first, last, distance) {
            let drawn = Cells::of(self.next, y * w..(y + 1) * w)
                .drawn_bytes(Glyph::SPACE.0, Pen::DEFAULT.0);
            cost += (drawn + MOVE).saturating_sub(self.cached_repaint_cost(y));
        }
        cost
    }

    /// Whether scrolling `block` by `distance` blanks a stretch of cells that
    /// the frame keeps: [`MIN_KEPT`] cells in a row, on a row it exposes,
    /// that are not default blanks and stay as they are both there and on
    /// the row the scroll carries that row's old content to, as a label or
    /// a sidebar beside the scrolling text does. A terminal showing the
    /// frame as it arrives shows them vanish and return. Text that shares
    /// a few cells with what it replaces by chance rarely shares them with
    /// a second row, and only redraws with the rest of its row.
    fn blanks_kept_cells(&self, block: Block, distance: isize) -> bool {
        let w = self.w();
        // A default blank shows nothing to lose.
        let stays = |i: usize| {
            self.same(i)
                && (self.next.glyphs[i] != Glyph::SPACE || self.next.pens[i] != Pen::DEFAULT)
        };
        exposed(block.first, block.last, distance).any(|y| {
            let carried = y.checked_add_signed(-distance).filter(|&r| r < self.h());
            let mut run = 0;
            (0..w).any(|x| {
                let i = y * w + x;
                let kept = stays(i) && carried.is_none_or(|r| self.same(r * w + x));
                run = if kept { run + 1 } else { 0 };
                run == MIN_KEPT
            })
        })
    }

    /// Move a verified block and invalidate the rows that need repairs.
    fn scroll(&mut self, block: Block, distance: isize) {
        let Block { first, last, .. } = block;
        let (top, bottom) = region(first, last, distance);
        self.term.scroll(&mut self.o, top, bottom, distance);
        let n = distance.unsigned_abs();
        let exposed = if distance > 0 {
            bottom + 1 - n..bottom + 1
        } else {
            top..top + n
        };
        // Recompute damage for a composite interval from the actual
        // shifted planes. Old damage bounds do not cover a displaced
        // row, including one untouched by the caller.
        if block.gain.is_some() {
            let w = self.w();
            for y in first..=last {
                let changed = !self.next.same(&self.term.shown, y * w..(y + 1) * w);
                self.damage[y] = Span::CLEAN;
                if changed {
                    self.damage[y] = Span {
                        lo: 0,
                        hi: self.term.width,
                    };
                }
            }
        } else {
            self.damage[first..=last].fill(Span::CLEAN);
        }
        for y in exposed {
            self.damage[y] = Span {
                lo: 0,
                hi: self.term.width,
            };
        }
    }

    /// Whether painted row `y` equals shown row `from`.
    pub(super) fn row_equal(&self, y: usize, from: usize) -> bool {
        let w = self.w();
        let (next, shown) = (y * w..(y + 1) * w, from * w..(from + 1) * w);
        let term = &self.term.shown;
        self.next.glyph_words(next.clone()) == term.glyph_words(shown.clone())
            && self.next.pen_words(next) == term.pen_words(shown)
    }

    /// [`repaint_cost`](Self::repaint_cost) of row `y`, remembered for the
    /// frame; an unchanged row costs nothing.
    pub(super) fn cached_repaint_cost(&mut self, y: usize) -> usize {
        if !self.damage[y].changed() {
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
    pub(super) fn repaint_cost(&self, y: usize) -> usize {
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
        let planes = if painted {
            self.next
        } else {
            &self.term.shown.view()
        };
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

/// The narrowest band of columns worth scrolling as a pane.
const MIN_PANE: usize = 4;

/// A hash of the cells in `range` of `planes`.
pub(super) fn band_hash(planes: &View<'_>, range: std::ops::Range<usize>) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    let glyphs = planes.glyph_words(range.clone());
    let pens = planes.pen_words(range);
    glyphs.iter().zip(pens).fold(0u64, |hash, (&glyph, &pen)| {
        (hash.rotate_left(5) ^ u64::from(glyph) ^ pen.rotate_left(17)).wrapping_mul(K)
    })
}

/// An interval with `changed` exact matches that save a repaint.
#[derive(Debug, Clone, Copy)]
struct Block {
    first: usize,
    last: usize,
    changed: usize,
    /// Net savings after repairs. A single exact stretch needs no repair
    /// and can usually be accepted without pricing its individual rows.
    gain: Option<usize>,
}

/// The rows that scrolling painted rows `first..=last` by `distance` opens.
fn exposed(first: usize, last: usize, distance: isize) -> std::ops::Range<usize> {
    let n = distance.unsigned_abs();
    if distance > 0 {
        last + 1..last + 1 + n
    } else {
        first - n..first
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
