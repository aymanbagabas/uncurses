//! What the rows of a frame hold, are to hold, and take to draw: what every
//! way to update them weighs, each worked out once.

use std::ops::Range;

use super::Pass;
use super::diff::{Cell, Cells, MOVE, Pair};
use super::routes::Goal;
use crate::ansi::screen::El;
use crate::renderer::canvas::Span;
use crate::renderer::term::{Addressing, Block, Shift, ShiftPlan};
use crate::renderer::{Glyph, Pen};

/// The bytes of an erase to the end of the row.
pub(super) fn erase_rest() -> usize {
    El::Right.encoded_len()
}

/// What a frame has worked out about its rows. Neither depends on the
/// terminal but the price, which goes with the damage it was taken from.
#[derive(Debug, Clone, Default)]
pub(crate) struct Facts {
    /// A hash of each painted row, or 0.
    pub(super) painted: Vec<u64>,
    /// While rows may be copied, a hash of what each shows once the rows
    /// above the one being drawn are.
    pub(super) showing: Vec<u64>,
    /// About the bytes repainting each row takes.
    prices: Vec<Option<u32>>,
}

impl Facts {
    /// Know nothing of a frame of `height` rows.
    pub fn clear(&mut self, height: usize) {
        self.painted.clear();
        self.painted.resize(height, 0);
        self.showing.resize(height, 0);
        self.prices.clear();
        self.prices.resize(height, None);
    }

    /// Row `y` shows something else, so its price is no longer known.
    pub fn forget_price(&mut self, y: usize) {
        self.prices[y] = None;
    }
}

impl Pass<'_> {
    /// Painted row `y`, over what it shows.
    #[inline(always)]
    pub(super) fn row(&self, y: usize) -> Pair<'_> {
        self.over(y, y, 0..self.w())
    }

    /// Columns `cols` of painted row `y`, over what row `from` shows there.
    #[inline(always)]
    pub(super) fn over(&self, y: usize, from: usize, cols: Range<usize>) -> Pair<'_> {
        let at = |y: usize| y * self.w() + cols.start..y * self.w() + cols.end;
        Pair {
            next: Cells::of(self.next, at(y)),
            shown: Cells::of(&self.term.shown, at(from)),
        }
    }

    /// The columns of row `y` that may differ, none where it did not change.
    pub(super) fn changed_cols(&self, y: usize) -> Range<usize> {
        let span = self.damage[y];
        if span.changed() {
            usize::from(span.lo)..usize::from(span.hi).min(self.w())
        } else {
            0..0
        }
    }

    /// Whether cell `x` of row `y` continues a wide glyph in either frame.
    #[inline(always)]
    pub(super) fn straddles(&self, y: usize, x: usize) -> bool {
        let i = y * self.w() + x;
        self.next.glyphs[i].is_continuation() || self.term.shown.glyphs[i].is_continuation()
    }

    /// Whether an edge of `block` splits a wide glyph, in what is shown or
    /// in what is painted.
    pub(super) fn cuts(&self, block: &Block) -> bool {
        let edges = [block.cols.start, block.cols.end];
        let inner = edges.into_iter().filter(|&x| x < self.w());
        inner
            .into_iter()
            .any(|x| block.rows.clone().any(|y| self.straddles(y, x)))
    }

    /// Whether the renderer may erase or move cells `range`: it owns the
    /// screen, or the terminal shows what it drew there and the next frame
    /// paints them too, so no writer the canvas left them to loses one.
    #[inline]
    pub(super) fn owned(&self, range: Range<usize>) -> bool {
        self.term.addressing != Addressing::Shared
            || self.term.known(range.clone())
                && !self.next.glyph_words(range).contains(&Glyph::UNKNOWN.0)
    }

    /// Whether every cell of `block` is [owned](Self::owned).
    #[inline]
    pub(super) fn owns(&self, block: &Block) -> bool {
        self.term.addressing != Addressing::Shared
            || (block.rows.clone()).all(|y| self.owned(block.cells(y, self.w())))
    }

    /// The look of painted row `y` when it is blanks of one look.
    pub(super) fn blank_row(&self, y: usize) -> Option<Pen> {
        let row = self.row(y).next;
        let Cell(glyph, pen) = (row.len() > 0).then(|| row.cell(row.len() - 1))?;
        (glyph == Glyph::SPACE && row.all(Cell::blank(pen))).then_some(pen)
    }

    /// Where row `y`'s trailing run of blanks in one erasable look starts,
    /// with that look.
    pub(super) fn blank_tail(&self, y: usize) -> Option<(usize, Pen)> {
        let row = self.row(y).next;
        let Cell(glyph, pen) = row.cell(row.len().checked_sub(1)?);
        (glyph == Glyph::SPACE && self.term.erasable(pen))
            .then(|| (row.len() - row.trailing(Cell::blank(pen)), pen))
    }

    /// About the bytes repainting row `y` takes: a move, and what differs.
    /// A row that is to be blank is at most a move and an erase, and one
    /// that did not change takes none.
    pub(super) fn repaint_cost(&mut self, y: usize) -> usize {
        if !self.damage[y].changed() {
            return 0;
        }
        if let Some(cost) = self.scratch.facts.prices[y] {
            return cost as usize;
        }
        let mut cost = self.row(y).cost();
        if cost > erase_rest() && self.blank_row(y).is_some_and(|pen| self.term.erasable(pen)) {
            cost = erase_rest();
        }
        self.scratch.facts.prices[y] = Some((MOVE + cost) as u32);
        MOVE + cost
    }

    /// A hash of what row `y` shows, kept from the frame that painted it
    /// where nothing changed the row since.
    pub(super) fn shown_hash(&mut self, y: usize) -> u64 {
        self.term.shown.hash(y).unwrap_or_else(|| {
            let hash = self.row(y).shown.hash();
            self.term.shown.keep_hash(y, hash);
            hash
        })
    }

    /// A hash of painted row `y`, which is what it shows unless it changed.
    pub(super) fn painted_hash(&mut self, y: usize) -> u64 {
        if self.scratch.facts.painted[y] == 0 {
            self.scratch.facts.painted[y] = if self.damage[y].changed() {
                self.row(y).next.hash()
            } else {
                self.shown_hash(y)
            };
        }
        self.scratch.facts.painted[y]
    }

    /// The painted hashes are those of what the rows show now, for the next
    /// frame to start from.
    pub(super) fn keep_hashes(&mut self) {
        for (y, &hash) in self.scratch.facts.painted.iter().enumerate() {
            if hash != 0 {
                self.term.shown.keep_hash(y, hash);
            }
        }
    }

    /// Set the damage of `rows` to what differs in them now, after the
    /// terminal moved or changed cells of theirs.
    pub(super) fn look_again(&mut self, rows: Range<usize>) {
        for y in rows {
            let row = self.row(y);
            let first = row.first_change();
            self.damage[y] = if first < row.len() {
                Span {
                    lo: first as u16,
                    hi: row.last_change() as u16,
                }
            } else {
                Span::CLEAN
            };
            self.scratch.facts.forget_price(y);
        }
    }

    /// Make `shift` as `plan` has it, after what the batch holds.
    pub(super) fn shift(&mut self, shift: &Shift, plan: ShiftPlan) {
        self.flush(Goal::ANYWHERE);
        self.term.shift(&mut self.o, shift, plan);
    }
}
