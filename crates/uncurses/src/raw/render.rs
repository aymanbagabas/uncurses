//! Rendering: one pass over each changed row of the painted frame against
//! the shown one.

use std::sync::Arc;

use super::canvas::{Canvas, Cursor, Planes, Span};
use super::pen::ColorChange;
use super::{Glyph, Pen};
use crate::ansi::cursor::{Cha, Cub, Cud, Cuf, Cup, Cuu};
use crate::ansi::emit::{Emit, Sink, Writer, digits};
use crate::ansi::hyperlink::{HYPERLINK_RESET, Hyperlink};
use crate::ansi::screen::{Ech, Ed, El};
use crate::color::Profile;
use crate::renderer::Optimizations;
use crate::style::diff::convert_style;
use crate::style::{Link, StyleDiff};

/// Cells compared per step when skipping an unchanged stretch.
const CHUNK: usize = 8;

/// The shortest run of blanks erased with `ECH` rather than written: the
/// erase and the move past it each take up to four bytes.
const MIN_ERASE: usize = 9;

/// The longest stretch of unchanged cells worth printing again to reach the
/// next change, rather than moving past it. `CUF` costs at least three bytes
/// and at most four below ten columns.
const MAX_GAP: usize = 4;

impl Canvas {
    /// Write the bytes that make the terminal show the painted frame.
    ///
    /// Only rows painted since the last render are compared, and only their
    /// painted columns, widened to whole glyphs. The frame ends with the
    /// default pen, so later output is unstyled. The cursor is left after
    /// the last change; position it afterward if it should be elsewhere.
    pub fn render(&mut self, out: &mut Vec<u8>) {
        if !self.painted && !self.erase {
            return;
        }
        self.painted = false;
        if self.erase || self.wire_unknown {
            // Start from a pen the terminal is known to have, closing a link
            // the canvas left open.
            let linked = self.pens.resolve(self.wire).1.is_some();
            out.emit((*b"\x1b[m", linked.then_some(HYPERLINK_RESET)));
            self.wire = Pen::DEFAULT;
            self.wire_unknown = false;
        }
        if self.erase {
            self.erase_screen(out);
        }
        self.find_changed_rows();
        self.scroll_moved_rows(out);
        self.erase_blank_bottom(out);
        for y in 0..self.height {
            let span = std::mem::replace(&mut self.damage[usize::from(y)], Span::CLEAN);
            if self.scratch.changed[usize::from(y)] {
                self.render_row(out, y, span);
            }
        }
        if !self.keep_pen && self.wire != Pen::DEFAULT {
            self.set_pen(out, Pen::DEFAULT);
        }
    }

    /// Move the terminal's cursor to `(x, y)` with the cheapest sequence
    /// from where rendering left it, such as to show an input caret.
    pub fn place_cursor(&mut self, out: &mut Vec<u8>, x: u16, y: u16) {
        if x < self.width && y < self.height {
            self.move_to(out, x, y, false);
        }
    }

    /// Note that something other than this canvas moved the cursor, so the
    /// next move is absolute.
    pub fn forget_cursor(&mut self) {
        self.cursor = Cursor::Unknown;
    }

    /// Note which painted rows differ from the shown ones. Writes only
    /// change the columns they mark, so comparing those suffices.
    fn find_changed_rows(&mut self) {
        let w = usize::from(self.width);
        let mut changed = std::mem::take(&mut self.scratch.changed);
        changed.clear();
        changed.extend(self.damage.iter().enumerate().map(|(y, span)| {
            let (lo, hi) = (usize::from(span.lo), usize::from(span.hi).min(w));
            lo < hi && !self.next.same(&self.shown, y * w + lo..y * w + hi)
        }));
        self.scratch.changed = changed;
    }

    /// Erase the rows at the bottom that became blank with one `ED`, when
    /// more than one of them changed, rather than an `EL` per row. A frame
    /// cleared to blank costs a move and three bytes.
    fn erase_blank_bottom(&mut self, out: &mut Vec<u8>) {
        let (w, h) = (usize::from(self.width), usize::from(self.height));
        if w == 0 || self.scratch.changed.iter().filter(|&&c| c).count() < 2 {
            return;
        }
        if self.scratch.blank.0.len() != w {
            self.scratch.blank = (vec![u32::from(b' '); w], vec![0; w]);
        }
        let mut top = h;
        let mut changed = 0;
        while top > 0 {
            let row = (top - 1) * w..top * w;
            let blank = self.next.glyph_words(row.clone()) == &self.scratch.blank.0[..]
                && self.next.pen_words(row.clone()) == &self.scratch.blank.1[..];
            // The erase reaches every row below; each must be the canvas's.
            if !blank || !self.known(row) {
                break;
            }
            top -= 1;
            changed += usize::from(self.scratch.changed[top]);
        }
        if changed < 2 {
            return;
        }
        self.move_to(out, 0, top as u16, false);
        if self.wire != Pen::DEFAULT {
            self.set_pen(out, Pen::DEFAULT);
        }
        out.emit(Ed::Below);
        self.shown.glyphs[top * w..].fill(Glyph::SPACE);
        self.shown.pens[top * w..].fill(Pen::DEFAULT);
        self.scratch.changed[top..].fill(false);
    }

