//! Rendering: one pass over each changed row of the painted frame against
//! the terminal the canvas knows.
//!
//! The pass only decides; every write is an operation of the
//! [`Term`](super::term::Term), which keeps the model of what the terminal
//! shows in step with the bytes.

mod damage;
mod diff;
mod scroll;

use super::canvas::{Canvas, Span, View};
use super::renderer::{Renderer, Scratch};
use super::term::{Out, Stroke, Term, Text};
use super::{Glyph, Pen};
use crate::renderer::{Plane, RowDamage};
use diff::{first_difference, first_unchanged};

/// What the next stretch of a changed row becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Run {
    /// This many one-byte glyphs drawn with the pen.
    Ascii(usize, Pen),
    /// One glyph on its own: a cluster, a scalar, or a glyph the edge cuts.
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
        _cleared: bool,
    ) where
        G: Plane<Glyph>,
        P: Plane<Pen>,
        D: Plane<RowDamage>,
    {
        let (scroll, flow) = (self.scroll_allowed(), self.flows());
        let mut next = canvas.planes.view();
        // Pens keep the colors they were painted with; the terminal gets them
        // as the profile draws them.
        if self.term.caps.profile != crate::color::Profile::TrueColor {
            let profile = self.term.caps.profile;
            self.projected.clear();
            self.projected
                .extend(next.pens.iter().map(|pen| pen.reduced(profile)));
            next.pens = &self.projected;
        }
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
        pass.run(scroll);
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

    fn run(&mut self, scroll: bool) {
        let changed = self.refine();
        if changed == 0 {
            return;
        }
        if changed > 1 && scroll {
            self.scroll_moved_rows(changed);
        }
        for y in 0..self.term.height {
            let span = std::mem::replace(&mut self.damage[usize::from(y)], Span::CLEAN);
            if span.changed() {
                self.render_row(y, span);
            }
        }
    }

    /// Turn conservative damage into verified damage in place. Record
    /// the first differing column so sparse updates never scan that
    /// prefix twice. A scroll replaces just the spans it invalidates.
    #[inline(always)]
    fn refine(&mut self) -> usize {
        let w = self.w();
        let shown = &self.term.shown;
        let mut changed = 0;
        for (y, span) in self.damage.iter_mut().enumerate() {
            if !span.changed() {
                continue;
            }
            let (lo, hi) = (y * w + usize::from(span.lo), y * w + usize::from(span.hi));
            let skip = first_difference(self.next, shown, lo, hi) - lo;
            span.lo += skip as u16;
            if span.changed() {
                changed += 1;
            } else {
                *span = Span::CLEAN;
            }
        }
        changed
    }

    /// Whether cell `x` of a row continues a wide glyph in either frame.
    #[inline(always)]
    fn straddles(&self, row: usize, x: usize) -> bool {
        self.next.glyphs[row + x].is_continuation()
            || self.term.shown.glyphs[row + x].is_continuation()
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
                    self.diff_row(y, lo, first, from);
                }
                self.repaint_tail(y, from);
            }
            None => self.diff_row(y, lo, first, hi),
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
    fn repaint_tail(&mut self, y: u16, from: usize) {
        let w = self.w();
        self.term.flow(&mut self.o, self.next, y, from..w);
    }

    /// Draw what changed in columns `first..hi` of row `y`, the first of
    /// which differs, and nothing left of `lo`.
    fn diff_row(&mut self, y: u16, lo: usize, first: usize, hi: usize) {
        let w = self.w();
        let row = usize::from(y) * w;

        let mut x = first;
        loop {
            x = first_difference(self.next, &self.term.shown, row + x, row + hi) - row;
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
            let mut end = first_unchanged(self.next, &self.term.shown, row + x, row + hi) - row;
            while end < hi && self.next.glyphs[row + end].is_continuation() {
                end = first_unchanged(self.next, &self.term.shown, row + end + 1, row + hi) - row;
            }
            x = self.draw_changed(row, x, end, y);
            if x >= hi {
                return;
            }
        }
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
        self.term.paint(&mut self.o, self.next, stroke);
    }

    /// Draw the changed columns `x..end`, every one of which differs but
    /// for continuations of changed glyphs, and return the column after the
    /// last one drawn.
    fn draw_changed(&mut self, row: usize, mut x: usize, end: usize, y: u16) -> usize {
        while x < end {
            x = match self.classify(row, x, end) {
                Run::Ascii(n, pen) => {
                    self.paint(x, y, n, pen, Text::Ascii);
                    x + n
                }
                Run::One => self.draw_one(row, x, y),
            };
        }
        x
    }

    /// What the changed stretch at column `x` of row `row` becomes, short of
    /// `end`.
    #[inline]
    fn classify(&self, row: usize, x: usize, end: usize) -> Run {
        let i = row + x;
        // Only one-byte glyphs join a run.
        if self.next.glyphs[i].is_ascii() {
            let (n, pen) = self.ascii_run(i, row + end);
            return Run::Ascii(n, pen);
        }
        Run::One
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
        let wire = self.term.pen;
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
}
