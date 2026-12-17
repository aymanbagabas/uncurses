//! Rendering: one pass over each changed row of the painted frame against
//! the terminal the canvas knows.
//!
//! The pass only decides; every write is an operation of the
//! [`Term`](super::term::Term), which keeps the model of what the terminal
//! shows in step with the bytes.

use std::ops::Range;

use super::canvas::{Canvas, Planes, Scratch, Span};
use super::diff::{Cells, MOVE, change_cost, first_difference, first_unchanged};
use super::term::{Ink, MIN_REPEAT, Out, Term};
use super::{Glyph, Pen};
use crate::ansi::screen::{Ech, Rep};
use crate::renderer::Optimizations;

/// The longest stretch of unchanged cells worth printing again to reach the
/// next change, rather than moving past it: no move within a row costs more
/// than four bytes below ten columns.
const MAX_GAP: usize = 4;

/// The fewest blanks a run stops for, to weigh erasing them: `EL` takes
/// three bytes, so fewer never pay.
const MIN_ERASE: usize = 4;

/// The most cells a stretch of per-cell pens writes at once, which bounds
/// the space one write reserves for its pen changes.
const MAX_STRETCH: usize = 256;

/// What one render reads and drives: the painted frame, and the terminal.
pub(crate) struct Pass<'a> {
    pub next: &'a Planes,
    pub term: &'a mut Term,
    pub o: Out<'a>,
    pub damage: &'a mut [Span],
    pub scratch: &'a mut Scratch,
}

impl Canvas {
    /// Write the bytes that make the terminal show the painted frame.
    ///
    /// Only rows painted since the last render are compared, and only their
    /// painted columns, widened to whole glyphs. The terminal is left with
    /// the cursor after the last change and the pen that drew it, and the
    /// canvas remembers both, so the next render goes on from there. Before
    /// writing anything else to the terminal, reset the pen with
    /// [`reset_pen`](Self::reset_pen), and position the cursor with
    /// [`place_cursor`](Self::place_cursor) to show it somewhere.
    pub fn render(&mut self, out: &mut Vec<u8>) {
        if !self.painted && !self.erase {
            return;
        }
        self.painted = false;
        self.take_lent_rows();
        let erase = std::mem::take(&mut self.erase);
        let mut pass = Pass {
            next: &self.next,
            term: &mut self.term,
            o: Out {
                bytes: out,
                pens: &self.pens,
                clusters: &self.clusters,
            },
            damage: &mut self.damage,
            scratch: &mut self.scratch,
        };
        if erase {
            pass.term.erase_all(&mut pass.o);
            pass.scratch.hashed.clear();
            let width = pass.term.width;
            pass.damage.fill(Span { lo: 0, hi: width });
        }
        pass.run();
    }

    /// Move the terminal's cursor to `(x, y)` with the cheapest sequence
    /// from where rendering left it, such as to show an input caret.
    pub fn place_cursor(&mut self, out: &mut Vec<u8>, x: u16, y: u16) {
        if x < self.width && y < self.height {
            let mut o = Out {
                bytes: out,
                pens: &self.pens,
                clusters: &self.clusters,
            };
            self.term.move_to(&mut o, x, y, false);
        }
    }