    /// Whether the canvas may erase or scroll the cells `range`: it owns the
    /// screen, or it drew every one of them.
    #[inline]
    pub(super) fn known(&self, range: std::ops::Range<usize>) -> bool {
        self.owns_screen || !self.shown.glyph_words(range).contains(&Glyph::UNKNOWN.0)
    }

    fn erase_screen(&mut self, out: &mut Vec<u8>) {
        out.emit((Cup::HOME, Ed::All));
        self.cursor = Cursor::At { x: 0, y: 0 };
        self.shown.glyphs.fill(Glyph::SPACE);
        self.shown.pens.fill(Pen::DEFAULT);
        self.damage.fill(Span {
            lo: 0,
            hi: self.width,
        });
        self.erase = false;
    }

    fn render_row(&mut self, out: &mut Vec<u8>, y: u16, span: Span) {
        let w = usize::from(self.width);
        let row = usize::from(y) * w;
        let straddles = |planes: &Planes, x: usize| planes.glyphs[row + x].is_continuation();
        // Widen the span to whole glyphs of both frames: a glyph is drawn,
        // and overdrawn, from its first column.
        let mut lo = usize::from(span.lo);
        while lo > 0 && (straddles(&self.next, lo) || straddles(&self.shown, lo)) {
            lo -= 1;
        }
        let mut hi = usize::from(span.hi).min(w);
        while hi < w && (straddles(&self.next, hi) || straddles(&self.shown, hi)) {
            hi += 1;
        }
        let tail = self.blank_tail(row);

        let mut x = lo;
        loop {
            x = first_difference(&self.next, &self.shown, row + x, row + hi) - row;
            if x >= hi {
                return;
            }
            while x > lo && (straddles(&self.next, x) || straddles(&self.shown, x)) {
                x -= 1;
            }
            if let Some((from, pen)) = tail
                && x >= from
                && w - x > El::Right.max_len()
                && self.known(row + x..row + w)
            {
                // Everything from here on is blank in one erasable pen.
                self.move_to(out, x as u16, y, false);
                self.set_pen(out, pen);
                out.emit(El::Right);
                self.shown.glyphs[row + x..row + w].fill(Glyph::SPACE);
                self.shown.pens[row + x..row + w].fill(pen);
                return;
            }
            x = self.render_run(out, row, x, hi, y);
            if x >= hi {
                return;
            }
        }
    }

    /// Draw the changed run that starts at column `x`, carrying on through
    /// short unchanged stretches when printing them costs less than moving
    /// past them. Returns the column after the run.
    fn render_run(
        &mut self,
        out: &mut Vec<u8>,
        row: usize,
        mut x: usize,
        hi: usize,
        y: u16,
    ) -> usize {
        let w = usize::from(self.width);
        loop {
            // A run can start at an unchanged glyph: the owner of a changed
            // continuation. It is drawn on its own.
            let i = row + x;
            if self.next.glyphs[i] == self.shown.glyphs[i]
                && self.next.pens[i] == self.shown.pens[i]
            {
                x = self.draw(out, row, x, y);
            }
            loop {
                if x >= hi {
                    return x;
                }
                let end = first_unchanged(&self.next, &self.shown, row + x, row + hi) - row;
                if end == x {
                    break;
                }
                x = self.draw_changed(out, row, x, end, y);
            }
            let limit = (x + MAX_GAP + 1).min(hi);
            let change = first_difference(&self.next, &self.shown, row + x, row + limit) - row;
            if change >= limit || self.reprint_cost(row + x, row + change) > cuf_len(change - x) {
                return x;
            }
            // Print the unchanged stretch again: cheaper than moving.
            while x < change.min(w) {
                x = self.draw(out, row, x, y);
            }
        }
    }

