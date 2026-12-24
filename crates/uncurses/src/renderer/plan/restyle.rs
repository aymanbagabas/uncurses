//! Changing how cells look without writing their text again.
//!
//! A selection that moves, a pane that gains the focus and a screen that
//! dims behind a popup change pens under glyphs that stand. Where the
//! terminal takes any rendition in `DECCARA`, such cells change in place:
//! one sequence names a region and the fields to set, and leaves the rest
//! of each cell, the cursor and the pen as they are. So text of many colors
//! goes into reverse video, or onto another background, at once.
//!
//! A terminal with a VT420's rectangles takes four renditions there: bold,
//! underline, blink and reverse video. Those go out the same way, each
//! region as a rectangle, and what a blank hides matters more: no color can
//! be named, so a blank goes into reverse video only where it is known to
//! hold the default foreground ([`Term::bare`]).
//!
//! [`Term::bare`]: crate::renderer::term::Term::bare
//!
//! A region may take in cells the change is wrong for, when drawing those
//! costs less than the change saves: a screen dims whole, and the popup
//! over it is drawn. Every region is priced by what the rows it touches
//! cost to draw before it and after it.

use std::ops::Range;

use super::Pass;
use super::copy::REPEAT;
use super::diff::{MOVE, first_difference, last_difference};
use crate::ansi::emit::{Encoded, Sink};
use crate::ansi::screen::Decsace;
use crate::color::Profile;
use crate::renderer::canvas::Span;
use crate::renderer::pen::Restyle;
use crate::renderer::term::{Region, Shape};
use crate::renderer::{Glyph, Optimizations, Pen};

/// The most distinct changes a region is searched for, and the most
/// stretches of a row: past that, no change serves enough of it.
const MAX_CHANGES: usize = 16;

/// Cells of a row next to each other that go from one look to another.
#[derive(Debug, Clone)]
struct Run {
    cols: Range<usize>,
    /// The first glyph; blanks and text are runs of their own.
    glyph: Glyph,
    /// Whether blanks here hold nothing they do not show.
    bare: bool,
    /// The pen the cells show, `None` where their glyphs change.
    shown: Option<Pen>,
    next: Pen,
    /// The change that takes them there, or `None` when no rendition can
    /// name it. Cells whose glyphs change want nothing of it.
    change: Option<Restyle>,
    /// About the bytes writing them takes, at most, and what drawing them
    /// for their look alone does.
    text: usize,
    cost: usize,
}

impl Run {
    /// Whether the cells are to draw.
    #[inline]
    fn drawn(&self) -> bool {
        self.shown != Some(self.next)
    }

    /// Whether the cells are to draw once `change` has reached those in
    /// `cols`.
    #[inline]
    fn drawn_after(&self, change: Restyle, cols: &Range<usize>) -> bool {
        let Some(shown) = self.shown else {
            return true;
        };
        let within = cols.start <= self.cols.start && self.cols.end <= cols.end;
        let without = cols.end <= self.cols.start || self.cols.end <= cols.start;
        !without && change.apply(self.glyph, shown, self.bare) != Some(self.next)
            || !within && shown != self.next
    }
}

/// What a row holds for restyling, as runs of cells.
#[derive(Debug, Clone, Default)]
pub(crate) struct Looks {
    /// The columns from the first cell that only changes its pen to the
    /// last, empty when none does.
    cols: Range<usize>,
    runs: Vec<Run>,
}

impl Looks {
    /// The runs with cells in `cols`, and `more` on either side.
    fn within(&self, cols: &Range<usize>, more: usize) -> &[Run] {
        let from = self.runs.partition_point(|run| run.cols.end <= cols.start);
        let to = self.runs.partition_point(|run| run.cols.start < cols.end);
        &self.runs[from.saturating_sub(more)..(to.max(from) + more).min(self.runs.len())]
    }

    /// The change that takes every cell of `cols` that keeps its glyph to
    /// its pen, or `None` where no rendition does, and about the bytes
    /// drawing those cells takes.
    fn change_of(&self, cols: &Range<usize>) -> Option<(Restyle, usize)> {
        self.within(cols, 0)
            .iter()
            .try_fold((Restyle::default(), 0), |(all, cost), run| {
                Some((all.and(run.change?), cost + run.cost))
            })
    }
}

/// The bytes drawing a row takes so far, those the cells since the last one
/// drawn hold, and the pen that one left.
#[derive(Clone, Copy)]
struct Tally {
    cost: usize,
    gap: usize,
    pen: Pen,
}