    /// Drop the pen-table entries and clusters that neither frame uses.
    ///
    /// The tables keep every styled pen and cluster they hand out, so pens
    /// and glyphs stay valid for the life of the canvas. In a long session
    /// that draws many links, underline colors, or clusters it does not
    /// reuse, call this now and then to free them. Afterward, a pen or
    /// cluster glyph made before the call that the frames do not hold is
    /// invalid: make it again. An invalid pen draws with the default look,
    /// and an invalid cluster glyph draws a replacement character in the
    /// columns it claims.
    pub fn compact(&mut self) {
        // Pens may be renumbered, which changes what shown rows hash to.
        self.scratch.hashed.clear();
        let old_name = self.pens.name();
        let shown = &mut self.term.shown;
        let mut live = vec![false; self.pens.len()];
        for &pen in self
            .next
            .pens
            .iter()
            .chain(&shown.pens)
            .chain(self.term.pen.as_ref())
        {
            if self.pens.owns(pen) {
                live[pen.table_index().unwrap_or_default() as usize] = true;
            }
        }
        let remap = self.pens.retain(&live);
        let pens = &self.pens;
        let renumber = |pen: &mut Pen| {
            if let Some(index) = pen.table_index().filter(|_| pen.table() == old_name)
                && let Some(&new) = remap.get(index as usize)
            {
                *pen = pens.pen_at(new);
            }
        };
        self.next.pens.iter_mut().for_each(renumber);
        shown.pens.iter_mut().for_each(renumber);
        self.term.pen.iter_mut().for_each(renumber);

        // Cluster glyphs by cell, with the pool slot each holds; slots are
        // read before `retain` moves the pool's indices.
        let (shown, clusters) = (&mut self.term.shown, &self.clusters);
        let mut live = vec![false; clusters.len()];
        let mut held = Vec::new();
        for (at, glyph) in self.next.glyphs.iter().chain(&shown.glyphs).enumerate() {
            if let Some(slot) = glyph
                .cluster_index()
                .filter(|_| *glyph != Glyph::UNKNOWN)
                .and_then(|index| clusters.slot(index))
            {
                live[slot] = true;
                held.push((at, slot));
            }
        }
        let cells = self.next.glyphs.len();
        let remap = self.clusters.retain(&live);
        for (at, slot) in held {
            let glyph = if at < cells {
                &mut self.next.glyphs[at]
            } else {
                &mut shown.glyphs[at - cells]
            };
            *glyph = Glyph::cluster(remap[slot], glyph.width());
        }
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

    fn run(&mut self) {
        self.find_changed_rows();
        self.scroll_moved_rows();
        self.erase_blank_bottom();
        for y in 0..self.term.height {
            let span = std::mem::replace(&mut self.damage[usize::from(y)], Span::CLEAN);
            if self.scratch.changed[usize::from(y)] {
                self.render_row(y, span);
            }
        }
    }

    /// Note which painted rows differ from the shown ones. Writes only
    /// change the columns they mark, so comparing those suffices.
    fn find_changed_rows(&mut self) {
        let w = self.w();
        let mut changed = std::mem::take(&mut self.scratch.changed);
        changed.clear();
        changed.extend(self.damage.iter().enumerate().map(|(y, span)| {
            let (lo, hi) = (usize::from(span.lo), usize::from(span.hi).min(w));
            lo < hi && !self.next.same(&self.term.shown, y * w + lo..y * w + hi)
        }));
        self.scratch.changed = changed;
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
        if w == 0 || self.scratch.changed.iter().filter(|&&c| c).count() < 2 {
            return;
        }
        let Some(blank) = self.blank_row(h - 1).filter(|&b| self.term.erasable(b)) else {
            return;
        };
        let (mut top, mut changed) = (h, 0);
        // The erase reaches every row below; each must be the canvas's.
        while top > 0
            && self.blank_row(top - 1) == Some(blank)
            && self.term.known((top - 1) * w..top * w)
        {
            top -= 1;
            changed += usize::from(self.scratch.changed[top]);
        }
        if changed < 2 {
            return;
        }
        self.term.erase_below(&mut self.o, top as u16, blank);
        self.scratch.forget_hashes(top..h);
        self.scratch.changed[top..].fill(false);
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
        self.scratch
            .forget_hashes(usize::from(y)..usize::from(y) + 1);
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
        let first = first_difference(self.next, &self.term.shown, row + lo, row + hi) - row;
        if first >= hi {
            return;
        }
        // Columns known to match, which the search for changes skips.
        let mut clean = 0..0;
        if let Some(lined_up) = self.shift_row(y, first, hi) {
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
            while x > lo && self.straddles(row, x) {
                x -= 1;
            }
            x = self.render_run(row, x, hi, y, tail);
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

    /// Draw the changed run that starts at column `x`, carrying on through
    /// short unchanged stretches when printing them costs less than moving
    /// past them. Returns the column after the run.
    fn render_run(
        &mut self,
        row: usize,
        mut x: usize,
        hi: usize,
        y: u16,
        tail: Option<(usize, Pen)>,
    ) -> usize {
        loop {
            // A run can start at an unchanged glyph: the owner of a changed
            // continuation. It is drawn on its own.
            if self.same(row + x) {
                x = self.draw_one(row, x, y);
            }
            loop {
                if x >= hi {
                    return x;
                }
                let mut end = first_unchanged(self.next, &self.term.shown, row + x, row + hi) - row;
                if end == x {
                    break;
                }
                // A continuation goes with the glyph before it, so changed
                // wide glyphs whose continuations did not change are one run.
                while end < hi && self.next.glyphs[row + end].is_continuation() {
                    end =
                        first_unchanged(self.next, &self.term.shown, row + end + 1, row + hi) - row;
                }
                x = self.draw_changed(row, x, end, hi, y, tail);
            }
            let limit = (x + MAX_GAP + 1).min(hi);
            let change = first_difference(self.next, &self.term.shown, row + x, row + limit) - row;
            if change >= limit || !self.reprint_pays(row, x, change, y) {
                return x;
            }
            // Print the unchanged stretch again: cheaper than moving.
            while x < change {
                x = self.draw_one(row, x, y);
            }
        }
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
        let w = self.w();
        while x < end {
            let i = row + x;
            if let Some((from, blank)) = tail
                && x >= from
                && self.erase_rest_pays(row, x, hi)
            {
                // Everything from here on is blank in one erasable look.
                self.term.erase_right(&mut self.o, x, y, blank);
                return w;
            }
            let (glyph, pen) = (self.next.glyphs[i], self.next.pens[i]);
            if glyph == Glyph::SPACE
                && self.term.caps.has(Optimizations::ECH)
                && self.term.erasable(pen)
            {
                // Blanks of this look from here, changed or not, short of
                // splitting a wide glyph the terminal shows.
                let mut n = Cells::of(self.next, i..row + hi).leading(Glyph::SPACE.0, pen.0);
                while n > 0 && x + n < w && self.term.shown.glyphs[i + n].is_continuation() {
                    n -= 1;
                }
                // Drawing takes at most a byte a blank, so only blanks
                // that outnumber the bytes of their erase are worth pricing.
                let ech = Ech::new(n as u16).map_or(usize::MAX, Ech::encoded_len);
                if n > ech {
                    // Erasing leaves the cursor in place, so what follows
                    // needs a move past the blanks. It pays against drawing
                    // what changed among them, not all of them.
                    let follow = if x + n < hi {
                        self.term
                            .caps
                            .moves
                            .horizontal(x as u16, (x + n) as u16, self.term.width)
                            .0
                    } else {
                        0
                    };
                    let erase = ech + follow;
                    let mut draw = change_cost(self.next, &self.term.shown, i..i + n, MOVE, erase);
                    if self.term.caps.has(Optimizations::REP) && n >= MIN_REPEAT && x + n < w {
                        // A blank and a repeat of it, as printing writes them.
                        draw = draw.min(1 + Rep::new(n as u16 - 1).map_or(0, Rep::encoded_len));
                    }
                    if erase < draw && self.term.known(i..i + n) {
                        self.term.erase_chars(&mut self.o, x, y, n, pen);
                        x += n;
                        continue;
                    }
                }
            }
            if glyph.cluster_index().is_some() {
                // A cluster joins no run.
                x = self.draw_one(row, x, y);
                continue;
            }
            // A stretch stops where erasing the rest of the row may start.
            let stop = match tail {
                Some((from, _)) if x < from => end.min(from),
                _ => end,
            };
            if let Some(n) = self.styled_stretch(i, row + stop) {
                let next = self.next;
                self.term.print_styled(
                    &mut self.o,
                    x,
                    y,
                    &next.glyphs[i..i + n],
                    &next.pens[i..i + n],
                );
                x += n;
                continue;
            }
            if glyph.is_ascii() {
                let (n, ink) = self.ascii_run(i, row + end);
                let n = self.blank_break(i, n);
                let next = self.next;
                self.term.print_ascii(
                    &mut self.o,
                    x,
                    y,
                    &next.glyphs[i..i + n],
                    &next.pens[i..i + n],
                    ink,
                );
                x += n;
                continue;
            }
            if let Some(n) = self.repeats(row, i, row + end) {
                let ink = self.ink(glyph, pen);
                let next = self.next;
                self.term.repeat(
                    &mut self.o,
                    x,
                    y,
                    &next.glyphs[i..i + n],
                    &next.pens[i..i + n],
                    ink,
                );
                x += n;
                continue;
            }
            if let Some(n) = self.scalar_run(i, row + end) {
                let ink = self.ink(glyph, pen);
                let next = self.next;
                self.term.print_scalars(
                    &mut self.o,
                    x,
                    y,
                    &next.glyphs[i..i + n],
                    &next.pens[i..i + n],
                    ink,
                );
                x += n;
                continue;
            }
            x = self.draw_one(row, x, y);
        }
        x
    }

    /// How many cells from `i`, short of `end`, hold two or more scalar
    /// glyphs other than blanks, with their continuations, in the pen of the
    /// first: a run one move and one pen change draw.
    #[inline]
    fn scalar_run(&self, i: usize, end: usize) -> Option<usize> {
        let (glyphs, pens) = (&self.next.glyphs, &self.next.pens);
        let pen = pens[i];
        let (mut n, mut count) = (0, 0);
        while i + n < end {
            let glyph = glyphs[i + n];
            let width = usize::from(glyph.width());
            if width == 0
                || glyph == Glyph::SPACE
                || glyph == Glyph::UNKNOWN
                || glyph.cluster_index().is_some()
                || pens[i + n] != pen
                || i + n + width > end
                || !glyphs[i + n + 1..i + n + width]
                    .iter()
                    .all(|g| g.is_continuation())
            {
                break;
            }
            n += width;
            count += 1;
        }
        (count >= 2).then_some(n)
    }

    /// The pen to draw a cell with: the terminal's when it draws the cell,
    /// the cell's own otherwise, or for a blank the nearest with its look.
    #[inline(always)]
    fn ink(&self, glyph: Glyph, pen: Pen) -> Ink {
        if self.term.draws(glyph, pen) {
            Ink::Wire
        } else if glyph == Glyph::SPACE {
            Ink::Blank(pen)
        } else {
            Ink::Pen(pen)
        }
    }

    /// The length of the run of one-byte glyphs from cell `i`, short of
    /// `end`, that one pen draws, and that pen.
    ///
    /// The terminal's pen is kept while it draws the cells. Otherwise the
    /// run takes the pen of its first glyph that is not a blank, when the
    /// blanks before it have that pen's look.
    #[inline]
    fn ascii_run(&self, i: usize, end: usize) -> (usize, Ink) {
        let glyphs = &self.next.glyphs[i..end];
        let pens = &self.next.pens[i..end];
        let run = |pen: Pen| {
            let blank = pen.on_blank();
            glyphs
                .iter()
                .zip(pens)
                .take_while(|&(&g, &p)| {
                    g.is_ascii() && (p == pen || (g == Glyph::SPACE && p == blank))
                })
                .count()
        };
        let (glyph, first) = (glyphs[0], pens[0]);
        if self.term.draws(glyph, first) {
            return (run(self.term.pen.unwrap_or_default()), Ink::Wire);
        }
        if glyph != Glyph::SPACE {
            return (run(first), Ink::Pen(first));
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
                (run(pen), Ink::Pen(pen))
            }
            _ => (blanks, Ink::Blank(first)),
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

    /// How many cells from `i`, short of `end`, are narrow scalars whose
    /// pen differs from the one before: a stretch that needs a pen change at
    /// every cell. Only two or more count, and only pens that fit in a word,
    /// the terminal's too.
    ///
    /// A blank joins only when the cell after it neither continues its run,
    /// which an erase or a repeat may take whole, nor is a glyph whose pen
    /// has its look, which draws the two with one pen change.
    #[inline]
    fn styled_stretch(&self, i: usize, end: usize) -> Option<usize> {
        let (glyphs, pens) = (&self.next.glyphs, &self.next.pens);
        if i + 1 >= end || pens[i + 1] == pens[i] || !self.term.pen.is_some_and(|p| !p.in_table()) {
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
        (n >= 2).then_some(n)
    }

    /// How many cells from `i`, short of `end` and of the last column of
    /// the row `row`, repeat a narrow scalar that is not ASCII in one pen,
    /// when a `REP` writes them in fewer bytes.
    ///
    /// The scalar must be in the Basic Multilingual Plane: one terminal
    /// keeps a single UTF-16 unit to repeat.
    #[inline]
    fn repeats(&self, row: usize, i: usize, end: usize) -> Option<usize> {
        let glyph = self.next.glyphs[i];
        let bytes = glyph.utf8().1;
        if !self.term.caps.has(Optimizations::REP)
            || glyph.width() != 1
            || glyph.cluster_index().is_some()
            || glyph == Glyph::UNKNOWN
            || bytes > 3
        {
            return None;
        }
        let end = end.min(row + self.w() - 1);
        let pen = self.next.pens[i];
        let n = 1 + self.next.glyphs[(i + 1).min(end)..end]
            .iter()
            .zip(&self.next.pens[(i + 1).min(end)..end])
            .take_while(|&(&g, &p)| g == glyph && p == pen)
            .count();
        (n >= 2 && bytes + Rep::new(n as u16 - 1).map_or(0, Rep::encoded_len) < n * bytes)
            .then_some(n)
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
        let end = (x + usize::from(glyph.width())).min(self.w());
        let ink = self.ink(glyph, self.next.pens[i]);
        let next = self.next;
        self.term.print(
            &mut self.o,
            x,
            y,
            &next.glyphs[i..row + end],
            &next.pens[i..row + end],
            ink,
        )
    }

    /// Whether printing the unchanged cells `x..change` again, with the
    /// terminal's pen, costs no more than moving past them.
    fn reprint_pays(&self, row: usize, x: usize, change: usize, y: u16) -> bool {
        if self.term.cursor != (super::term::Cursor::At { x: x as u16, y }) {
            return false;
        }
        let mut cost = 0;
        for i in row + x..row + change {
            let glyph = self.next.glyphs[i];
            if glyph == Glyph::UNKNOWN
                || glyph.cluster_index().is_some()
                || !(glyph.is_continuation() || self.term.draws(glyph, self.next.pens[i]))
            {
                return false;
            }
            cost += glyph.utf8().1;
        }
        cost <= self
            .term
            .caps
            .moves
            .horizontal(x as u16, change as u16, self.term.width)
            .0
    }

    /// Whether erasing the rest of the row from column `x` costs less than
    /// drawing what still changes in `x..hi`, a blank a byte and a move
    /// between stretches.
    fn erase_rest_pays(&self, row: usize, x: usize, hi: usize) -> bool {
        self.term.known(row + x..row + self.w())
            && change_cost(self.next, &self.term.shown, row + x..row + hi, MOVE, 3) > 3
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