    /// Draw the changed columns `x..end`, every one of which differs, and
    /// return the column after the last glyph drawn. Runs of single-byte
    /// glyphs in one pen go out as one narrowing copy of the glyph plane.
    fn draw_changed(
        &mut self,
        out: &mut Vec<u8>,
        row: usize,
        mut x: usize,
        end: usize,
        y: u16,
    ) -> usize {
        while x < end {
            let i = row + x;
            let pen = self.next.pens[i];
            let glyphs = &self.next.glyphs[i..row + end];
            let pens = &self.next.pens[i..row + end];
            if glyphs[0] == Glyph::SPACE
                && self.optimizations.contains(Optimizations::ECH)
                && self.erasable(pen)
            {
                let blanks = glyphs
                    .iter()
                    .zip(pens)
                    .take_while(|&(&g, &p)| g == Glyph::SPACE && p == pen)
                    .count();
                if blanks >= MIN_ERASE && self.known(i..i + blanks) {
                    // Erase in place; the next glyph moves past the blanks.
                    if self.cursor != (Cursor::At { x: x as u16, y }) {
                        self.move_to(out, x as u16, y, false);
                    }
                    if pen != self.wire {
                        self.set_pen(out, pen);
                    }
                    out.emit(Ech::new(blanks as u16));
                    self.copy_shown(i, i + blanks);
                    x += blanks;
                    continue;
                }
            }
            let ascii = glyphs
                .iter()
                .zip(pens)
                .take_while(|&(g, &p)| g.is_ascii() && p == pen)
                .count();
            if ascii == 0 {
                x = self.draw(out, row, x, y);
                continue;
            }
            if self.cursor != (Cursor::At { x: x as u16, y }) {
                self.move_to(out, x as u16, y, true);
            }
            let change =
                ColorChange::new(self.wire, pen).filter(|_| self.profile == Profile::TrueColor);
            if pen != self.wire && change.is_none() {
                self.set_pen(out, pen);
            }
            // A color-only change and the text it colors go out together.
            out.emit((change, Ascii(&self.next.glyphs[i..i + ascii])));
            self.wire = pen;
            self.copy_shown(i, i + ascii);
            x += ascii;
            self.cursor = if x == usize::from(self.width) {
                Cursor::PendingWrap { y }
            } else {
                Cursor::At { x: x as u16, y }
            };
        }
        x
    }

    /// Draw the glyph at column `x` and return the column after it.
    #[inline]
    fn draw(&mut self, out: &mut Vec<u8>, row: usize, x: usize, y: u16) -> usize {
        let i = row + x;
        let glyph = self.next.glyphs[i];
        if glyph == Glyph::UNKNOWN {
            // Never painted: not the canvas's to draw.
            return x + 1;
        }
        if glyph.is_continuation() {
            // Its owner drew it; only a malformed row reaches one alone.
            self.shown.glyphs[i] = glyph;
            self.shown.pens[i] = self.next.pens[i];
            return x + 1;
        }
        if self.cursor != (Cursor::At { x: x as u16, y }) {
            self.move_to(out, x as u16, y, true);
        }
        let pen = self.next.pens[i];
        if pen != self.wire {
            self.set_pen(out, pen);
        }
        let width = usize::from(glyph.width());
        let end = (x + width).min(usize::from(self.width));
        match glyph.cluster_index() {
            None => out.emit(Scalar(glyph)),
            Some(index) => {
                let text = self.clusters.get(index);
                out.emit(text);
                if self.clusters.uncertain(index) {
                    // The terminal may advance by another width.
                    self.cursor = Cursor::Unknown;
                    self.copy_shown(i, row + end);
                    return end;
                }
            }
        }
        self.cursor = if end == usize::from(self.width) {
            Cursor::PendingWrap { y }
        } else {
            Cursor::At { x: end as u16, y }
        };
        self.copy_shown(i, row + end);
        end
    }

    #[inline(always)]
    fn copy_shown(&mut self, from: usize, to: usize) {
        if to == from + 1 {
            // A lone cell is two moves, not two copy calls.
            self.shown.glyphs[from] = self.next.glyphs[from];
            self.shown.pens[from] = self.next.pens[from];
            return;
        }
        self.shown.glyphs[from..to].copy_from_slice(&self.next.glyphs[from..to]);
        self.shown.pens[from..to].copy_from_slice(&self.next.pens[from..to]);
    }

