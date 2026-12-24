//! Sliding the columns of a block of rows sideways instead of repainting
//! them.
//!
//! An editor that scrolls sideways, a wide table, and a marquee move every
//! row of a block by the same number of columns. `ICH` and `DCH` would move
//! them a row at a time, with a cursor move between; a terminal with
//! horizontal scrolling moves them all with one `DECIC` or `DECDC`, which
//! insert and delete columns from the cursor's on every row of the scroll
//! region.
//!
//! Each changed row votes for the slides that land its first glyph on its
//! match. The best-voted slide is then priced row by row over the columns
//! from the first change on, and the stretch of rows it saves the most on
//! moves, if that pays for the sequence and the region around it. The row
//! pass draws what still differs.

use std::ops::Range;

use super::super::{Glyph, Pen};
use super::Pass;
use super::diff::{Cells, MOVE, cost_between, first_difference, last_difference};
use super::scroll::Scrolls;
use crate::ansi::screen::Dch;
use crate::renderer::Optimizations;

/// The widest slide tried.
const MAX_SLIDE: usize = 64;

/// The most slides one row votes for, nearest first, which keeps rows of
/// one repeated glyph from voting for every one.
const MAX_VOTES_PER_ROW: usize = 8;

/// The cells from a row's first glyph on that a slide has to line up to get
/// its vote: columns of digits line up by a couple of cells at a time all
/// over.
const LINED_UP: usize = 4;

/// The bytes of an erase to the end of the row, `CSI K`.
const ERASE: usize = 3;

/// About the bytes of a long run of one cell: a repeat or an erase, and the
/// move past what it erased.
const RUN: usize = 8;

/// The slides that line up the start of a changed row.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RowSlides {
    /// The row, and its first change.
    y: u16,
    first: u16,
    /// Bit `n - 1`: sliding left by `n` lines it up, or right.
    left: u64,
    right: u64,
}

/// Rows `rows` and columns `cols` that move by `by` columns, left for a
/// positive one, and the bytes that saves.
#[derive(Debug, Clone)]
struct Slide {
    rows: Range<usize>,
    cols: Range<usize>,
    by: isize,
    saved: isize,
}

