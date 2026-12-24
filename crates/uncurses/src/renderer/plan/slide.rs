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

use super::Pass;
use super::diff::{Cell, Cells, MOVE, Pair};
use super::rows::erase_rest;
use super::scroll::Scrolls;
use super::votes::best_stretch;
use crate::ansi::screen::{Dch, Ich};
use crate::renderer::lanes::ones;
use crate::renderer::term::{Block, By, Moved, Shift, ShiftPlan, moved};
use crate::renderer::{Glyph, Optimizations};

/// The widest slide tried.
const MAX_SLIDE: usize = 64;

/// The most slides one row votes for, nearest first, which keeps rows of
/// one repeated glyph from voting for every one.
const MAX_VOTES_PER_ROW: usize = 8;

/// The cells from a row's first glyph on that a slide has to line up to get
/// its vote: columns of digits line up by a couple of cells at a time all
/// over.
const LINED_UP: usize = 4;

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

impl RowSlides {
    /// The slides that line it up, left for a positive distance, and
    /// nearest first on either side.
    fn distances(&self) -> impl Iterator<Item = isize> + use<> {
        let side = |lands| ones(lands).take(MAX_VOTES_PER_ROW).map(|k| k as isize + 1);
        side(self.left).chain(side(self.right).map(|n| -n))
    }

    /// Whether sliding `by` lines it up.
    fn lands(&self, by: isize) -> bool {
        let side = if by > 0 { self.left } else { self.right };
        side >> (by.unsigned_abs() - 1) & 1 == 1
    }
}

/// A slide, and the bytes it saves.
struct Slide {
    shift: Shift,
    plan: ShiftPlan,
    saved: usize,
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
            self.scratch.repaired |= repaired;
            self.shift(&slide.shift, slide.plan);
            self.look_again(slide.shift.block.rows);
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
        let (w, row) = (self.w(), self.row(y));
        let lo = usize::from(self.damage[y].lo);
        let first = lo + row.get(lo..w).first_change();
        let lands = |from: Cells, to: Cells| {
            let blanks = from.get(first..w).glyph_mask(Glyph::SPACE);
            let x = first + blanks.trailing_ones() as usize;
            if x + LINED_UP >= w {
                return 0;
            }
            let mut lands = u64::MAX;
            for x in x..x + LINED_UP {
                lands &= to.get(x + 1..w).matching(from.cell(x));
                if lands == 0 {
                    break;
                }
            }
            lands
        };
        let (left, right) = (lands(row.next, row.shown), lands(row.shown, row.next));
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
        let mut counts = [0u16; 2 * MAX_SLIDE + 1];
        for by in votes.iter().flat_map(RowSlides::distances) {
            counts[by.wrapping_add_unsigned(MAX_SLIDE) as usize] += 1;
        }
        // The most votes, and the shortest slide among equals, left first.
        let (_, by) = (1..=MAX_SLIDE as isize)
            .flat_map(|n| [n, -n])
            .map(|by| (counts[by.wrapping_add_unsigned(MAX_SLIDE) as usize], by))
            .reduce(|best, next| if next.0 > best.0 { next } else { best })
            .filter(|&(votes, _)| votes >= 2)?;
        // The columns that move start at the first change on any row that
        // voted, and end at the edge or, inside margins, at their last.
        let w = self.w();
        let voters = || votes.iter().filter(|slides| slides.lands(by));
        let (mut start, mut end) = (w, 0);
        for slides in voters() {
            start = start.min(usize::from(slides.first));
            end = end.max(self.row(usize::from(slides.y)).last_change());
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
        let mut priced = std::mem::take(&mut self.scratch.slide_priced);
        priced.clear();
        priced.extend(voters().map(|slides| {
            let y = usize::from(slides.y);
            (y, self.slide_gain(y, &(start..end), by))
        }));
        let pays = priced.iter().filter_map(|&(_, gain)| gain).sum::<isize>() > MOVE as isize;
        let full = pays.then(|| {
            let priced = if margins { &[] } else { &*priced };
            self.slide_of(start..w, by, repaired, priced)
        });
        let pane = (pays && margins).then(|| self.slide_of(start..end, by, repaired, &priced));
        self.scratch.slide_priced = priced;
        [full.flatten(), pane.flatten()]
            .into_iter()
            .flatten()
            .max_by_key(|slide| slide.saved)
    }