    /// The bytes it takes to print cells `from..to` again, or `usize::MAX`
    /// when that would need a pen change or a glyph of uncertain width.
    fn reprint_cost(&self, from: usize, to: usize) -> usize {
        let mut cost = 0;
        for i in from..to {
            let glyph = self.next.glyphs[i];
            if self.next.pens[i] != self.wire || glyph.cluster_index().is_some() {
                return usize::MAX;
            }
            cost += glyph.utf8().1;
        }
        cost
    }

    /// Where row `row`'s trailing run of blanks in one erasable pen starts,
    /// with that pen. An erase writes the blanks with the background color,
    /// so the pen must show nothing else on a blank, and without background
    /// color erase it must have no background.
    pub(super) fn blank_tail(&self, row: usize) -> Option<(usize, Pen)> {
        let w = usize::from(self.width);
        let glyphs = &self.next.glyphs[row..row + w];
        let pens = &self.next.pens[row..row + w];
        let pen = *pens.last()?;
        if !self.erasable(pen) {
            return None;
        }
        let blanks = glyphs
            .iter()
            .zip(pens)
            .rev()
            .take_while(|&(&g, &p)| g == Glyph::SPACE && p == pen)
            .count();
        (blanks > 0).then(|| (w - blanks, pen))
    }

    /// Whether an erase leaves blanks that look painted with `pen`: the pen
    /// shows nothing else on a blank, and without background color erase it
    /// has no background either.
    #[inline]
    fn erasable(&self, pen: Pen) -> bool {
        pen.erases_like_blank()
            && (pen.background_only() == Pen::DEFAULT
                || self.optimizations.contains(Optimizations::BCE))
    }

    /// Move the cursor to `(x, y)` with the cheapest sequence. With
    /// `glyph_next`, the caller writes a glyph right after, which lets a
    /// pending wrap carry the cursor to the next row for free.
    fn move_to(&mut self, out: &mut Vec<u8>, x: u16, y: u16, glyph_next: bool) {
        let from = match self.cursor {
            Cursor::At { x: cx, y: cy } if (cx, cy) == (x, y) => return,
            Cursor::At { x: cx, y: cy } => Some((false, cx, cy)),
            Cursor::PendingWrap { y: cy }
                if self.autowrap && glyph_next && (x, y) == (0, cy + 1) =>
            {
                // The glyph wraps there itself.
                self.cursor = Cursor::At { x, y };
                return;
            }
            // A carriage return clears the pending wrap.
            Cursor::PendingWrap { y: cy } => Some((true, 0, cy)),
            Cursor::Unknown => None,
        };
        let cha = self.optimizations.contains(Optimizations::CHA);
        let bs = self.optimizations.contains(Optimizations::BS);
        // Without ONLCR, a line feed moves down and keeps the column.
        let lf = !self.optimizations.contains(Optimizations::ONLCR);
        let relative = from.map(|(cr, cx, cy)| {
            if x == 0 && y > cy && y - cy <= 4 {
                // Carriage return and line feeds: one byte a row. A line
                // feed may also return the carriage; the target column is
                // the first either way.
                let feeds = usize::from(y - cy);
                return (1 + feeds, Move::Lines(y - cy));
            }
            let (v_len, v) = vertical(cy, y, lf);
            let (h_len, h) = horizontal(cx, x, cha, bs);
            (usize::from(cr) + v_len + h_len, Move::Relative(cr, v, h))
        });
        match relative {
            Some((len, step)) if len < cup_len(x, y) => out.emit(step),
            _ => out.emit(Cup::new(y, x)),
        }
        self.cursor = Cursor::At { x, y };
    }

    /// Change the terminal's pen.
    pub(super) fn set_pen(&mut self, out: &mut Vec<u8>, pen: Pen) {
        let (from, to) = (self.reduce(self.wire), self.reduce(pen));
        if from == to && from.table_index().is_none() {
            // The profile draws both the same way.
            self.wire = pen;
            return;
        }
        if let Some(change) = ColorChange::new(from, to) {
            out.emit(change);
            self.wire = pen;
            return;
        }
        let (from, from_link) = self.pens.resolve(self.wire);
        let (to, to_link) = self.pens.resolve(pen);
        out.emit(StyleDiff {
            from: convert_style(from, self.profile),
            to: convert_style(to, self.profile),
        });
        if from_link != to_link && self.profile != Profile::Disabled {
            out.emit(LinkChange(to_link));
        }
        self.wire = pen;
    }

