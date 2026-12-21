//! Copying rows the terminal already shows instead of drawing them.
//!
//! A frame often repeats itself: rows of one pattern, a pane drawn twice,
//! a row that is the one above it moved over. Where the terminal offers
//! rectangular editing, a changed row whose cells some row already shows,
//! drawn earlier this frame or left as it was, is copied there with one
//! `DECCRA`, which leaves the cursor and the pen as they are. A run of such
//! rows copies as one block, so rows that repeat double with each copy:
//! one row drawn, then two, four and eight copied.

use super::scroll::band_hash;
use super::{Pass, View};
use crate::renderer::canvas::Span;
use crate::renderer::term::Addressing;
use crate::renderer::{Glyph, Optimizations};

/// The widest sideways move a row is copied with.
const MAX_OFFSET: usize = 8;

/// The longest period a repeating row is copied across with.
const MAX_PERIOD: usize = 16;

impl Pass<'_> {
    /// Whether this frame copies rows, and the hashes it finds them by. A
    /// rectangle's corners are the screen's, so a band, whose first row may
    /// be any of the screen's, copies nothing.
    pub(super) fn prepare_copies(&mut self) -> bool {
        if !self.term.caps.has(Optimizations::RECT) || self.term.band() {
            return false;
        }
        if !self.painted() {
            return false;
        }
        let (w, h) = (self.w(), self.h());
        let mut hashes = std::mem::take(&mut self.scratch.copy_hashes);
        hashes.clear();
        let shown = self.term.shown.view();
        hashes.extend((0..h).map(|y| {
            let row = y * w..(y + 1) * w;
            (band_hash(&shown, row.clone()), band_hash(self.next, row))
        }));
        self.scratch.copy_hashes = hashes;
        true
    }

    /// Whether every cell is painted. On a screen shared with other writers
    /// a canvas may leave some alone, and what those show is not known.
    fn painted(&self) -> bool {
        self.term.addressing != Addressing::Shared || !self.next.glyphs.contains(&Glyph::UNKNOWN)
    }

    /// Row `y` now shows what it should.
    pub(super) fn copied_or_drawn(&mut self, y: usize) {
        let hashes = &mut self.scratch.copy_hashes[y];
        hashes.0 = hashes.1;
    }

    /// What row `r` shows once the rows above `y` are drawn. Those may still
    /// wait in the batch, which leaves the terminal model behind them.
    fn showing(&self, y: usize, r: usize) -> View<'_> {
        if r < y {
            View {
                glyphs: self.next.glyphs,
                pens: self.next.pens,
            }
        } else {
            self.term.shown.view()
        }
    }

    /// Whether row `from` shows what is painted on row `r` once the rows
    /// above `y` are drawn.
    fn row_shows(&self, y: usize, r: usize, from: usize) -> bool {
        let w = self.w();
        let shown = self.showing(y, from);
        let (to, from) = (r * w..(r + 1) * w, from * w..(from + 1) * w);
        self.next.glyph_words(to.clone()) == shown.glyph_words(from.clone())
            && self.next.pen_words(to) == shown.pen_words(from)
    }

    /// Copy row `y`, and the rows after it that the same block carries,
    /// from rows the terminal shows, when that costs less than drawing
    /// them. Returns the columns of row `y` still to draw, `None` when it
    /// copied nothing.
    pub(super) fn copy_rows(&mut self, y: usize, span: Span) -> Option<Span> {
        let (w, h) = (self.w(), self.h());
        let want = self.scratch.copy_hashes[y].1;
        // The source block that carries the most rows from `y` on.
        let mut best: Option<(usize, usize)> = None;
        for from in (0..h).filter(|&r| r != y && self.scratch.copy_hashes[r].0 == want) {
            if !self.row_shows(y, y, from) {
                continue;
            }
            let mut rows = 1;
            while y + rows < h
                && from + rows < h
                && self.scratch.copy_hashes[from + rows].0 == self.scratch.copy_hashes[y + rows].1
                && self.row_shows(y, y + rows, from + rows)
            {
                rows += 1;
            }
            if best.is_none_or(|(_, most)| rows > most) {
                best = Some((from, rows));
            }
        }
        if let Some((from, rows)) = best {
            let saved: usize = (y..y + rows)
                .filter(|&r| self.damage[r].changed() || r == y)
                .map(|r| self.repaint_cost(r))
                .sum();
            let copy = self
                .term
                .copy((from, 0), (from + rows - 1, w - 1), (y, 0))
                .encoded_len();
            if saved > copy {
                self.flush();
                self.term
                    .copy_rect(&mut self.o, (from, 0), (from + rows - 1, w - 1), (y, 0));
                for r in y..y + rows {
                    self.damage[r] = Span::CLEAN;
                    self.copied_or_drawn(r);
                }
                return Some(Span::CLEAN);
            }
        }
        self.copy_shifted(y, span).or_else(|| self.copy_periodic(y))
    }

    /// Draw one period of a row that repeats every few columns, and copy
    /// it across the row, doubling with each copy, when that costs less
    /// than drawing the row. Returns the columns left to draw.
    fn copy_periodic(&mut self, y: usize) -> Option<Span> {
        let w = self.w();
        let row = y * w;
        let (glyphs, pens) = (
            self.next.glyph_words(row..row + w),
            self.next.pen_words(row..row + w),
        );
        // A single repeated scalar is REP's; a period starts a glyph.
        if glyphs[1..] == glyphs[..w - 1] && pens[1..] == pens[..w - 1] {
            return None;
        }
        let p = (2..=MAX_PERIOD.min(w / 4))
            .find(|&p| glyphs[p..] == glyphs[..w - p] && pens[p..] == pens[..w - p])?;
        if self.next.glyphs[row + p].is_continuation() {
            return None;
        }
        let whole = w / p * p;
        let mut copies = 0;
        let mut have = p;
        while have < whole {
            let n = have.min(whole - have);
            copies += self.term.copy((y, 0), (y, n - 1), (y, have)).encoded_len();
            have += n;
        }
        let period = Span {
            lo: 0,
            hi: p as u16,
        };
        let drawn = super::diff::MOVE + p * 4;
        if drawn + copies >= self.repaint_cost(y) {
            return None;
        }
        self.render_row(y as u16, period);
        self.flush();
        let mut have = p;
        while have < whole {
            let n = have.min(whole - have);
            self.term
                .copy_rect(&mut self.o, (y, 0), (y, n - 1), (y, have));
            have += n;
        }
        (whole < w)
            .then_some(Span {
                lo: whole as u16,
                hi: w as u16,
            })
            .or(Some(Span::CLEAN))
    }

    /// Copy row `y`, and the rows below that slant alike, from the row
    /// above it moved `k` columns sideways, as a pattern drawn on a slant
    /// is. Returns the columns of row `y` left to draw.
    fn copy_shifted(&mut self, y: usize, span: Span) -> Option<Span> {
        let (w, h) = (self.w(), self.h());
        // Whole rows only: in place, a shift of the row prices better.
        let (lo, hi) = (0, w);
        if y == 0 || w < 4 * MAX_OFFSET {
            return None;
        }
        // Painted `x` of row `r` is shown on row `r - up` at `x + k`.
        let lands = |r: usize, up: usize, k: isize| {
            let shown = self.showing(y, r - up);
            let n = k.unsigned_abs();
            let (row, src) = (r * w, (r - up) * w);
            let (to, from) = if k > 0 {
                (row + lo..row + hi - n, src + lo + n..src + hi)
            } else {
                (row + lo + n..row + hi, src + lo..src + hi - n)
            };
            let starts =
                |planes: &[Glyph], i: usize, end: usize| i == end || !planes[i].is_continuation();
            starts(shown.glyphs, from.start, src + w)
                && starts(shown.glyphs, from.end, src + w)
                && starts(self.next.glyphs, to.start, row + w)
                && starts(self.next.glyphs, to.end, row + w)
                && self.next.glyph_words(to.clone()) == shown.glyph_words(from.clone())
                && self.next.pen_words(to) == shown.pen_words(from)
        };
        let up = 1;
        let k = (1..=MAX_OFFSET as isize)
            .flat_map(|k| [k, -k])
            .find(|&k| lands(y, up, k))?;
        let mut rows = 1;
        while y + rows < h && lands(y + rows, up, k) {
            rows += 1;
        }
        let n = k.unsigned_abs();
        let (from_left, to_left, left) = if k > 0 {
            (
                lo + n,
                lo,
                Span {
                    lo: (hi - n) as u16,
                    hi: hi as u16,
                },
            )
        } else {
            (
                lo,
                lo + n,
                Span {
                    lo: lo as u16,
                    hi: (lo + n) as u16,
                },
            )
        };
        let width = hi - lo - n;
        let copy = self
            .term
            .copy(
                (y - up, from_left),
                (y - up + rows - 1, from_left + width - 1),
                (y, to_left),
            )
            .encoded_len();
        // The copy, and a move and the cells it leaves on each row.
        let after = copy + rows * (super::diff::MOVE + 4 * n);
        // Drawing may instead erase a row's blanks and draw only the rest.
        let before: usize = (y..y + rows)
            .map(|r| {
                let drawn = super::diff::Cells::of(self.next, r * w + lo..r * w + hi)
                    .drawn_bytes(Glyph::SPACE.0, crate::renderer::Pen::DEFAULT.0);
                self.repaint_cost(r).min(super::diff::MOVE + 4 + drawn)
            })
            .sum();
        if after >= before {
            return None;
        }
        self.flush();
        self.term.copy_rect(
            &mut self.o,
            (y - up, from_left),
            (y - up + rows - 1, from_left + width - 1),
            (y, to_left),
        );
        for damage in &mut self.damage[y + 1..y + rows] {
            (damage.lo, damage.hi) = if damage.changed() {
                (damage.lo.min(span.lo), damage.hi.max(span.hi))
            } else {
                (span.lo, span.hi)
            };
        }
        Some(left)
    }
}
