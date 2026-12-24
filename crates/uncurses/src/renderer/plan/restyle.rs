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
//! hold the default foreground ([`Image::bare`]).
//!
//! [`Image::bare`]: crate::renderer::term::Image::bare
//!
//! A region may take in cells the change is wrong for, when drawing those
//! costs less than the change saves: a screen dims whole, and the popup
//! over it is drawn. Every region is priced by what the rows it touches
//! cost to draw before it and after it.

use std::ops::Range;

use super::Pass;
use super::diff::{Cell, Cells, Differences, MOVE, Pair};
use super::tally::Tally;
use crate::ansi::emit::{Encoded, Sink};
use crate::ansi::screen::Decsace;
use crate::color::Profile;
use crate::renderer::canvas::Span;
use crate::renderer::lanes::{below, ones};
use crate::renderer::pen::{Renditions, Restyle};
use crate::renderer::term::{Block, Region, Shape};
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
    /// About the bytes the runs before it hold.
    at: usize,
    /// What drawing the runs before it takes.
    before: Tally,
}

impl Run {
    /// Whether the cells are to draw.
    #[inline]
    fn drawn(&self) -> bool {
        self.shown != Some(self.next)
    }

    /// Whether some of the cells are to draw once `change` has reached those
    /// in `cols`, which takes in some.
    #[inline]
    fn drawn_after(&self, change: Restyle, cols: &Range<usize>) -> bool {
        let within = cols.start <= self.cols.start && self.cols.end <= cols.end;
        self.shown.is_none()
            || !self.change.is_some_and(|wanted| change.serves(wanted))
            || !within && self.drawn()
    }
}

/// What a row holds for restyling, as runs of cells.
#[derive(Debug, Clone, Default)]
pub(crate) struct Looks {
    /// The columns from the first cell that only changes its pen to the
    /// last, empty when none does.
    cols: Range<usize>,
    runs: Vec<Run>,
    /// What drawing all of them takes.
    whole: Tally,
}

impl Looks {
    /// The indices of the runs with cells in `cols`.
    fn span(&self, cols: &Range<usize>) -> Range<usize> {
        let from = self.runs.partition_point(|run| run.cols.end <= cols.start);
        let to = self.runs.partition_point(|run| run.cols.start < cols.end);
        from..to.max(from)
    }

    /// Part the run column `x` lies within in two there.
    fn split(&mut self, x: usize) {
        let k = self.runs.partition_point(|run| run.cols.end <= x);
        let Some(run) = self.runs.get_mut(k).filter(|run| run.cols.start < x) else {
            return;
        };
        let (cells, text) = (run.cols.len(), run.text);
        // A run of one glyph takes its bytes however few of it there are.
        let bytes = |n: usize| {
            if text < cells {
                text.min(n)
            } else {
                (text * n).div_ceil(cells)
            }
        };
        let mut rest = run.clone();
        rest.cols.start = x;
        run.cols.end = x;
        (run.text, rest.text) = (bytes(run.cols.len()), bytes(rest.cols.len()));
        self.runs.insert(k + 1, rest);
    }

    /// The runs with cells in `cols`.
    fn within(&self, cols: &Range<usize>) -> &[Run] {
        &self.runs[self.span(cols)]
    }

    /// The change that takes every cell of `cols` that keeps its glyph to
    /// its pen, or `None` where no rendition does, and about the bytes
    /// drawing those cells takes.
    fn change_of(&self, cols: &Range<usize>) -> Option<(Restyle, usize)> {
        self.within(cols)
            .iter()
            .try_fold((Restyle::default(), 0), |(all, cost), run| {
                Some((all.and(run.change?), cost + run.cost))
            })
    }
}

/// About the bytes drawing a row takes before a change and after it, but for
/// those it takes either way.
#[derive(Debug, Clone, Copy, Default)]
struct Costs {
    before: usize,
    after: usize,
    /// The [cost](Run::cost) of the runs it is right for.
    spared: usize,
}

