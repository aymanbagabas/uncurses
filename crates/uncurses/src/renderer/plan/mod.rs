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
mod scroll;
mod shift;
pub(super) mod slide;
mod tabs;

pub(crate) use scroll::Scrolls;

use super::canvas::{Canvas, Span, View};
use super::renderer::{Renderer, Scratch};
use super::term::{Cursor, MIN_REPEAT, Out, Stroke, Term, Text};
use super::{Glyph, Pen};
use crate::ansi::screen::{Ech, Rep};
use crate::renderer::Optimizations;
use crate::renderer::{Plane, RowDamage};
use diff::{Cells, MOVE, change_cost, first_difference, first_settled};

/// The fewest blanks a run stops for, to weigh erasing them: `EL` takes
/// three bytes, so fewer never pay.
pub(super) const MIN_ERASE: usize = 4;

/// The most cells a stretch of per-cell pens writes at once, which bounds
/// the space one write reserves for its pen changes.
const MAX_STRETCH: usize = 256;

/// What the next stretch of a changed row becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Run {
    /// An erase to the end of the row, leaving blanks that look like the
    /// pen, from here or from any column back to where the row's blank tail
    /// starts.
    EraseRest(usize, Pen),
    /// An erase in place of this many blanks, which look like the pen.
    Erase(usize, Pen),
    /// This many cells whose pen changes at every one.
    Styled(usize),
    /// This many one-byte glyphs drawn with the pen.
    Ascii(usize, Pen),
    /// This many scalar glyphs, with their continuations, in the pen.
    Scalars(usize, Pen),
    /// This many glyphs, clusters among them, with their continuations,
    /// in the pen.
    Glyphs(usize, Pen),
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
    /// Draw what changed in `canvas` against the image of what the terminal
    /// shows. With `cleared`, the terminal was just cleared to blanks.
    pub(crate) fn encode_retained<G, P, D>(
        &mut self,
        canvas: &mut Canvas<G, P, D>,
        out: &mut Vec<u8>,
        cleared: bool,
    ) where
        G: Plane<Glyph>,
        P: Plane<Pen>,
        D: Plane<RowDamage>,
    {
        let (scrolls, flow, level) = (self.scrolls(), self.flows(), self.level());
        let width = usize::from(canvas.width);
        let damage = canvas
            .damage
            .iter()
            .enumerate()
            .filter(|(_, span)| span.changed())
            .map(|(y, span)| y * width + usize::from(span.lo)..y * width + usize::from(span.hi));
        let mut next = canvas.planes.view();
        next.pens = self
            .projection
            .of(next.pens, damage, self.term.caps.profile);
        let mut pass = Pass {
            next: &next,
            term: &mut self.term,
            o: Out {
                bytes: out,
                pens: &canvas.atlas.pens,
                clusters: &canvas.atlas.clusters,
            },
            damage: &mut canvas.damage,
            scratch: &mut self.scratch,
            flow,
        };
        pass.run(level, scrolls, cleared);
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

    fn run(&mut self, level: fearless_simd::Level, scrolls: Scrolls, cleared: bool) {
        let changed = fearless_simd::dispatch!(level, s => self.refine(s));
        if changed == 0 {
            return;
        }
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
        for y in 0..self.term.height {
            let mut span = std::mem::replace(&mut self.damage[usize::from(y)], Span::CLEAN);
            if span.changed() && copies {
                match self.copy_rows(usize::from(y), span) {
                    Some(left) if !left.changed() => continue,
                    Some(left) => span = left,
                    None => {}
                }
            }
            if span.changed() {
                self.render_row(y, span);
                if copies {
                    self.copied_or_drawn(usize::from(y));
                }
            }
        }
        self.flush();
        self.keep_row_hashes();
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

    /// The look of painted row `y` when it is blanks of one look.
    pub(super) fn blank_row(&self, y: usize) -> Option<Pen> {
        let w = self.w();
        let pen = *self.next.pens.get(y * w)?;
        let row = Cells::of(self.next, y * w..(y + 1) * w);
        row.all_are(Glyph::SPACE.0, pen.0).then_some(pen)
    }

    /// Erase the rows at the bottom that became blanks of one erasable look
    /// with one `ED`, when more than one of them changed, rather than an
    /// `EL` per row. A frame cleared to blank costs a move and three bytes.
    fn erase_blank_bottom(&mut self) {
        let (w, h) = (self.w(), self.h());
        if w == 0 {
            return;
        }
        let Some(blank) = self.blank_row(h - 1).filter(|&b| self.term.erasable(b)) else {
            return;
        };
        let (mut top, mut changed) = (h, 0);
        // The erase reaches every row below; each must be the canvas's.
        while top > 0
            && self.blank_row(top - 1) == Some(blank)
            && self.owned((top - 1) * w..top * w)
        {
            top -= 1;
            changed += usize::from(self.damage[top].changed());
        }
        if changed < 2 {
            return;
        }
        self.term.erase_below(&mut self.o, top as u16, blank);
        self.damage[top..].fill(Span::CLEAN);
    }

    /// Whether cell `x` of a row continues a wide glyph in either frame.
    #[inline(always)]
    fn straddles(&self, row: usize, x: usize) -> bool {
        self.next.glyphs[row + x].is_continuation()
            || self.term.shown.glyphs[row + x].is_continuation()
    }

    /// Which of `cells`, at most 64, differ between the frames, one bit
    /// each from the first, found with no branch.
    #[inline]
    pub(super) fn changed_bits(&self, cells: Range<usize>) -> u64 {
        let shown = &self.term.shown;
        let (glyphs, pens) = (
            &self.next.glyphs[cells.clone()],
            &self.next.pens[cells.clone()],
        );
        let (was, looked) = (&shown.glyphs[cells.clone()], &shown.pens[cells]);
        (0..glyphs.len()).fold(0, |bits, k| {
            bits | u64::from((glyphs[k] != was[k]) | (pens[k] != looked[k])) << k
        })
    }

    /// Whether cell `i` is the same in both frames.
    #[inline(always)]
    fn same(&self, i: usize) -> bool {
        self.next.glyphs[i] == self.term.shown.glyphs[i]
            && self.next.pens[i] == self.term.shown.pens[i]
    }

    fn render_row(&mut self, y: u16, span: Span) {
        let w = self.w();
        let row = usize::from(y) * w;
        // Widen the span to whole glyphs of both frames: a glyph is drawn,
        // and overdrawn, from its first column.
        let mut lo = usize::from(span.lo);
        while lo > 0 && self.straddles(row, lo) {
            lo -= 1;
        }
        let mut hi = usize::from(span.hi).min(w);
        while hi < w && self.straddles(row, hi) {
            hi += 1;
        }
        // The first change, where a shift would act and drawing starts.
        let first = self.first_visible(row, lo, hi);
        if first >= hi {
            return;
        }
        match self.flow_from(row, first, hi) {
            Some(from) => {
                if first < from {
                    self.diff_row(y, lo, first, from, false);
                }
                self.repaint_tail(y, from);
            }
            None => self.diff_row(y, lo, first, hi, true),
        }
    }

    /// The first column of row `row` in `from..hi` whose change shows,
    /// taking in the changes that do not on the way.
    fn first_visible(&mut self, row: usize, from: usize, hi: usize) -> usize {
        let mut x = from;
        loop {
            x = first_difference(self.next, &self.term.shown, row + x, row + hi) - row;
            if x >= hi || !self.absorb(row + x) {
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
            self.term.shown.pens[i] = self.next.pens[i];
        }
        invisible
    }

    /// Where row `row` stops being the canvas's to lay out: the first
    /// column of the first cluster, painted or shown, that the terminal may
    /// draw at another width, when something at or after it changed.
    ///
    /// The terminal placed every column right of such a cluster where it
    /// drew the cluster, so none of them can be named while it stands, and
    /// the row is repainted from it. Changes all left of it keep the diff.
    fn flow_from(&self, row: usize, first: usize, hi: usize) -> Option<usize> {
        if !self.flow || !self.o.clusters.any_uncertain() {
            return None;
        }
        let w = self.w();
        let clusters = self.o.clusters;
        let uncertain = |glyphs: &[Glyph]| {
            glyphs
                .iter()
                .position(|g| g.cluster_index().is_some_and(|i| clusters.uncertain(i)))
        };
        let painted = uncertain(&self.next.glyphs[row..row + w]);
        // Both frames hold the same clusters left of the first change.
        let end = painted.unwrap_or(w);
        let shown = uncertain(&self.term.shown.glyphs[row + first.min(end)..row + end])
            .map(|at| first.min(end) + at);
        let mut at = shown.or(painted)?;
        if at >= hi
            || first_difference(self.next, &self.term.shown, row + at.max(first), row + hi)
                == row + hi
        {
            return None;
        }
        while at > 0 && self.next.glyphs[row + at].is_continuation() {
            at -= 1;
        }
        Some(at)
    }

    /// Repaint row `y` from column `from` and let the terminal lay it out.
    ///
    /// The row is erased first where the renderer may: drawn narrower than
    /// measured, the row would otherwise keep what stood past its new end.
    fn repaint_tail(&mut self, y: u16, from: usize) {
        self.flush();
        let row = usize::from(y) * self.w();
        let (end, blank) = if !self.owned(row + from..row + self.w()) {
            (self.w(), None)
        } else if let Some((start, pen)) = self.blank_tail(row) {
            (start.max(from), Some(pen))
        } else {
            (self.w(), Some(Pen::DEFAULT))
        };
        self.term.flow(&mut self.o, self.next, y, from..end, blank);
    }

    /// Whether the renderer may erase or move cells `range`: it owns the
    /// screen, or the terminal shows what it drew there and the next frame
    /// paints them too, so no writer the canvas left them to loses one.
    #[inline]
    pub(super) fn owned(&self, range: Range<usize>) -> bool {
        self.term.known(range.clone())
            && (self.term.addressing != super::term::Addressing::Shared
                || !self.next.glyph_words(range).contains(&Glyph::UNKNOWN.0))
    }

    /// Draw what changed in columns `first..hi` of row `y`, the first of
    /// which differs, and nothing left of `lo`. With `shift`, the rest of
    /// the row may move with ICH or DCH.
    fn diff_row(&mut self, y: u16, lo: usize, first: usize, mut hi: usize, shift: bool) {
        let w = self.w();
        let row = usize::from(y) * w;
        // Columns known to match, which the search for changes skips.
        let mut clean = 0..0;
        if shift && let Some(lined_up) = self.shift_row(y, first, hi) {
            // The shift moved everything right of its column.
            (hi, clean) = (w, lined_up);
        }
        let tail = self.blank_tail(row);

        let mut x = first;
        loop {
            x = self.next_change(row, x, hi, &clean);
            if x >= hi {
                return;
            }
            if self.absorb(row + x) {
                x += 1;
                continue;
            }
            while x > lo && self.straddles(row, x) {
                x -= 1;
            }
            // A changed continuation can require repainting its owner.
            if self.same(row + x) {
                x = self.draw_one(row, x, y);
                if x >= hi {
                    return;
                }
            }
            let end = first_settled(self.next, &self.term.shown, row + x, row + hi) - row;
            x = self.draw_changed(row, x, end, hi, y, tail);
            if x >= hi {
                return;
            }
        }
    }

    /// The first column of row `row` from `x`, short of `hi`, where the
    /// frames differ, or `hi`, skipping the columns `clean`.
    #[inline]
    fn next_change(&self, row: usize, x: usize, hi: usize, clean: &Range<usize>) -> usize {
        let shown = &self.term.shown;
        if x < clean.start {
            let change =
                first_difference(self.next, shown, row + x, row + clean.start.min(hi)) - row;
            if change < clean.start {
                return change;
            }
        }
        first_difference(self.next, shown, row + x.max(clean.end).min(hi), row + hi) - row
    }

    /// Scheduling preserves the exit pen, which subsequent operations
    /// can use even before the queued strokes are drawn.
    #[inline]
    fn wire(&self) -> Option<Pen> {
        self.scratch.batch.last_pen().or(self.term.pen)
    }

    /// Where the cursor stands once the queued strokes are drawn, column
    /// and row, when known.
    #[inline]
    fn exit(&self) -> Option<(u16, u16)> {
        self.scratch.batch.last_exit().or(match self.term.cursor {
            Cursor::At { x, y } => Some((x, y)),
            _ => None,
        })
    }

    #[inline]
    fn paint(&mut self, x: usize, y: u16, n: usize, pen: Pen, text: Text) {
        let stroke = Stroke {
            x: x as u16,
            y,
            end: (x + n) as u16,
            pen,
            text,
        };
        self.scratch
            .batch
            .push(self.term, &mut self.o, self.next, stroke);
    }

    /// Commit outstanding writes before a structural edit or frame end.
    #[inline]
    pub(super) fn flush(&mut self) {
        self.scratch.batch.flush(self.term, &mut self.o, self.next);
    }

    /// Draw the changed columns `x..end`, every one of which differs but
    /// for continuations of changed glyphs, and return the column after the
    /// last one drawn, which an erase may carry past `end` up to `hi`.
    fn draw_changed(
        &mut self,
        row: usize,
        mut x: usize,
        end: usize,
        hi: usize,
        y: u16,
        tail: Option<(usize, Pen)>,
    ) -> usize {
        while x < end {
            x = match self.classify(row, x, end, hi, tail) {
                Run::EraseRest(from, blank) => {
                    self.flush();
                    // Any column from where the blank tail starts erases
                    // the same; the cursor may stand on one already.
                    let at = match self.term.cursor {
                        Cursor::At { x: c, y: cy }
                            if cy == y && (from..x).contains(&usize::from(c)) =>
                        {
                            usize::from(c)
                        }
                        _ => x,
                    };
                    self.term.erase_right(&mut self.o, at, y, blank);
                    return self.w();
                }
                Run::Erase(n, blank) => {
                    self.flush();
                    self.term.erase_chars(&mut self.o, x, y, n, blank);
                    x + n
                }
                Run::Styled(n) => {
                    self.paint_styled(x, y, row + x, n);
                    x + n
                }
                Run::Ascii(n, pen) => {
                    self.paint(x, y, n, pen, Text::Ascii);
                    x + n
                }
                Run::Scalars(n, pen) => {
                    self.paint(x, y, n, pen, Text::Scalars);
                    x + n
                }
                Run::Glyphs(n, pen) => {
                    self.paint(x, y, n, pen, Text::Glyphs);
                    x + n
                }
                Run::One => self.draw_one(row, x, y),
            };
        }
        x
    }

    /// What the changed stretch at column `x` of row `row` becomes, short of
    /// `end`, with the row's trailing blanks from `tail` and changes up to
    /// `hi`.
    #[inline]
    fn classify(
        &self,
        row: usize,
        x: usize,
        end: usize,
        hi: usize,
        tail: Option<(usize, Pen)>,
    ) -> Run {
        let i = row + x;
        if let Some((from, blank)) = tail
            && x >= from
            && self.erase_rest_pays(row, from, x, hi)
        {
            return Run::EraseRest(from, blank);
        }
        let glyph = self.next.glyphs[i];
        if let Some(n) = self.erasable_blanks(row, x, hi) {
            return Run::Erase(n, self.next.pens[i]);
        }
        // A run stops where erasing the rest of the row may start.
        let stop = match tail {
            Some((from, _)) if x < from => end.min(from),
            _ => end,
        };
        if let Some(n) = self.styled_stretch(i, row + stop) {
            return Run::Styled(n);
        }
        if glyph.is_ascii() {
            let (n, pen) = self.ascii_run(i, row + stop);
            return Run::Ascii(self.blank_break(i, n), pen);
        }
        match self.glyph_run(i, row + stop) {
            Some((n, false)) => Run::Scalars(n, self.next.pens[i]),
            Some((n, true)) => Run::Glyphs(n, self.next.pens[i]),
            None => Run::One,
        }
    }

    /// How many blanks of one erasable look from column `x` of row `row` an
    /// erase in place writes for less than drawing what changed among them,
    /// if any.
    ///
    /// The blanks stop short of splitting a wide glyph the terminal shows.
    /// Erasing leaves the cursor before them, so what follows them pays a
    /// move past them; drawing pays only for the blanks that changed, or a
    /// blank and a repeat of it.
    fn erasable_blanks(&self, row: usize, x: usize, hi: usize) -> Option<usize> {
        let (w, i) = (self.w(), row + x);
        let pen = self.next.pens[i];
        if self.next.glyphs[i] != Glyph::SPACE
            || !self.term.caps.has(Optimizations::ECH)
            || !self.term.erasable(pen)
        {
            return None;
        }
        let mut n = Cells::of(self.next, i..row + hi).leading(Glyph::SPACE.0, pen.0);
        while n > 0 && x + n < w && self.term.shown.glyphs[i + n].is_continuation() {
            n -= 1;
        }
        // Drawing takes at most a byte a blank, so only blanks that
        // outnumber the bytes of their erase are worth pricing.
        let ech = Ech::new(n as u16)?.encoded_len();
        if n <= ech {
            return None;
        }
        let follow = if x + n < hi {
            let moves = self.term.caps.moves;
            moves
                .horizontal(x as u16, (x + n) as u16, self.term.width)
                .0
        } else {
            0
        };
        let erase = ech + follow;
        let mut draw = change_cost(self.next, &self.term.shown, i..i + n, MOVE, erase);
        if self.term.caps.has(Optimizations::REP) && n >= MIN_REPEAT && x + n < w {
            draw = draw.min(1 + Rep::new(n as u16 - 1).map_or(0, Rep::encoded_len));
        }
        (erase < draw && self.owned(i..i + n)).then_some(n)
    }

    /// How many cells from `i`, short of `end`, hold two or more glyphs
    /// other than blanks, with their continuations, in the pen of the
    /// first, and whether clusters are among them: a run one move and one
    /// pen change draw. A cluster joins only where the terminal is sure to
    /// draw it at the width the canvas measured, so the run ends where the
    /// canvas says, whichever way rows past an uncertain one are drawn.
    #[inline]
    fn glyph_run(&self, i: usize, end: usize) -> Option<(usize, bool)> {
        let (glyphs, pens) = (&self.next.glyphs, &self.next.pens);
        let pen = pens[i];
        let (mut n, mut count, mut clusters) = (0, 0, false);
        while i + n < end {
            let glyph = glyphs[i + n];
            let width = usize::from(glyph.width());
            let cluster = glyph.cluster_index().filter(|_| glyph != Glyph::UNKNOWN);
            if width == 0
                || glyph == Glyph::SPACE
                || glyph == Glyph::UNKNOWN
                || cluster.is_some_and(|index| self.term.flow && self.o.clusters.uncertain(index))
                || pens[i + n] != pen
                || i + n + width > end
                || !glyphs[i + n + 1..i + n + width]
                    .iter()
                    .all(|g| g.is_continuation())
            {
                break;
            }
            clusters |= cluster.is_some();
            n += width;
            count += 1;
        }
        (count >= 2).then_some((n, clusters))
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

    /// Where, among cells `i + 1..i + n` of a run, the first stretch of at
    /// least [`MIN_ERASE`] blanks of one erasable look begins, or `n`. The
    /// run stops there, so the stretch is weighed for an erase rather than
    /// printed along with the run.
    ///
    /// Four set bits in a row of the mask of blanks mark a stretch, found
    /// with three shifts; masks overlap by three cells, so no stretch falls
    /// between two.
    #[inline]
    fn blank_break(&self, i: usize, n: usize) -> usize {
        let cells = Cells::of(self.next, i..i + n);
        let mut at = 0;
        while at < n {
            let len = (n - at).min(64);
            let blanks = cells.get(at..at + len).glyph_mask(Glyph::SPACE.0);
            let stretches = blanks & blanks >> 1 & blanks >> 2 & blanks >> 3;
            // A stretch starts after a cell that is not a blank, and never
            // at the start of the run.
            let before = at == 0 || self.next.glyphs[i + at - 1] == Glyph::SPACE;
            let mut starts = stretches & !(blanks << 1 | u64::from(before));
            while starts != 0 {
                let k = i + at + starts.trailing_zeros() as usize;
                let pen = self.next.pens[k];
                if self.next.pens[k..k + MIN_ERASE].iter().all(|&p| p == pen)
                    && self.term.erasable(pen)
                {
                    return k - i;
                }
                starts &= starts - 1;
            }
            if at + len == n {
                break;
            }
            at += len - (MIN_ERASE - 1);
        }
        n
    }

    /// When the first pen recurs, expose each cell to the scheduler.
    /// Otherwise leave the stretch as one operation (e.g. a gradient).
    fn paint_styled(&mut self, x: usize, y: u16, i: usize, n: usize) {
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
    fn draw_one(&mut self, row: usize, x: usize, y: u16) -> usize {
        let i = row + x;
        let glyph = self.next.glyphs[i];
        if glyph == Glyph::UNKNOWN {
            // Never painted: not the canvas's to draw.
            return x + 1;
        }
        if glyph.is_continuation() {
            // Its owner drew it; only a malformed row reaches one alone.
            self.term.shown.glyphs[i] = glyph;
            self.term.shown.pens[i] = self.next.pens[i];
            return x + 1;
        }
        let end = x + usize::from(glyph.width());
        if end > self.w() {
            let pen = self.next.pens[i].on_blank();
            self.paint(x, y, self.w() - x, pen, Text::Clipped);
            return self.w();
        }
        let pen = self.next.pens[i];
        let text = glyph.cluster_index().map_or(Text::Scalars, Text::Cluster);
        self.paint(x, y, end - x, pen, text);
        end
    }

    /// Whether erasing the rest of the row from column `x`, or from the
    /// cursor where it stands in the blank tail that starts at `from`, costs
    /// less than drawing what still changes in `x..hi`: a blank a byte, a
    /// move between stretches, and crossing to `x` from such a cursor.
    fn erase_rest_pays(&self, row: usize, from: usize, x: usize, hi: usize) -> bool {
        if !self.owned(row + x..row + self.w()) {
            return false;
        }
        let y = row / self.w();
        let lead = match self.exit() {
            Some((cx, cy)) if usize::from(cy) == y && (from..x).contains(&usize::from(cx)) => {
                (x - usize::from(cx)).min(MOVE)
            }
            _ => 0,
        };
        let cost = lead + change_cost(self.next, &self.term.shown, row + x..row + hi, MOVE, 3);
        // On a tie EL at column zero also puts us in position for a
        // bare LF when the row below starts with another change.
        cost > 3
            || (cost == 3
                && x == 0
                && self
                    .damage
                    .get(row / self.w() + 1)
                    .is_some_and(|span| span.changed() && span.lo == 0))
    }

    /// Where row `row`'s trailing run of blanks in one erasable look starts,
    /// with that look.
    pub(super) fn blank_tail(&self, row: usize) -> Option<(usize, Pen)> {
        let w = self.w();
        let last = row + w.checked_sub(1)?;
        let pen = self.next.pens[last];
        if self.next.glyphs[last] != Glyph::SPACE || !self.term.erasable(pen) {
            return None;
        }
        let blanks = Cells::of(self.next, row..row + w).trailing(Glyph::SPACE.0, pen.0);
        Some((w - blanks, pen))
    }
}
