//! Rendering: one pass over each changed row of the painted frame against
//! the terminal the canvas knows.
//!
//! The pass only decides; every write is an operation of the
//! [`Term`](super::term::Term), which keeps the model of what the terminal
//! shows in step with the bytes.

use std::ops::Range;

mod copy;
mod damage;
mod diff;
pub(super) mod fill;
mod path;
pub(super) mod restyle;
pub(super) mod routes;
pub(super) mod rows;
mod scroll;
mod shift;
pub(super) mod slide;
pub(super) mod tabs;
mod tally;
pub(super) mod votes;

pub(crate) use routes::Goal;
pub(crate) use scroll::Scrolls;

use super::canvas::{Span, View};
use super::lanes::ones;
use super::renderer::{Renderer, Scratch};
use super::term::{Cursor, Edit, EditOp, MIN_REPEAT, Out, Stroke, Term, Text};
use super::{Glyph, Pen};
use crate::ansi::screen::{Ech, Rep};
use crate::renderer::Optimizations;
use diff::{Cell, MOVE};

use rows::erase_rest;

/// The fewest blanks a run stops for, to weigh erasing them: `EL` takes
/// three bytes, so fewer never pay.
pub(super) const MIN_ERASE: usize = 4;

/// The most cells a stretch of per-cell pens writes at once, which bounds
/// the space one write reserves for its pen changes.
const MAX_STRETCH: usize = 256;

/// What the next cells of a changed row become.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Run {
    /// Blanks, erased.
    Edit(EditOp),
    /// This many cells, drawn with the pen.
    Draw(usize, Pen, Text),
    /// This many cells whose pen changes at every one.
    Styled(usize),
    /// One glyph on its own: a cluster, a scalar no run takes, or a glyph
    /// the edge cuts.
    One,
}

/// What one render reads and drives: the painted frame, and the terminal.
pub(crate) struct Pass<'a> {
    pub next: &'a View<'a>,
    pub term: &'a mut Term,
    pub o: Out<'a>,
    pub damage: &'a mut [Span],
    pub scratch: &'a mut Scratch,
    /// Rows past a cluster the terminal may draw at another width flow.
    pub flow: bool,
}

impl Renderer {
    /// Draw the cells of `next` that differ from the image of what the
    /// terminal shows, all of them among those `damage` names. With
    /// `cleared`, the terminal was just cleared to blanks. The frame ends on
    /// the way to `goal`.
    pub(crate) fn encode_retained(
        &mut self,
        next: View<'_>,
        damage: &mut [Span],
        o: Out<'_>,
        cleared: bool,
        goal: Goal,
    ) {
        let (scrolls, flow, level) = (self.scrolls(), self.flows(), self.level());
        let width = self.term.w();
        let changed = (damage.iter().enumerate())
            .filter(|(_, span)| span.changed())
            .map(|(y, span)| y * width + usize::from(span.lo)..y * width + usize::from(span.hi));
        let next = View {
            pens: (self.projection).of(next.pens, changed, self.term.caps.profile),
            ..next
        };
        let mut pass = Pass {
            next: &next,
            term: &mut self.term,
            o,
            damage,
            scratch: &mut self.scratch,
            flow,
        };
        pass.run(level, scrolls, cleared, goal);
    }
}