    /// An inline pen as the color profile draws it; a pen kept in the table
    /// is returned as is. Reductions are remembered in a small cache, so a
    /// frame of few pens reduces each once.
    #[inline]
    fn reduce(&mut self, pen: Pen) -> Pen {
        if self.profile == Profile::TrueColor || pen.table_index().is_some() {
            return pen;
        }
        const SLOTS: usize = 256;
        if self.reduced.is_empty() {
            // A table pen never is a key, so it marks an empty slot.
            self.reduced.resize(SLOTS, (Pen::UNNAMED, Pen::DEFAULT));
        }
        let slot = (pen.0.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as usize;
        let (key, reduced) = self.reduced[slot];
        if key == pen {
            return reduced;
        }
        let style = pen.style().unwrap_or_default();
        let reduced = Pen::inline(&convert_style(style, self.profile)).unwrap_or(Pen::DEFAULT);
        self.reduced[slot] = (pen, reduced);
        reduced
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
        let old_name = self.pens.name();
        let mut live = vec![false; self.pens.len()];
        for &pen in self
            .next
            .pens
            .iter()
            .chain(&self.shown.pens)
            .chain([&self.wire])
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
        self.shown.pens.iter_mut().for_each(renumber);
        renumber(&mut self.wire);

        // Cluster glyphs by cell, with the pool slot each holds; slots are
        // read before `retain` moves the pool's indices.
        let clusters = &self.clusters;
        let mut live = vec![false; clusters.len()];
        let mut held = Vec::new();
        for (at, glyph) in self
            .next
            .glyphs
            .iter()
            .chain(&self.shown.glyphs)
            .enumerate()
        {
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
                &mut self.shown.glyphs[at - cells]
            };
            *glyph = Glyph::cluster(remap[slot], glyph.width());
        }
        self.reduced.clear();
    }
}

/// The first cell in `from..to` where the frames differ, or `to`.
///
/// Equal stretches are skipped a chunk at a time: each plane's chunk of
/// words compares as one block of bytes.
#[inline]
fn first_difference(next: &Planes, shown: &Planes, from: usize, to: usize) -> usize {
    let (next_glyphs, _) = next.glyph_words(from..to).as_chunks::<CHUNK>();
    let (shown_glyphs, _) = shown.glyph_words(from..to).as_chunks::<CHUNK>();
    let (next_pens, _) = next.pen_words(from..to).as_chunks::<CHUNK>();
    let (shown_pens, _) = shown.pen_words(from..to).as_chunks::<CHUNK>();
    let mut i = from;
    for k in 0..next_glyphs.len() {
        if next_glyphs[k] != shown_glyphs[k] || next_pens[k] != shown_pens[k] {
            break;
        }
        i += CHUNK;
    }
    while i < to && next.glyphs[i] == shown.glyphs[i] && next.pens[i] == shown.pens[i] {
        i += 1;
    }
    i
}

/// The first cell in `from..to` where the frames agree, or `to`.
#[inline]
fn first_unchanged(next: &Planes, shown: &Planes, from: usize, to: usize) -> usize {
    (from..to)
        .find(|&i| next.glyphs[i] == shown.glyphs[i] && next.pens[i] == shown.pens[i])
        .unwrap_or(to)
}

/// Single-byte glyphs, written as their low bytes.
struct Ascii<'a>(&'a [Glyph]);

// SAFETY: one byte per glyph.
unsafe impl Emit for Ascii<'_> {
    #[inline(always)]
    fn max_len(&self) -> usize {
        self.0.len()
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        w.map_bytes(self.0, |g| g.0 as u8);
    }
}

/// A scalar glyph's UTF-8 bytes, written with one store.
struct Scalar(Glyph);

// SAFETY: a scalar is at most four bytes.
unsafe impl Emit for Scalar {
    #[inline(always)]
    fn max_len(&self) -> usize {
        4
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        let (word, len) = self.0.utf8();
        w.word(u64::from(word), len);
    }
}

/// An OSC 8 change to `link`, or the close of the current link.
struct LinkChange<'a>(Option<&'a Arc<Link>>);

// SAFETY: delegates to `Hyperlink` or writes the fixed close.
unsafe impl Emit for LinkChange<'_> {
    #[inline]
    fn max_len(&self) -> usize {
        match self.0 {
            Some(link) => link_of(link).max_len(),
            None => HYPERLINK_RESET.len(),
        }
    }
    #[inline]
    fn emit(&self, w: &mut Writer<'_>) {
        match self.0 {
            Some(link) => link_of(link).emit(w),
            None => w.bytes(HYPERLINK_RESET),
        }
    }
}