    /// The rows whose columns `cols` are worth sliding `by`, if any: the
    /// stretch that saves the most, reaching past rows it leaves alone to
    /// an edge of the screen where it can, or every row, which needs no
    /// region. The rows `priced` already, from the top, are not looked at
    /// again.
    ///
    /// Unless the frame is presented at once, a row that would take more to
    /// draw than it did must not slide, so nothing that moves has to be put
    /// back.
    fn slide_of(
        &mut self,
        cols: Range<usize>,
        by: isize,
        repaired: bool,
        priced: &[(usize, Option<isize>)],
    ) -> Option<Slide> {
        let h = self.h();
        let mut gains = std::mem::take(&mut self.scratch.slide_gains);
        gains.clear();
        let mut priced = priced.iter().copied().peekable();
        gains.extend((0..h).map(|y| {
            let gain = match priced.next_if(|&(row, _)| row == y) {
                Some((_, gain)) => gain,
                None => self.slide_gain(y, &cols, by),
            };
            gain.filter(|&gain| repaired || gain >= 0)
        }));
        // The best rows, out to the edges of the screen where the rows
        // between lose nothing. Rows short of the screen take a scroll
        // region, which xterm takes only of two rows or more.
        let free = |y: usize| gains[y] == Some(0);
        let regions = self.term.caps.has(Optimizations::CSR);
        let stretch = best_stretch(gains.iter().copied())
            .map(|(Range { start, end }, gain)| {
                let start = if (0..start).all(free) { 0 } else { start };
                let end = if (end..h).all(free) { h } else { end };
                (start..end, gain)
            })
            .filter(|(rows, _)| *rows == (0..h) || regions && rows.len() >= 2);
        let whole = gains.iter().copied().sum::<Option<isize>>();
        let mut best: Option<Slide> = None;
        for (rows, gain) in stretch.into_iter().chain(whole.map(|gain| (0..h, gain))) {
            let shift = Shift {
                block: Block {
                    rows,
                    cols: cols.clone(),
                },
                by: By::Cols(by),
            };
            let least = best.as_ref().map_or(0, |slide| slide.saved);
            if let Some(plan) = self.term.plan_shift(&shift)
                && let Some(saved) = usize::try_from(gain)
                    .ok()
                    .and_then(|gain| gain.checked_sub(plan.cost))
                && saved > least
            {
                best = Some(Slide { shift, plan, saved });
            }
        }
        self.scratch.slide_gains = gains;
        best
    }

    /// The bytes that sliding columns `cols` of row `y` `by` saves on
    /// drawing the row, or `None` when the row must not slide.
    ///
    /// A slide moves nothing the canvas does not know, and splits no wide
    /// glyph.
    fn slide_gain(&self, y: usize, cols: &Range<usize>, by: isize) -> Option<isize> {
        let (w, row) = (self.w(), self.row(y));
        let Moved { from, .. } = moved(cols, by);
        // Where what stays starts and ends, and where the block does.
        let splits = |x: usize| x < w && row.shown.cell(x).0.is_continuation();
        let gap = if by > 0 { from.start } else { from.end };
        if [cols.start, gap, cols.end].into_iter().any(splits)
            || !self.owned(y * w + cols.start..y * w + cols.end)
        {
            return None;
        }
        let after = slid(row, cols, by);
        let mut before = 0;
        if self.damage[y].changed() {
            before = drawing(row.get(cols.clone()), cols.end == w);
        }
        if before > 0 {
            // The row pass may shift the row on its own instead.
            if let Some(shift) = self.row_shift(by) {
                let shifted = if cols.end == w {
                    after
                } else {
                    slid(row, &(cols.start..w), by)
                };
                before = before.min(shift + shifted);
            }
            before += reach(cols.start);
        }
        Some(before as isize - after as isize)
    }

    /// The bytes of the sequence that shifts the rest of one row `by`, where
    /// the terminal has it.
    fn row_shift(&self, by: isize) -> Option<usize> {
        let (caps, n) = (self.term.caps, by.unsigned_abs() as u16);
        if by > 0 {
            let dch = Dch::new(n).filter(|_| caps.has(Optimizations::DCH));
            dch.map(|dch| dch.encoded_len())
        } else {
            let ich = Ich::new(n).filter(|_| caps.has(Optimizations::ICH));
            ich.map(|ich| ich.encoded_len())
        }
    }
}

/// About the bytes drawing columns `cols` of a row takes once they have slid
/// `by`: what the slide does not line up, and the default blanks it opens.
fn slid(row: Pair, cols: &Range<usize>, by: isize) -> usize {
    let Moved { from, to, opened } = moved(cols, by);
    let filled = row.next.get(opened.clone()).drawn_bytes(Cell::BLANK);
    let kept = Pair {
        next: row.next.get(to),
        shown: row.shown.get(from),
    };
    let to_edge = cols.end == row.len() && (by < 0 || filled == 0);
    let drawn = drawing(kept, to_edge);
    let to_opened = if filled > 0 { reach(opened.start) } else { 0 };
    let to_kept = if drawn > 0 { MOVE } else { 0 };
    to_opened + filled + to_kept + drawn
}

/// About the bytes drawing `cells` takes, without the move there. A run of
/// one cell takes no more than a sequence that repeats or erases it, and a
/// tail of default blanks that runs `to_edge`, no more than `CSI K`.
fn drawing(cells: Pair, to_edge: bool) -> usize {
    let mut bytes = cells.cost();
    if bytes <= erase_rest() {
        return bytes;
    }
    let mut x = 0;
    while let Some(run) = cells.next.next_run(x) {
        x = run.end;
        let blank = cells.next.cell(run.start) == Cell::BLANK;
        let most = if to_edge && blank && x == cells.len() {
            erase_rest()
        } else {
            RUN
        };
        bytes -= cells.get(run).cost().saturating_sub(most);
    }
    bytes
}

/// About the bytes of the move to the first change of a row, at column `x`:
/// `CR LF` from the row above, where the row starts.
fn reach(x: usize) -> usize {
    if x == 0 { 2 } else { MOVE }
}