impl Pass<'_> {
    /// Slide the columns of a block of rows that moved sideways together,
    /// when that saves bytes.
    pub(super) fn slide_columns(&mut self, scrolls: Scrolls) {
        // Columns past a cluster of uncertain width cannot be named, nor
        // the rows of a band.
        if !self.term.caps.has(Optimizations::HSCROLL)
            || (self.flow && self.o.clusters.any_uncertain())
            || self.term.band()
        {
            return;
        }
        let mut votes = std::mem::take(&mut self.scratch.slides);
        votes.clear();
        for y in (0..self.h()).filter(|&y| self.damage[y].changed()) {
            votes.extend(self.row_slides(y));
        }
        let repaired = scrolls == Scrolls::Repaired;
        if let Some(slide) = self.best_slide(&votes, repaired) {
            let Slide { rows, cols, by, .. } = slide;
            self.scratch.repaired |= repaired;
            self.flush();
            self.term.slide(&mut self.o, rows.clone(), cols.clone(), by);
            self.moved_under(rows, cols);
        }
        self.scratch.slides = votes;
    }

    /// The slides that land the first glyph of row `y` from its first
    /// change on its match, with the cells after it.
    ///
    /// As with a [shift](Self::shift_row), the glyph is the painted one for
    /// a slide left, which must bring it, and the shown one for a slide
    /// right, which carries it. Blanks line up with too much to tell.
    fn row_slides(&self, y: usize) -> Option<RowSlides> {
        let w = self.w();
        let row = y * w;
        let (next, shown) = (
            Cells::of(self.next, row..row + w),
            Cells::of(&self.term.shown, row..row + w),
        );
        let lo = usize::from(self.damage[y].lo);
        let first = first_difference(self.next, &self.term.shown, row + lo, row + w) - row;
        let lands = |from: Cells, to: Cells| {
            let blanks = from.get(first..w).glyph_mask(Glyph::SPACE.0);
            let x = first + (!blanks).trailing_zeros() as usize;
            if blanks == u64::MAX || x + LINED_UP >= w {
                return 0;
            }
            (0..LINED_UP).fold(u64::MAX, |lands, i| {
                let cell = (from.glyph(x + i), from.pen(x + i));
                lands & to.get(x + i + 1..w).matching(cell.0, cell.1)
            })
        };
        let (left, right) = (lands(next, shown), lands(shown, next));
        (left | right != 0).then_some(RowSlides {
            y: y as u16,
            first: first as u16,
            left,
            right,
        })
    }

    /// The slide that saves the most bytes, by the distance the rows vote
    /// for most.
    fn best_slide(&mut self, votes: &[RowSlides], repaired: bool) -> Option<Slide> {
        if votes.len() < 2 {
            return None;
        }
        // Counts for slides left and right, by distance.
        let mut counts = [[0u16; 2]; MAX_SLIDE + 1];
        for slides in votes {
            for (side, mut distances) in [slides.left, slides.right].into_iter().enumerate() {
                for _ in 0..MAX_VOTES_PER_ROW {
                    if distances == 0 {
                        break;
                    }
                    counts[distances.trailing_zeros() as usize + 1][side] += 1;
                    distances &= distances - 1;
                }
            }
        }
        // The most votes, and the shortest slide among equals.
        let (mut most, mut by) = (1, 0);
        for (n, sides) in counts.iter().enumerate() {
            for (side, &count) in sides.iter().enumerate() {
                if count > most {
                    most = count;
                    by = if side == 0 { n as isize } else { -(n as isize) };
                }
            }
        }
        if by == 0 {
            return None;
        }
        // The columns that move start at the first change on any row that
        // voted, and end at the edge or, inside margins, at their last.
        let w = self.w();
        let bit = 1u64 << (by.unsigned_abs() - 1);
        let voters = || {
            votes.iter().filter(move |slides| {
                let voted = if by > 0 { slides.left } else { slides.right };
                voted & bit != 0
            })
        };
        let (mut start, mut end) = (w, 0);
        for slides in voters() {
            let row = usize::from(slides.y) * w;
            start = start.min(usize::from(slides.first));
            end = end.max(last_difference(self.next, &self.term.shown, row, row + w) - row);
        }
        let margins = self.term.caps.has(Optimizations::SLRM) && end < w;
        if !margins {
            end = w;
        }
        if by.unsigned_abs() >= end - start {
            return None;
        }
        // The rows that voted are the ones to gain: when they would not pay
        // for the slide, no other row is looked at.
        let gains = voters()
            .filter_map(|slides| self.slide_gain(usize::from(slides.y), &(start..end), by, true));
        if gains.sum::<isize>() <= MOVE as isize {
            return None;
        }
        let full = self.slide_of(start..w, by, repaired);
        let pane = margins.then(|| self.slide_of(start..end, by, repaired));
        [full, pane.flatten()]
            .into_iter()
            .flatten()
            .max_by_key(|slide| slide.saved)
    }

    /// The rows whose columns `cols` are worth sliding `by`, if any: the
    /// stretch that saves the most, reaching past rows it leaves alone to
    /// an edge of the screen where it can, or every row, which needs no
    /// region.
    fn slide_of(&mut self, cols: Range<usize>, by: isize, repaired: bool) -> Option<Slide> {
        let h = self.h();
        let mut gains = std::mem::take(&mut self.scratch.slide_gains);
        gains.clear();
        gains.extend((0..h).map(|y| self.slide_gain(y, &cols, by, repaired)));
        let (mut best, mut most) = (0..0, 0);
        let (mut first, mut sum) = (0, 0);
        for (y, gain) in gains.iter().enumerate() {
            sum = match gain {
                Some(gain) if sum > 0 => sum + gain,
                Some(gain) => {
                    first = y;
                    *gain
                }
                None => 0,
            };
            if sum > most {
                (best, most) = (first..y + 1, sum);
            }
        }
        let whole = gains.iter().copied().sum::<Option<isize>>();
        let mut offer = None;
        // Rows short of the screen take a scroll region, which xterm takes
        // only of two rows or more.
        let regions = self.term.caps.has(Optimizations::CSR);
        if most > 0 {
            let free = |y: usize| gains[y] == Some(0);
            let above = (0..best.start).rev().take_while(|&y| free(y)).count();
            let below = (best.end..h).take_while(|&y| free(y)).count();
            if above == best.start {
                best.start = 0;
            }
            if best.end + below == h {
                best.end = h;
            }
            if best == (0..h) || regions && best.len() >= 2 {
                let saved = most - self.term.slide_cost(&best, &cols, by) as isize;
                offer = Some((saved, best));
            }
        }
        self.scratch.slide_gains = gains;
        if let Some(sum) = whole {
            let saved = sum - self.term.slide_cost(&(0..h), &cols, by) as isize;
            if offer.as_ref().is_none_or(|&(least, _)| saved > least) {
                offer = Some((saved, 0..h));
            }
        }
        offer
            .filter(|&(saved, _)| saved > 0)
            .map(|(saved, rows)| Slide {
                rows,
                cols,
                by,
                saved,
            })
    }

    /// The bytes that sliding columns `cols` of row `y` `by` saves on
    /// drawing the row, or `None` when the row must not slide.
    ///
    /// A slide moves nothing the canvas does not know, and splits no wide
    /// glyph. Unless the frame is presented at once, it also leaves no more to
    /// draw than there was, so nothing it moves has to be put back.
    fn slide_gain(
        &self,
        y: usize,
        cols: &Range<usize>,
        by: isize,
        repaired: bool,
    ) -> Option<isize> {
        let (w, n) = (self.w(), by.unsigned_abs());
        let row = y * w;
        let (next, shown) = (
            Cells::of(self.next, row..row + w),
            Cells::of(&self.term.shown, row..row + w),
        );
        let gap = if by > 0 { cols.start + n } else { cols.end - n };
        let splits = |x: usize| x < w && Glyph(shown.glyph(x)).is_continuation();
        if splits(cols.start)
            || splits(gap)
            || splits(cols.end)
            || !self.owned(row + cols.start..row + cols.end)
        {
            return None;
        }
        let before = if self.damage[y].changed() {
            let drawn = drawing(
                next.get(cols.clone()),
                shown.get(cols.clone()),
                cols.end == w,
            );
            // The row pass may shift the row on its own instead.
            let caps = self.term.caps;
            let shift = if by > 0 {
                Optimizations::DCH
            } else {
                Optimizations::ICH
            };
            let least = if caps.has(shift) && drawn > 0 {
                let sequence = Dch::new(n as u16).map_or(0, Dch::encoded_len);
                drawn.min(sequence + slid(next, shown, &(cols.start..w), by))
            } else {
                drawn
            };
            if least > 0 {
                reach(cols.start) + least
            } else {
                0
            }
        } else {
            0
        };
        let after = slid(next, shown, cols, by);
        let gain = before as isize - after as isize;
        (repaired || gain >= 0).then_some(gain)
    }
}