fn link_of(link: &Link) -> Hyperlink<'_> {
    Hyperlink {
        url: &link.url,
        params: &link.params,
    }
}

/// The length of a decimal parameter.
#[inline(always)]
fn decimal_len(n: u32) -> usize {
    digits(n).1
}

/// The length of a CSI sequence whose one parameter defaults to one.
#[inline(always)]
fn csi_len(n: u32) -> usize {
    if n == 1 { 3 } else { 3 + decimal_len(n) }
}

#[inline(always)]
fn cuf_len(n: usize) -> usize {
    csi_len(n as u32)
}

#[inline(always)]
fn cup_len(x: u16, y: u16) -> usize {
    let (row, col) = (u32::from(y) + 1, u32::from(x) + 1);
    if col == 1 {
        csi_len(row)
    } else {
        4 + decimal_len(row) + decimal_len(col)
    }
}

/// The cheapest move within a row, from column `from` to column `to`.
#[inline]
fn horizontal(from: u16, to: u16, cha: bool, bs: bool) -> (usize, Option<Horizontal>) {
    use Horizontal::*;
    if from == to {
        return (0, None);
    }
    let relative = if to > from {
        (csi_len(u32::from(to - from)), Forward(to - from))
    } else if to == 0 {
        (1, Return)
    } else if bs && from - to <= 2 {
        (usize::from(from - to), Backspace(from - to))
    } else {
        (csi_len(u32::from(from - to)), Back(from - to))
    };
    let absolute = (csi_len(u32::from(to) + 1), Column(to));
    let (len, h) = if !cha || relative.0 <= absolute.0 {
        relative
    } else {
        absolute
    };
    (len, Some(h))
}

/// The cheapest move between rows, keeping the column. Line feeds keep it
/// only when `lf` says so.
#[inline]
fn vertical(from: u16, to: u16, lf: bool) -> (usize, Option<Vertical>) {
    if from == to {
        (0, None)
    } else if to > from && lf && to - from <= 2 {
        (usize::from(to - from), Some(Vertical::LineFeed(to - from)))
    } else if to > from {
        (
            csi_len(u32::from(to - from)),
            Some(Vertical::Down(to - from)),
        )
    } else {
        (csi_len(u32::from(from - to)), Some(Vertical::Up(from - to)))
    }
}

/// A relative cursor move.
#[derive(Clone, Copy)]
enum Move {
    /// An optional carriage return, then a vertical and a horizontal step.
    Relative(bool, Option<Vertical>, Option<Horizontal>),
    /// A carriage return and this many line feeds.
    Lines(u16),
}

// SAFETY: a relative move is a carriage return and two sequences within
// `CSI_LEN`; line feeds are at most four.
unsafe impl Emit for Move {
    #[inline(always)]
    fn max_len(&self) -> usize {
        1 + 2 * crate::ansi::emit::CSI_LEN
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        match *self {
            Self::Relative(cr, v, h) => {
                if cr {
                    w.byte(b'\r');
                }
                v.emit(w);
                h.emit(w);
            }
            Self::Lines(n) => {
                debug_assert!(n <= 4);
                w.word(u64::from_le_bytes(*b"\r\n\n\n\n\0\0\0"), 1 + usize::from(n));
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Horizontal {
    Forward(u16),
    Back(u16),
    /// At most two backspaces.
    Backspace(u16),
    Column(u16),
    Return,
}

#[derive(Clone, Copy)]
enum Vertical {
    Down(u16),
    Up(u16),
    /// At most two line feeds.
    LineFeed(u16),
}

// SAFETY: each arm writes one sequence within `CSI_LEN`.
unsafe impl Emit for Horizontal {
    #[inline(always)]
    fn max_len(&self) -> usize {
        crate::ansi::emit::CSI_LEN
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        match *self {
            Self::Forward(n) => Cuf::new(n).emit(w),
            Self::Back(n) => Cub::new(n).emit(w),
            Self::Column(x) => Cha(x).emit(w),
            Self::Return => w.byte(b'\r'),
            Self::Backspace(n) => w.word(0x0808, usize::from(n)),
        }
    }
}

// SAFETY: each arm writes one sequence within `CSI_LEN`.
unsafe impl Emit for Vertical {
    #[inline(always)]
    fn max_len(&self) -> usize {
        crate::ansi::emit::CSI_LEN
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        match *self {
            Self::Down(n) => Cud::new(n).emit(w),
            Self::Up(n) => Cuu::new(n).emit(w),
            Self::LineFeed(n) => w.word(0x0A0A, usize::from(n)),
        }
    }
}