/// A region to change, and the bytes that saves.
struct Block {
    region: Region,
    change: Restyle,
    saved: usize,
}

impl Pass<'_> {
    /// Change in place the cells whose glyph stands under another pen,
    /// wherever that takes fewer bytes than drawing them again.
    ///
    /// A region's corners are the screen's, so a band is left alone.
    pub(super) fn restyle_cells(&mut self) {
        let caps = self.term.caps;
        let restyles = caps.has(Optimizations::RESTYLE) || caps.has(Optimizations::RECT);
        if !restyles || caps.profile == Profile::Disabled || self.term.band() {
            return;
        }
        let mut restyled = (0..self.h()).filter(|&y| !self.restyled(y).is_empty());
        let Some(top) = restyled.next() else {
            return;
        };
        let end = restyled.next_back().unwrap_or(top) + 1;
        let mut rows = std::mem::take(&mut self.scratch.restyled);
        rows.resize_with(self.h(), Looks::default);
        for (y, looks) in rows.iter_mut().enumerate().take(end).skip(top) {
            self.find_looks(y, looks);
        }
        // The terminal reads corners as text until told otherwise, and is
        // told so again before the frame ends.
        let (mut extent, mut found) = (Decsace::Stream, Vec::new());
        for y in top..end {
            while !rows[y].cols.is_empty()
                && let Some(block) = self.best_block(y, top, &rows[..end], extent)
            {
                let wanted = match self.shape(&block.region) {
                    Shape::Rectangle => Decsace::Rectangle,
                    Shape::Text => Decsace::Stream,
                    Shape::Either => extent,
                };
                if wanted != extent {
                    self.o.bytes.emit(wanted);
                    extent = wanted;
                }
                self.term
                    .restyle_region(&mut self.o, &block.region, block.change);
                for r in block.region.rows.clone() {
                    self.find_damage(r);
                    let cols = block.region.cols(r, self.w());
                    self.find_looks_again(r, &cols, &mut rows[r], &mut found);
                }
            }
        }
        if extent != Decsace::Stream {
            self.o.bytes.emit(Decsace::Stream);
        }
        self.scratch.restyled = rows;
    }

    /// Whether the terminal takes only the four renditions of a VT420.
    #[inline(always)]
    fn vt420(&self) -> bool {
        !self.term.caps.has(Optimizations::RESTYLE)
    }

    /// How the terminal has to take the corners of `region`. Run on as
    /// text, a VT420 passes over cells that were erased and never written.
    fn shape(&self, region: &Region) -> Shape {
        match region.shape(self.w()) {
            Shape::Either if self.vt420() => Shape::Rectangle,
            shape => shape,
        }
    }

    /// Set the damage of row `y` to the cells that differ, any of which a
    /// region may have changed.
    fn find_damage(&mut self, y: usize) {
        let (row, end) = (y * self.w(), (y + 1) * self.w());
        let shown = &self.term.shown;
        let lo = first_difference(self.next, shown, row, end);
        self.damage[y] = if lo < end {
            Span {
                lo: (lo - row) as u16,
                hi: (last_difference(self.next, shown, lo, end) - row) as u16,
            }
        } else {
            Span::CLEAN
        };
    }

    /// Whether cell `i` keeps its glyph and changes its pen, in a way the
    /// terminal may take in place.
    #[inline(always)]
    fn restyles(&self, i: usize) -> bool {
        let (glyph, next) = (self.next.glyphs[i], self.next.pens[i]);
        let shown = self.term.shown.pens[i];
        next != shown
            && self.term.shown.glyphs[i] == glyph
            && !glyph.is_continuation()
            && (!self.vt420() || next.differs_as_vt420(shown))
    }

    /// The changed columns of row `y`.
    fn changed_cols(&self, y: usize) -> Range<usize> {
        let span = self.damage[y];
        if span.changed() {
            usize::from(span.lo)..usize::from(span.hi).min(self.w())
        } else {
            0..0
        }
    }

    /// The columns of row `y` from the first cell that only changes its pen
    /// to the last, empty when none does.
    fn restyled(&self, y: usize) -> Range<usize> {
        let row = y * self.w();
        let mut cols = self.changed_cols(y);
        let Some(first) = cols.find(|&x| self.restyles(row + x)) else {
            return 0..0;
        };
        let last = cols.rfind(|&x| self.restyles(row + x)).unwrap_or(first);
        first..self.glyph_end(row, last + 1)
    }

    /// Find what row `y` holds for restyling.
    fn find_looks(&self, y: usize, looks: &mut Looks) {
        looks.cols = self.restyled(y);
        looks.runs.clear();
        self.find_runs(y, 0..self.w(), &mut looks.runs);
        self.price_runs(&mut looks.runs);
    }

    /// Find what row `y` holds once the cells in `cols` changed their look,
    /// with `found` to put runs in.
    fn find_looks_again(
        &self,
        y: usize,
        cols: &Range<usize>,
        looks: &mut Looks,
        found: &mut Vec<Run>,
    ) {
        let runs = &looks.runs;
        if runs.is_empty() {
            return self.find_looks(y, looks);
        }
        looks.cols = self.restyled(y);
        // The runs on either side may now go on into the cells.
        let from = runs.partition_point(|run| run.cols.end <= cols.start);
        let to = runs.partition_point(|run| run.cols.start < cols.end);
        let (from, to) = (from.saturating_sub(1), (to + 1).min(runs.len()));
        self.find_runs(y, runs[from].cols.start..runs[to - 1].cols.end, found);
        looks.runs.splice(from..to, found.drain(..));
        self.price_runs(&mut looks.runs);
    }

    /// Add the runs of `cols` of row `y` to `runs`, without their cost.
    fn find_runs(&self, y: usize, cols: Range<usize>, runs: &mut Vec<Run>) {
        let row = y * self.w();
        let shown = &self.term.shown;
        let rep = self.term.caps.has(Optimizations::REP);
        let vt420 = self.vt420();
        let (mut key, mut repeated) = (None, 0);
        for x in cols {
            let i = row + x;
            let (glyph, next) = (self.next.glyphs[i], self.next.pens[i]);
            if glyph.is_continuation() {
                continue;
            }
            let shown = (glyph == shown.glyphs[i]).then(|| shown.pens[i]);
            let (end, blank) = (self.glyph_end(row, x + 1), glyph == Glyph::SPACE);
            let mut len = self.glyph_len(glyph);
            // What a cell holds matters only for a blank it keeps.
            let bare = !blank || self.term.bare(i);
            let cell = (blank, shown, next, bare);
            if key.replace(cell) == Some(cell)
                && let Some(run) = runs.last_mut()
            {
                let repeats = blank || rep && glyph == self.next.glyphs[i - 1];
                repeated = if repeats { repeated + len } else { 0 };
                if repeated > REPEAT {
                    len = 0;
                }
                run.cols.end = end;
                run.text += len;
                continue;
            }
            repeated = 0;
            let change = match shown {
                Some(shown) => (!shown.in_table() && !next.in_table())
                    .then(|| Restyle::of(glyph, shown, next, bare, vt420))
                    .filter(|change| change.fits()),
                None => Some(Restyle::default()),
            };
            runs.push(Run {
                cols: x..end,
                glyph,
                bare,
                shown,
                next,
                change,
                text: len,
                cost: 0,
            });
        }
    }

    /// Set what drawing each of a row's `runs` for its look alone costs.
    fn price_runs(&self, runs: &mut [Run]) {
        let mut pen = Pen::DEFAULT;
        for run in runs {
            run.cost = 0;
            if run.shown.is_some() && run.drawn() {
                run.cost = MOVE + self.pen_cost(pen, run.next) + run.text;
                pen = run.next;
            }
        }
    }

    /// About the bytes drawing `runs` takes, as they are and once `change`
    /// has reached the cells in `cols`.
    fn runs_costs(&self, runs: &[Run], change: Restyle, cols: &Range<usize>) -> (usize, usize) {
        let start = Tally {
            cost: 0,
            gap: MOVE,
            pen: self.term.pen.unwrap_or_default(),
        };
        let (mut before, mut after) = (start, start);
        for run in runs {
            for (tally, drawn) in [
                (&mut before, run.drawn()),
                (&mut after, run.drawn_after(change, cols)),
            ] {
                if drawn {
                    self.tally_run(tally, run);
                } else {
                    tally.gap += run.text;
                }
            }
        }
        (before.cost, after.cost)
    }

    /// Add drawing `run` to `tally`.
    #[inline]
    fn tally_run(&self, tally: &mut Tally, run: &Run) {
        tally.cost += tally.gap.min(MOVE) + run.text;
        // A blank is drawn with any pen that looks like it there.
        let pen = tally.pen;
        if pen != run.next && !(run.glyph == Glyph::SPACE && pen.on_blank() == run.next) {
            tally.cost += self.pen_cost(pen, run.next);
            tally.pen = run.next;
        }
        tally.gap = 0;
    }

    /// The first column of row `row` from `x` that continues no glyph.
    fn glyph_end(&self, row: usize, mut x: usize) -> usize {
        while x < self.w() && self.straddles(row, x) {
            x += 1;
        }
        x
    }

    /// The region with cells of row `y` that saves the most, if one does.
    fn best_block(&self, y: usize, top: usize, rows: &[Looks], extent: Decsace) -> Option<Block> {
        let mut best = Best {
            block: None,
            rows,
            extent,
        };
        let own = rows[y].cols.clone();
        let group = y + rows[y..].iter().take_while(|r| !r.cols.is_empty()).count();
        // Every row that changes, and those that adjoin: as a rectangle,
        // as whole rows, and as text is selected.
        if y == top || rows[y - 1].cols.is_empty() {
            let last = rows.iter().rposition(|r| !r.cols.is_empty()).unwrap_or(y) + 1;
            for end in [group, last] {
                let cols = hull(&rows[y..end]);
                let changes = self.common_changes(&rows[y..end]);
                let regions = [
                    Region::rectangle(y..end, cols),
                    Region::rectangle(y..end, 0..self.w()),
                    Region::text(y..end, own.start..rows[end - 1].cols.end),
                ];
                for region in regions {
                    for (change, worth) in changes.iter().flatten() {
                        self.offer(region.clone(), *change, *worth, &mut best);
                    }
                }
                if group == last {
                    break;
                }
            }
        }
        let widths = [own.clone(), hull(&rows[y..group]), 0..self.w()];
        for (k, cols) in widths.iter().enumerate() {
            if !widths[k + 1..].contains(cols) {
                self.offer_rows(y, &rows[y..group], cols.clone(), &mut best);
            }
        }
        self.offer_runs(y, &rows[y..group], &mut best);
        best.block
    }

    /// The two changes that spare the most among the cells of `rows` that
    /// only change their pen, each with what else goes with it, and about
    /// the bytes drawing the cells it is right for takes.
    fn common_changes(&self, rows: &[Looks]) -> [Option<(Restyle, usize)>; 2] {
        let mut changes: Vec<(usize, Restyle)> = Vec::new();
        for run in rows.iter().flat_map(|row| &row.runs) {
            let Some(change) = run.change.filter(|change| change.changes()) else {
                continue;
            };
            if let Some((cost, all)) = changes.iter_mut().find(|(_, c)| c.alike(change)) {
                *cost += run.cost;
                *all = all.and(change);
            } else if changes.len() < MAX_CHANGES {
                changes.push((run.cost, change));
            } else {
                // More looks than a change or two could serve.
                return [None; 2];
            }
        }
        changes.sort_by_key(|&(worth, _)| std::cmp::Reverse(worth));
        let with_others = |first: usize| {
            let &(mut worth, mut all) = changes.get(first)?;
            for (k, &(more, change)) in changes.iter().enumerate() {
                let both = all.and(change);
                if k != first && both.fits() {
                    (all, worth) = (both, worth + more);
                }
            }
            Some((all, worth))
        };
        [with_others(0), with_others(1)]
    }

    /// Offer the first of `rows`, which start at row `top`, and the most of
    /// them, that one change of columns `cols` fits.
    fn offer_rows(&self, top: usize, rows: &[Looks], cols: Range<usize>, best: &mut Best<'_>) {
        let (mut all, mut cost, mut end) = (Restyle::default(), 0, 0);
        for (k, looks) in rows.iter().enumerate() {
            let Some((row, more)) = looks.change_of(&cols) else {
                break;
            };
            let both = all.and(row);
            if !both.fits() {
                break;
            }
            if !row.changes() {
                continue;
            }
            if end == 1 {
                // A second row fits: the first is offered alone as well.
                let region = Region::rectangle(top..top + 1, cols.clone());
                self.offer(region, all, cost, best);
            }
            (all, cost, end) = (both, cost + more, k + 1);
        }
        if end > 0 {
            let region = Region::rectangle(top..top + end, cols);
            self.offer(region, all, cost, best);
        }
    }

    /// Offer each stretch of the first of `rows` that one change fits,
    /// taking them from left to right, and the rows below it that go with
    /// it, as the side of a box does.
    fn offer_runs(&self, top: usize, rows: &[Looks], best: &mut Best<'_>) {
        let own = &rows[0].cols;
        let mut runs = rows[0].within(own, 0);
        for _ in 0..MAX_CHANGES {
            let Some(first) = runs.iter().position(|run| run.cost > 0) else {
                break;
            };
            runs = &runs[first..];
            let (mut all, mut taken, mut end) = (Restyle::default(), 0, 0);
            for run in runs {
                let Some(both) = run.change.map(|change| all.and(change)) else {
                    break;
                };
                if !both.fits() {
                    break;
                }
                (all, taken) = (both, taken + 1);
                if run.cost > 0 {
                    end = run.cols.end;
                }
            }
            let cols = runs[0].cols.start..end;
            if end > 0 && cols != *own {
                self.offer_rows(top, rows, cols, best);
            }
            runs = &runs[taken.max(1)..];
        }
    }

    /// Offer to change `region` with `change`, in the shorter of its forms,
    /// at what that spares the rows' drawing: at most about `worth`.
    fn offer(&self, region: Region, change: Restyle, worth: usize, best: &mut Best<'_>) {
        if !change.changes() {
            return;
        }
        let w = self.w();
        let mut bytes = self.term.restyle_of(&region, change).encoded_len();
        let mut change = change;
        if let Some(reset) = change.resetting() {
            let len = self.term.restyle_of(&region, reset).encoded_len();
            if len < bytes {
                (change, bytes) = (reset, len);
            }
        }
        match self.shape(&region) {
            // Into rectangles and, before the frame ends, out again. Out
            // early only moves that change sooner.
            Shape::Rectangle if best.extent == Decsace::Stream => {
                bytes += (Decsace::Rectangle, Decsace::Stream).encoded_len();
            }
            Shape::Text if self.vt420() => return,
            _ => {}
        }
        let least = bytes + best.block.as_ref().map_or(0, |b| b.saved);
        if worth <= least || !self.may_restyle(&region) {
            return;
        }
        let (mut before, mut after) = (0, 0);
        for y in region.rows.clone() {
            let cols = region.cols(y, w);
            // As far as the way between two drawn cells depends on them.
            let runs = best.rows[y].within(&cols, 2);
            let (was, is) = self.runs_costs(runs, change, &cols);
            (before, after) = (before + was, after + is);
            // The rows left spare no more than all of them would.
            if before + worth <= least + after {
                return;
            }
        }
        if before > least + after {
            best.block = Some(Block {
                region,
                change,
                saved: before - after - bytes,
            });
        }
    }

    /// Whether the terminal knows the cells of `region`: it cuts no glyph,
    /// holds no cell the canvas does not own, and no row the terminal may
    /// have laid out by other widths.
    fn may_restyle(&self, region: &Region) -> bool {
        let w = self.w();
        region.rows.clone().all(|y| {
            let (row, cols) = (y * w, region.cols(y, w));
            !self.straddles(row, cols.start)
                && (cols.end == w || !self.straddles(row, cols.end))
                && self.owned(row + cols.start..row + cols.end)
                && !self.flows_in(row)
        })
    }

    /// Whether row `row` holds a cluster the terminal may draw at another
    /// width, painted or shown, so its columns cannot be named.
    fn flows_in(&self, row: usize) -> bool {
        let clusters = self.o.clusters;
        self.flow
            && clusters.any_uncertain()
            && [self.next.glyphs, &self.term.shown.glyphs]
                .iter()
                .any(|glyphs| {
                    glyphs[row..row + self.w()]
                        .iter()
                        .any(|g| g.cluster_index().is_some_and(|i| clusters.uncertain(i)))
                })
    }
}

/// The best region so far.
struct Best<'a> {
    block: Option<Block>,
    /// What every row holds.
    rows: &'a [Looks],
    /// How the terminal reads corners as things stand.
    extent: Decsace,
}

/// The columns from the first of any of `rows` to the last.
fn hull(rows: &[Looks]) -> Range<usize> {
    rows.iter()
        .map(|r| r.cols.clone())
        .filter(|cols| !cols.is_empty())
        .reduce(|a, b| a.start.min(b.start)..a.end.max(b.end))
        .unwrap_or(0..0)
}