/// About the bytes drawing columns `cols` of a row takes once they have slid
/// `by`: what the slide does not line up, and the default blanks it opens.
fn slid(next: Cells, shown: Cells, cols: &Range<usize>, by: isize) -> usize {
    let n = by.unsigned_abs();
    let (kept, from, opened) = if by > 0 {
        let end = cols.end - n;
        (cols.start..end, cols.start + n..cols.end, end..cols.end)
    } else {
        let start = cols.start + n;
        (start..cols.end, cols.start..cols.end - n, cols.start..start)
    };
    let filled = next
        .get(opened.clone())
        .drawn_bytes(Glyph::SPACE.0, Pen::DEFAULT.0);
    let to_edge = cols.end == next.len() && (by < 0 || filled == 0);
    let drawn = drawing(next.get(kept), shown.get(from), to_edge);
    let mut bytes = filled + drawn;
    if filled > 0 {
        bytes += reach(opened.start);
    }
    if drawn > 0 {
        bytes += MOVE;
    }
    bytes
}

/// About the bytes drawing `next` over `shown` takes, without the move there.
/// A run of one cell takes no more than a sequence that repeats or erases
/// it, and a tail of default blanks that runs `to_edge`, no more than `CSI K`.
fn drawing(next: Cells, shown: Cells, to_edge: bool) -> usize {
    let cost = |range: Range<usize>| {
        cost_between(
            next.get(range.clone()),
            shown.get(range.clone()),
            MOVE,
            usize::MAX,
        )
    };
    let mut bytes = cost(0..next.len());
    if bytes <= ERASE {
        return bytes;
    }
    let mut x = 0;
    while let Some(run) = next.next_run(x) {
        x = run.end;
        let blank = next.holds(run.start, Glyph::SPACE.0, Pen::DEFAULT.0);
        let most = if to_edge && blank && x == next.len() {
            ERASE
        } else {
            RUN
        };
        bytes -= cost(run).saturating_sub(most);
    }
    bytes
}

/// About the bytes of the move to the first change of a row, at column `x`:
/// `CR LF` from the row above, where the row starts.
fn reach(x: usize) -> usize {
    if x == 0 { 2 } else { MOVE }
}