/// A region to change, and the bytes that saves.
struct Offer {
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
        let mut restyled = (0..self.h()).filter(|&y| self.restyled(y));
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
        let mut extent = Decsace::Stream;
        for y in top..end {
            while !rows[y].cols.is_empty()
                && let Some(offer) = self.best_offer(y, top, &rows[..end], extent)
            {
                let wanted = match self.shape(&offer.region) {
                    Shape::Rectangle => Decsace::Rectangle,
                    Shape::Text => Decsace::Stream,
                    Shape::Either => extent,
                };
                if wanted != extent {
                    self.o.bytes.emit(wanted);
                    extent = wanted;
                }
                self.term
                    .restyle_region(&mut self.o, &offer.region, offer.change);
                for r in offer.region.rows.clone() {
                    let cols = offer.region.cols(r, self.w());
                    self.look_after(r, &cols, &mut rows[r]);
                }
            }
        }
        if extent != Decsace::Stream {
            self.o.bytes.emit(Decsace::Stream);
        }
        self.scratch.restyled = rows;
    }

    /// The renditions the terminal takes.
    #[inline(always)]
    fn renditions(&self) -> Renditions {
        if self.term.caps.has(Optimizations::RESTYLE) {
            Renditions::All
        } else {
            Renditions::Vt420
        }
    }

    /// Whether the terminal takes only the four renditions of a VT420.
    #[inline(always)]
    fn vt420(&self) -> bool {
        self.renditions() == Renditions::Vt420
    }

    /// How the terminal has to take the corners of `region`. Run on as
    /// text, a VT420 passes over cells that were erased and never written.
    fn shape(&self, region: &Region) -> Shape {
        match region.shape(self.w()) {
            Shape::Either if self.vt420() => Shape::Rectangle,
            shape => shape,
        }
    }

    /// Whether some cell of row `y` keeps its glyph and changes its pen, in
    /// a way the terminal may take in place.
    fn restyled(&self, y: usize) -> bool {
        let row = self.row(y);
        let cols = self.changed_cols(y);
        cols.clone().step_by(64).any(|from| {
            let word = row.get(from..cols.end.min(from + 64));
            let differs = word.differences();
            ones(differs.pens & !differs.glyphs).any(|x| {
                let (Cell(glyph, next), Cell(_, shown)) = (word.next.cell(x), word.shown.cell(x));
                !glyph.is_continuation() && (!self.vt420() || next.differs_as_vt420(shown))
            })
        })
    }

    /// Find what row `y` holds for restyling.
    fn find_looks(&self, y: usize, looks: &mut Looks) {
        looks.runs.clear();
        self.find_runs(y, 0..self.w(), &mut looks.runs);
        self.price_runs(looks);
    }

    /// Bring `looks` of row `y`, and its damage, up to date once the cells in
    /// `cols` changed their look.
    ///
    /// The cells of a run show the same after it as before, so the first
    /// stands for them all.
    fn look_after(&mut self, y: usize, cols: &Range<usize>, looks: &mut Looks) {
        looks.split(cols.start);
        looks.split(cols.end);
        let shown = &self.term.shown;
        let span = looks.span(cols);
        for run in &mut looks.runs[span] {
            let first = y * self.w() + run.cols.start;
            run.bare = run.glyph != Glyph::SPACE || shown.bare(first);
            run.shown = run.shown.and(shown.kept(first, run.glyph));
            run.change = self.change_of(run);
        }
        self.price_runs(looks);
        let mut drawn = looks.runs.iter().filter(|run| run.drawn());
        self.damage[y] = drawn.next().map_or(Span::CLEAN, |first| Span {
            lo: first.cols.start as u16,
            hi: drawn.next_back().unwrap_or(first).cols.end as u16,
        });
        self.scratch.facts.forget_price(y);
    }

    /// Add the runs of `cols` of row `y` to `runs`, without their cost.
    ///
    /// A run ends where a pen, or the kind of cell, differs from that of the
    /// cell before, so only the cells runs start at are looked at alone.
    fn find_runs(&self, y: usize, cols: Range<usize>, runs: &mut Vec<Run>) {
        let row = self.row(y);
        let rep = self.term.caps.has(Optimizations::REP);
        // The kinds of the cell before the word: kept, blank and bare.
        let mut last = [0; 3];
        for from in cols.clone().step_by(64) {
            let word = from..cols.end.min(from + 64);
            let len = word.len();
            let cells = row.get(word.clone());
            // Each cell beside the one before it, the first beside itself.
            let beside = |cells: Cells| {
                let at = usize::from(from > 0);
                let differs = Pair {
                    next: cells.get(word.start + 1 - at..word.end),
                    shown: cells.get(word.start - at..word.end - 1),
                };
                let by = 1 - at;
                let Differences { glyphs, pens } = differs.differences();
                Differences {
                    glyphs: glyphs << by,
                    pens: pens << by,
                }
            };
            let (wide, blank) = (cells.next.wide(), cells.next.glyph_mask(Glyph::SPACE));
            let kept = !cells.differences().glyphs;
            let bare = blank
                & self
                    .term
                    .shown
                    .bare_mask(y * self.w() + from..y * self.w() + word.end);
            let (next, shown) = (beside(row.next), beside(row.shown));
            let mut turns = next.pens | shown.pens & kept;
            for (kind, last) in [kept, blank, bare].into_iter().zip(&mut last) {
                turns |= kind ^ (kind << 1 | *last);
                *last = kind >> (len - 1) & 1;
            }
            let continued = if wide == 0 {
                0
            } else {
                cells.next.glyph_mask(Glyph::CONTINUATION)
            };
            let mut starts = (turns & !continued | 1) & below(len);
            // Of a glyph over and over, those a repeat or an erase writes.
            let same = !next.glyphs & !turns & if rep { u64::MAX } else { blank };
            let twice = same & same << 1;
            let often = twice & twice << 2 & twice << 4;
            let written = !(often & !wide | twice & wide);
            while starts != 0 {
                let x = starts.trailing_zeros() as usize;
                starts &= starts - 1;
                let end = if starts == 0 {
                    len
                } else {
                    starts.trailing_zeros() as usize
                };
                let stretch = below(end) & !below(x) & written;
                let ascii = (stretch & !wide).count_ones() as usize;
                let text = ones(stretch & wide)
                    .fold(ascii, |text, x| text + self.glyph_len(cells.next.cell(x).0));
                let Cell(glyph, next) = cells.next.cell(x);
                let run = Run {
                    cols: from + x..from + end,
                    glyph,
                    // What a cell holds matters only for a blank it keeps.
                    bare: (bare | !blank) >> x & 1 == 1,
                    shown: (kept >> x & 1 == 1).then(|| cells.shown.cell(x).1),
                    next,
                    change: None,
                    text,
                    cost: 0,
                    at: 0,
                    before: Tally::default(),
                };
                self.add_run(runs, run);
            }
        }
    }

    /// Add `run` to `runs`, or its cells to the last one when they look and
    /// change alike.
    fn add_run(&self, runs: &mut Vec<Run>, run: Run) {
        let looks = |run: &Run| (run.next, run.shown, run.bare, run.glyph == Glyph::SPACE);
        // A word may end within a glyph.
        let goes_on = |last: &Run| run.glyph.is_continuation() || looks(last) == looks(&run);
        match runs.last_mut() {
            Some(last) if goes_on(last) => {
                last.cols.end = run.cols.end;
                last.text += run.text;
            }
            _ => {
                let change = self.change_of(&run);
                runs.push(Run { change, ..run });
            }
        }
    }

    /// The change that takes the cells of `run` to the pen they are to show.
    fn change_of(&self, run: &Run) -> Option<Restyle> {
        let Some(shown) = run.shown else {
            return Some(Restyle::default());
        };
        (!shown.in_table() && !run.next.in_table())
            .then(|| Restyle::of(run.glyph, shown, run.next, run.bare, self.renditions()))
            .filter(|change| change.fits())
    }

    /// Set what drawing each run of a row takes, and which only change
    /// their pen.
    fn price_runs(&self, looks: &mut Looks) {
        let vt420 = self.vt420();
        let (mut tally, mut at) = (self.tally(), 0);
        looks.cols = 0..0;
        for run in &mut looks.runs {
            (run.before, run.cost, run.at) = (tally, 0, at);
            at += run.text;
            if !run.drawn() {
                continue;
            }
            self.draw_run(&mut tally, run);
            if let Some(shown) = run.shown {
                run.cost = MOVE + tally.since(&run.before);
                if !vt420 || run.next.differs_as_vt420(shown) {
                    if looks.cols.is_empty() {
                        looks.cols.start = run.cols.start;
                    }
                    looks.cols.end = run.cols.end;
                }
            }
        }
        looks.whole = tally;
    }

    /// Add drawing `run` to `tally`.
    #[inline]
    fn draw_run(&self, tally: &mut Tally, run: &Run) {
        self.draw(tally, Cell(run.glyph, run.next), run.at, run.text);
    }

    /// About the bytes drawing `looks` takes, as they are and once `change`
    /// has reached the cells in `cols`, but for those both take.
    fn costs(&self, looks: &Looks, change: Restyle, cols: &Range<usize>) -> Costs {
        let Range { start, end } = looks.span(cols);
        let (reached, rest) = looks.runs.split_at(end);
        let Some(from) = reached.get(start).map(|run| run.before) else {
            return Costs::default();
        };
        let (mut after, mut spared) = (from, 0);
        for run in &reached[start..] {
            if run.drawn_after(change, cols) {
                self.draw_run(&mut after, run);
            } else {
                spared += run.cost;
            }
        }
        // Both draw alike again once past the next run drawn.
        let mut rest = rest.iter().skip_while(|run| !run.drawn());
        if let Some(next) = rest.next() {
            self.draw_run(&mut after, next);
        }
        let before = rest.next().map_or(looks.whole, |run| run.before);
        Costs {
            before: before.since(&from),
            after: after.since(&from),
            spared,
        }
    }

    /// The region with cells of row `y` that saves the most, if one does.
    fn best_offer(&self, y: usize, top: usize, rows: &[Looks], extent: Decsace) -> Option<Offer> {
        let mut best = Best {
            offer: None,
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
        best.offer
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
        let mut runs = rows[0].within(own);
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
        let least = bytes + best.offer.as_ref().map_or(0, |b| b.saved);
        let (mut before, mut after, mut left) = (0, 0, worth);
        for y in region.rows.clone() {
            if before + left <= least + after {
                return;
            }
            let costs = self.costs(&best.rows[y], change, &region.cols(y, w));
            before += costs.before;
            after += costs.after;
            left = left.saturating_sub(costs.spared);
        }
        if before > least + after && self.may_restyle(&region) {
            best.offer = Some(Offer {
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
            let block = Block::row(y, region.cols(y, w));
            !self.cuts(&block) && self.owns(&block) && !self.flows_in(y)
        })
    }

    /// Whether row `y` holds a cluster the terminal may draw at another
    /// width, painted or shown, so its columns cannot be named.
    fn flows_in(&self, y: usize) -> bool {
        let clusters = self.o.clusters;
        let cells = y * self.w()..(y + 1) * self.w();
        self.flow
            && clusters.any_uncertain()
            && [self.next.glyphs, &self.term.shown.glyphs]
                .iter()
                .any(|glyphs| glyphs[cells.clone()].iter().any(|&g| clusters.uncertain(g)))
    }
}

/// The best region so far.
struct Best<'a> {
    offer: Option<Offer>,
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