impl Pass<'_> {
    #[inline(always)]
    pub(super) fn w(&self) -> usize {
        usize::from(self.term.width)
    }

    #[inline(always)]
    pub(super) fn h(&self) -> usize {
        usize::from(self.term.height)
    }

    fn run(&mut self, level: fearless_simd::Level, scrolls: Scrolls, cleared: bool, goal: Goal) {
        let changed = fearless_simd::dispatch!(level, s => self.refine(s));
        if changed == 0 {
            return;
        }
        self.scratch.facts.clear(self.h());
        if changed > 1 {
            if scrolls != Scrolls::None {
                self.scroll_moved_rows(changed, scrolls);
                self.scroll_panes(scrolls);
                self.slide_columns(scrolls);
            }
            self.erase_blank_bottom();
        }
        self.restyle_cells();
        let copies = changed > 1 && self.prepare_copies();
        if changed > 1 {
            self.fill_rectangles(copies);
        }
        // What is left to draw sets the tab stops. A frame drawn onto a
        // cleared screen tells little about the rows the frames after it
        // change.
        if !cleared {
            self.lay_tabs();
        }
        for y in 0..self.h() {
            if copies && self.damage[y].changed() {
                self.copy_rows(y);
            }
            let span = self.damage[y];
            if span.changed() {
                self.render_row(y, span);
                self.damage[y] = Span::CLEAN;
            }
            if copies {
                self.note_drawn(y);
            }
        }
        self.flush(goal);
        self.keep_hashes();
    }

    /// Turn conservative damage into verified damage in place. Record
    /// the first differing column so sparse updates never scan that
    /// prefix twice. A scroll replaces just the spans it invalidates.
    #[inline(always)]
    fn refine<S: fearless_simd::Simd>(&mut self, s: S) -> usize {
        let w = self.w();
        let shown = &self.term.shown;
        let mut changed = 0;
        for (y, span) in self.damage.iter_mut().enumerate() {
            if !span.changed() {
                continue;
            }
            let range = y * w + usize::from(span.lo)..y * w + usize::from(span.hi);
            let skip = super::lanes::first(
                s,
                self.next.glyph_words(range.clone()),
                shown.glyph_words(range.clone()),
                self.next.pen_words(range.clone()),
                shown.pen_words(range),
            );
            span.lo += skip as u16;
            if span.changed() {
                changed += 1;
            } else {
                *span = Span::CLEAN;
            }
        }
        changed
    }

    /// Erase the rows at the bottom that became blanks of one erasable look
    /// with one `ED`, when more than one of them changed, rather than an
    /// `EL` per row. A frame cleared to blank costs a move and three bytes.
    fn erase_blank_bottom(&mut self) {
        let (w, h) = (self.w(), self.h());
        let Some(blank) = self.blank_row(h - 1).filter(|&b| self.term.erasable(b)) else {
            return;
        };
        // The erase reaches every row below; each must be the canvas's.
        let below = (0..h)
            .rev()
            .take_while(|&y| self.blank_row(y) == Some(blank) && self.owned(y * w..(y + 1) * w));
        let top = h - below.count();
        let changed = self.damage[top..].iter().filter(|s| s.changed()).count();
        if changed > 1 {
            self.term.erase_below(&mut self.o, top as u16, blank);
            self.damage[top..].fill(Span::CLEAN);
        }
    }

    fn render_row(&mut self, y: usize, span: Span) {
        let w = self.w();
        // Widen the span to whole glyphs of both frames: a glyph is drawn,
        // and overdrawn, from its first column.
        let mut lo = usize::from(span.lo);
        while lo > 0 && self.straddles(y, lo) {
            lo -= 1;
        }
        let mut hi = usize::from(span.hi).min(w);
        while hi < w && self.straddles(y, hi) {
            hi += 1;
        }
        // The first change, where a shift would act and drawing starts.
        let first = self.next_visible(y, lo, hi, &(0..0));
        if first >= hi {
            return;
        }
        match self.flow_from(y, first, hi) {
            Some(from) => {
                if first < from {
                    self.diff_row(y, lo, first, from, false);
                }
                self.repaint_tail(y, from);
            }
            None => self.diff_row(y, lo, first, hi, true),
        }
    }

    /// The first column of row `y` in `from..hi`, or `hi`, whose change
    /// shows, skipping the columns `clean`, known to match, and taking in
    /// the changes that do not show on the way.
    #[inline]
    fn next_visible(&mut self, y: usize, from: usize, hi: usize, clean: &Range<usize>) -> usize {
        let mut x = from;
        loop {
            let next = |from: usize, to: usize| {
                let (from, to) = (from.min(hi), to.min(hi));
                from + self.over(y, y, from..to).first_change()
            };
            if x < clean.start {
                x = next(x, clean.start);
            }
            if x >= clean.start {
                x = next(x.max(clean.end), hi);
            }
            if x >= hi || !self.absorb(y * self.w() + x) {
                return x;
            }
            x += 1;
        }
    }

    /// Take in a change to cell `i` that nothing shows: the pen of a
    /// continuation whose glyph stands, which draws with its owner's pen,
    /// or as its owner's blank when the owner is cut by the edge.
    #[inline]
    fn absorb(&mut self, i: usize) -> bool {
        let glyph = self.next.glyphs[i];
        let invisible = glyph.is_continuation() && self.term.shown.glyphs[i] == glyph;
        if invisible {
            self.term.shown.set_pen(i, self.next.pens[i]);
        }
        invisible
    }

    /// Where row `y` stops being the canvas's to lay out: the first column of
    /// the first cluster, painted or shown, that the terminal may draw at
    /// another width, when something at or after it changed.
    ///
    /// The terminal placed every column right of such a cluster where it
    /// drew the cluster, so none of them can be named while it stands, and
    /// the row is repainted from it. Changes all left of it keep the diff.
    fn flow_from(&self, y: usize, first: usize, hi: usize) -> Option<usize> {
        if !self.flow || !self.o.clusters.any_uncertain() {
            return None;
        }
        let row = y * self.w()..(y + 1) * self.w();
        let uncertain = |&glyph: &Glyph| self.o.clusters.uncertain(glyph);
        let (next, shown) = (&self.next.glyphs[row.clone()], &self.term.shown.glyphs[row]);
        let painted = next.iter().position(uncertain);
        // Both frames hold the same clusters left of the first change.
        let end = painted.unwrap_or(next.len());
        let from = first.min(end);
        let shown = shown[from..end].iter().position(uncertain);
        let at = shown.map(|at| from + at).or(painted)?;
        if at >= hi || self.over(y, y, at.max(first)..hi).same() {
            return None;
        }
        (0..=at).rev().find(|&x| !next[x].is_continuation())
    }

    /// Repaint row `y` from column `from` and let the terminal lay it out.
    ///
    /// The row is erased first where the renderer may: drawn narrower than
    /// measured, the row would otherwise keep what stood past its new end.
    fn repaint_tail(&mut self, y: usize, from: usize) {
        self.flush(Goal::ANYWHERE);
        let (row, w) = (y * self.w(), self.w());
        let (end, blank) = if !self.owned(row + from..row + w) {
            (w, None)
        } else if let Some((start, pen)) = self.blank_tail(y) {
            (start.max(from), Some(pen))
        } else {
            (w, Some(Pen::DEFAULT))
        };
        self.term
            .flow(&mut self.o, self.next, y as u16, from..end, blank);
    }

    /// Draw what changed in columns `first..hi` of row `y`, the first of
    /// which differs, and nothing left of `lo`. With `shift`, the rest of
    /// the row may move with ICH or DCH.
    fn diff_row(&mut self, y: usize, lo: usize, first: usize, mut hi: usize, shift: bool) {
        // Columns known to match, which the search for changes skips.
        let mut clean = 0..0;
        if shift && let Some(lined_up) = self.shift_row(y, first, hi) {
            // The shift moved everything right of its column.
            (hi, clean) = (self.w(), lined_up);
        }
        let tail = self.blank_tail(y);
        let mut x = self.next_visible(y, first, hi, &clean);
        while x < hi {
            while x > lo && self.straddles(y, x) {
                x -= 1;
            }
            // A changed continuation can require repainting its owner.
            if self.over(y, y, x..x + 1).same() {
                x = self.draw_one(y, x);
            }
            if x < hi {
                let end = x + self.over(y, y, x..hi).first_settled();
                x = self.draw_changed(y, x, end, hi, tail);
            }
            if x < hi {
                x = self.next_visible(y, x, hi, &clean);
            }
        }
    }

    /// Scheduling preserves the exit pen, which subsequent operations
    /// can use even before the queued strokes are drawn.
    #[inline]
    fn wire(&self) -> Option<Pen> {
        self.scratch.batch.pen().or(self.term.pen)
    }

    /// Where the cursor stands once the queued strokes are drawn, column
    /// and row, when known.
    #[inline]
    fn exit(&self) -> Option<(u16, u16)> {
        let queued = self.scratch.batch.exit();
        queued.or(self.term.cursor).and_then(Cursor::cell)
    }

    #[inline]
    fn paint(&mut self, x: usize, y: usize, n: usize, pen: Pen, text: Text) {
        let stroke = Stroke {
            x: x as u16,
            y: y as u16,
            end: (x + n) as u16,
            pen,
            text,
        };
        self.scratch
            .batch
            .push(self.term, &mut self.o, self.next, stroke);
    }

    /// Write what is queued, before a structural edit or the frame's end.
    #[inline]
    pub(super) fn flush(&mut self, goal: Goal) {
        (self.scratch.batch).flush(self.term, &mut self.o, self.next, goal);
    }

    /// Queue `edit` with the outstanding writes.
    #[inline]
    pub(super) fn edit(&mut self, x: usize, y: usize, op: EditOp) {
        let (x, y) = (x as u16, y as u16);
        let edit = Edit { x, y, op };
        self.scratch
            .batch
            .edit(self.term, &mut self.o, self.next, edit);
    }

    /// Draw the changed columns `x..end`, every one of which differs but
    /// for continuations of changed glyphs, and return the column after the
    /// last one drawn, which an erase may carry past `end` up to `hi`.
    fn draw_changed(
        &mut self,
        y: usize,
        mut x: usize,
        end: usize,
        hi: usize,
        tail: Option<(usize, Pen)>,
    ) -> usize {
        while x < end {
            x = match self.classify(y, x, end, hi, tail) {
                Run::Edit(op) => {
                    self.edit(x, y, op);
                    match op {
                        EditOp::Erase { n, .. } => x + usize::from(n),
                        _ => self.w(),
                    }
                }
                Run::Draw(n, pen, text) => {
                    self.paint(x, y, n, pen, text);
                    x + n
                }
                Run::Styled(n) => {
                    self.paint_styled(x, y, n);
                    x + n
                }
                Run::One => self.draw_one(y, x),
            };
        }
        x
    }

    /// What the changed stretch at column `x` of row `y` becomes, short of
    /// `end`, with the row's trailing blanks from `tail` and changes up to
    /// `hi`.
    #[inline]
    fn classify(
        &self,
        y: usize,
        x: usize,
        end: usize,
        hi: usize,
        tail: Option<(usize, Pen)>,
    ) -> Run {
        // A run stops where erasing the rest of the row may start.
        let stop = match tail {
            Some((from, blank)) if x >= from => {
                if self.erase_rest_pays(y, from, x, hi) {
                    // Any column from where the blank tail starts erases
                    // the same; the cursor may stand on one already.
                    let from = from as u16;
                    return Run::Edit(EditOp::EraseRest { from, blank });
                }
                end
            }
            Some((from, _)) => end.min(from),
            None => end,
        };
        if let Some(erase) = self.erase_blanks(y, x, hi) {
            return Run::Edit(erase);
        }
        let row = y * self.w();
        let (i, stop) = (row + x, row + stop);
        if let Some(n) = self.styled_stretch(i, stop) {
            Run::Styled(n)
        } else if self.next.glyphs[i].is_ascii() {
            let (n, pen) = self.ascii_run(i, stop);
            Run::Draw(self.blank_break(y, x, n), pen, Text::Ascii)
        } else if let Some((n, text)) = self.glyph_run(i, stop) {
            Run::Draw(n, self.next.pens[i], text)
        } else {
            Run::One
        }
    }

    /// An erase in place of the blanks of one erasable look from column `x`
    /// of row `y`, if it writes less than drawing what changed among them.
    ///
    /// The blanks stop short of splitting a wide glyph the terminal shows.
    /// Erasing leaves the cursor before them, so what follows them pays a
    /// move past them; drawing pays only for the blanks that changed, or a
    /// blank and a repeat of it.
    fn erase_blanks(&self, y: usize, x: usize, hi: usize) -> Option<EditOp> {
        let (w, caps) = (self.w(), self.term.caps);
        let row = self.row(y);
        let Cell(glyph, blank) = row.next.cell(x);
        if glyph != Glyph::SPACE || !caps.has(Optimizations::ECH) || !self.term.erasable(blank) {
            return None;
        }
        let mut n = row.next.get(x..hi).leading(Cell::blank(blank));
        while n > 0 && x + n < w && row.shown.cell(x + n).0.is_continuation() {
            n -= 1;
        }
        // Drawing takes at most a byte a blank, so only blanks that
        // outnumber the bytes of their erase are worth pricing.
        let mut erase = Ech::new(n as u16)?.encoded_len();
        if n <= erase {
            return None;
        }
        if x + n < hi {
            let past = (x + n) as u16;
            erase += caps.moves.horizontal(x as u16, past, self.term.width).0;
        }
        let mut draw = row.get(x..x + n).cost_within(erase);
        if caps.has(Optimizations::REP) && n >= MIN_REPEAT && x + n < w {
            draw = draw.min(1 + Rep::new(n as u16 - 1).map_or(0, Rep::encoded_len));
        }
        let from = y * w + x;
        (erase < draw && self.owned(from..from + n)).then_some(EditOp::Erase { n: n as u16, blank })
    }

    /// How many cells from `i`, short of `end`, hold two or more glyphs
    /// other than blanks, with their continuations, in the pen of the
    /// first, and whether clusters are among them: a run one move and one
    /// pen change draw. A cluster joins only where the terminal is sure to
    /// draw it at the width the canvas measured, so the run ends where the
    /// canvas says, whichever way rows past an uncertain one are drawn.
    #[inline]
    fn glyph_run(&self, i: usize, end: usize) -> Option<(usize, Text)> {
        let (glyphs, pens) = (&self.next.glyphs, &self.next.pens);
        let pen = pens[i];
        let (mut n, mut count, mut clusters) = (0, 0, false);
        while i + n < end {
            let glyph = glyphs[i + n];
            let width = usize::from(glyph.width());
            if width == 0
                || glyph == Glyph::SPACE
                || glyph == Glyph::UNKNOWN
                || self.term.flow && self.o.clusters.uncertain(glyph)
                || pens[i + n] != pen
                || i + n + width > end
                || !glyphs[i + n + 1..i + n + width]
                    .iter()
                    .all(|g| g.is_continuation())
            {
                break;
            }
            clusters |= glyph.cluster_index().is_some();
            n += width;
            count += 1;
        }
        let text = if clusters {
            Text::Glyphs
        } else {
            Text::Scalars
        };
        (count >= 2).then_some((n, text))
    }

    /// The length of the run of one-byte glyphs from cell `i`, short of
    /// `end`, that one pen draws, and that pen.
    ///
    /// The terminal's pen is kept while it draws the cells. Otherwise the
    /// run takes the pen of its first glyph that is not a blank, when the
    /// blanks before it have that pen's look.
    #[inline]
    fn ascii_run(&self, i: usize, end: usize) -> (usize, Pen) {
        let glyphs = &self.next.glyphs[i..end];
        let pens = &self.next.pens[i..end];
        let run = |pen: Pen| {
            let blank = pen.on_blank();
            let fits = |g: Glyph, p: Pen| {
                g.is_ascii() & ((p == pen) | ((g == Glyph::SPACE) & (p == blank)))
            };
            // One reduction per vector of cells. Inspect individual
            // cells only in the chunk containing the first mismatch.
            let mut n = 0;
            for (gs, ps) in glyphs
                .as_chunks::<8>()
                .0
                .iter()
                .zip(pens.as_chunks::<8>().0)
            {
                if !gs.iter().zip(ps).fold(true, |ok, (&g, &p)| ok & fits(g, p)) {
                    break;
                }
                n += 8;
            }
            n + glyphs[n..]
                .iter()
                .zip(&pens[n..])
                .take_while(|&(&g, &p)| fits(g, p))
                .count()
        };
        let (glyph, first) = (glyphs[0], pens[0]);
        if glyph != Glyph::SPACE {
            return (run(first), first);
        }
        let wire = self.wire();
        if let Some(pen) = wire.filter(|p| p.draws(glyph, first)) {
            return (run(pen), pen);
        }
        // Leading blanks take the pen of the glyph after them, if its look
        // is theirs.
        let blanks = glyphs
            .iter()
            .zip(pens)
            .take_while(|&(&g, &p)| g == Glyph::SPACE && p == first)
            .count();
        match glyphs.get(blanks) {
            Some(g) if g.is_ascii() && pens[blanks].on_blank() == first => {
                let pen = pens[blanks];
                (run(pen), pen)
            }
            _ => (blanks, wire.map_or(first, |p| p.toward_blank(first))),
        }
    }

    /// Where, among the `n` cells of a run from column `x` of row `y`, the
    /// first stretch of at least [`MIN_ERASE`] blanks of one erasable look
    /// begins after its first cell, or `n`. The run stops there, so the
    /// stretch is weighed for an erase rather than printed along with the
    /// run.
    ///
    /// Four set bits in a row of the mask of blanks mark a stretch, found
    /// with three shifts; masks overlap by three cells, so no stretch falls
    /// between two.
    #[inline]
    fn blank_break(&self, y: usize, x: usize, n: usize) -> usize {
        let cells = self.over(y, y, x..x + n).next;
        for at in (0..n).step_by(64 - (MIN_ERASE - 1)) {
            let blanks = cells.get(at..n.min(at + 64)).glyph_mask(Glyph::SPACE);
            let stretches = (1..MIN_ERASE).fold(blanks, |run, _| run & run >> 1);
            // A stretch starts after a cell that is not a blank, and never
            // at the start of the run.
            let before = at == 0 || cells.cell(at - 1).0 == Glyph::SPACE;
            for k in ones(stretches & !(blanks << 1 | u64::from(before))) {
                let stretch = cells.get(at + k..at + k + MIN_ERASE);
                let Cell(_, pen) = stretch.cell(0);
                if self.term.erasable(pen) && stretch.all(Cell::blank(pen)) {
                    return at + k;
                }
            }
        }
        n
    }

    /// When the first pen recurs, expose each cell to the scheduler.
    /// Otherwise leave the stretch as one operation (e.g. a gradient).
    fn paint_styled(&mut self, x: usize, y: usize, n: usize) {
        let i = y * self.w() + x;
        let pens = &self.next.pens[i..i + n];
        let mut wire = self
            .wire()
            .expect("styled stretches start with a known pen");
        if pens[1..].contains(&pens[0]) {
            for (k, &pen) in pens.iter().enumerate() {
                wire = wire.for_cell(self.next.glyphs[i + k], pen);
                self.paint(x + k, y, 1, wire, Text::Scalars);
            }
        } else {
            let first = wire.for_cell(self.next.glyphs[i], pens[0]);
            self.paint(x, y, n, first, Text::Styled);
        }
    }

    /// How many cells from `i`, short of `end`, are narrow scalars whose
    /// pen differs from the one before. A pair can still belong to the
    /// runs on either side, so only three or more count. All pens, the
    /// terminal's too, must fit in a word.
    ///
    /// A blank joins only when the cell after it neither continues its run,
    /// which an erase or a repeat may take whole, nor is a glyph whose pen
    /// has its look, which draws the two with one pen change.
    #[inline]
    fn styled_stretch(&self, i: usize, end: usize) -> Option<usize> {
        let (glyphs, pens) = (&self.next.glyphs, &self.next.pens);
        if i + 1 >= end || pens[i + 1] == pens[i] || !self.wire().is_some_and(|p| !p.in_table()) {
            return None;
        }
        let fits = |x: usize| {
            let glyph = glyphs[x];
            glyph.width() == 1
                && glyph.cluster_index().is_none()
                && !pens[x].in_table()
                && (glyph != Glyph::SPACE
                    || x + 1 >= end
                    || (pens[x + 1] != pens[x]
                        && (glyphs[x + 1] == Glyph::SPACE || pens[x + 1].on_blank() != pens[x])))
        };
        if !fits(i) {
            return None;
        }
        let mut n = 1;
        let stop = end.min(i + MAX_STRETCH);
        while i + n < stop && fits(i + n) && pens[i + n] != pens[i + n - 1] {
            n += 1;
        }
        (n >= 3).then_some(n)
    }

    /// Draw the glyph at column `x` and return the column after it.
    #[inline]
    fn draw_one(&mut self, y: usize, x: usize) -> usize {
        let i = y * self.w() + x;
        let (glyph, pen) = (self.next.glyphs[i], self.next.pens[i]);
        if glyph == Glyph::UNKNOWN {
            // Never painted: not the canvas's to draw.
            return x + 1;
        }
        if glyph.is_continuation() {
            // Its owner drew it; only a malformed row reaches one alone.
            self.term.shown.write(x, y, &[glyph], &[pen]);
            return x + 1;
        }
        let end = x + usize::from(glyph.width());
        if end > self.w() {
            self.paint(x, y, self.w() - x, pen.on_blank(), Text::Clipped);
            return self.w();
        }
        let text = glyph.cluster_index().map_or(Text::Scalars, Text::Cluster);
        self.paint(x, y, end - x, pen, text);
        end
    }

    /// Whether erasing the rest of the row from column `x`, or from the
    /// cursor where it stands in the blank tail that starts at `from`, costs
    /// less than drawing what still changes in `x..hi`: a blank a byte, a
    /// move between stretches, and crossing to `x` from such a cursor.
    fn erase_rest_pays(&self, y: usize, from: usize, x: usize, hi: usize) -> bool {
        let row = y * self.w();
        if !self.owned(row + x..row + self.w()) {
            return false;
        }
        let lead = match self.exit() {
            Some((cx, cy)) if usize::from(cy) == y && (from..x).contains(&usize::from(cx)) => {
                (x - usize::from(cx)).min(MOVE)
            }
            _ => 0,
        };
        let erase = erase_rest();
        let draw = lead + self.over(y, y, x..hi).cost_within(erase);
        // On a tie EL at column zero also puts us in position for a
        // bare LF when the row below starts with another change.
        let below = self.damage.get(y + 1);
        draw > erase || draw == erase && x == 0 && below.is_some_and(|s| s.changed() && s.lo == 0)
    }
}
