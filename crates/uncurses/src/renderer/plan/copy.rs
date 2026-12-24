//! Copying rows the terminal already shows instead of drawing them.
//!
//! A frame often repeats itself: rows of one pattern, a pane drawn twice,
//! a row that is the one above it moved over. Where the terminal offers
//! rectangular editing, a changed row whose cells some row already shows,
//! drawn earlier this frame or left as it was, is copied there with one
//! `DECCRA`, which leaves the cursor and the pen as they are. A run of such
//! rows copies as one block, so rows that repeat double with each copy:
//! one row drawn, then two, four and eight copied.

use std::ops::Range;

use super::Pass;
use super::diff::{Cells, MOVE};
use super::routes::Goal;
use crate::renderer::canvas::Span;
use crate::renderer::term::{Addressing, Block, Moved, moved};
use crate::renderer::{Glyph, Optimizations};

/// The widest sideways move a row is copied with.
const MAX_OFFSET: usize = 8;

/// The longest period a repeating row is copied across with.
const MAX_PERIOD: usize = 16;

/// The bytes a row takes to draw at the least for a copy that leaves some
/// of it to be looked for: about a move and what the copy opens on it, and
/// its share of the copy.
const LEAST: usize = 16;

impl Pass<'_> {
    /// Whether this frame copies rows, once the hashes it finds them by are
    /// taken: rows wait in the batch while those below them are weighed. A
    /// rectangle's corners are the screen's, so a band, whose first row may
    /// be any of the screen's, copies nothing.
    pub(super) fn prepare_copies(&mut self) -> bool {
        let copies = self.term.caps.has(Optimizations::RECT) && !self.term.band() && self.painted();
        if copies {
            for y in 0..self.h() {
                self.painted_hash(y);
                self.note_showing(y);
            }
        }
        copies
    }

    /// Row `y` shows what the terminal model holds.
    pub(super) fn note_showing(&mut self, y: usize) {
        self.scratch.facts.showing[y] = self.shown_hash(y);
    }

    /// Row `y` is drawn, or waits in the batch, as it is painted.
    pub(super) fn note_drawn(&mut self, y: usize) {
        self.scratch.facts.showing[y] = self.painted_hash(y);
    }

    /// Whether every cell is painted. On a screen shared with other writers
    /// a canvas may leave some alone, and what those show is not known.
    fn painted(&self) -> bool {
        self.term.addressing != Addressing::Shared || !self.next.glyphs.contains(&Glyph::UNKNOWN)
    }

    /// What columns `cols` of row `from` show once the rows above `y` are
    /// drawn. Those may still wait in the batch, which leaves the terminal
    /// model behind them.
    fn showing(&self, y: usize, from: usize, cols: Range<usize>) -> Cells<'_> {
        let row = self.over(from, from, cols);
        if from < y { row.next } else { row.shown }
    }

    /// Copy row `y`, and the rows after it that the same block carries,
    /// from rows the terminal shows, when that costs less than drawing
    /// them. The damage of those rows is then what is still to draw.
    pub(super) fn copy_rows(&mut self, y: usize) {
        // Other copies leave parts of each row to draw, so only a row that
        // takes more than those is looked at for one.
        let _copied = self.copy_whole(y)
            || self.repaint_cost(y) >= LEAST && (self.copy_shifted(y) || self.copy_periodic(y));
    }

    /// Copy `block` to `to` if that costs less than `saved`, and set the
    /// damage of the rows it lands on to what it leaves to draw.
    fn copy_block(&mut self, block: &Block, to: (usize, usize), saved: usize) -> bool {
        let pays = self.term.copy(block, to).encoded_len() < saved;
        if pays {
            self.flush(Goal::ANYWHERE);
            self.term.copy_rect(&mut self.o, block, to);
            let rows = to.0..to.0 + block.rows.len();
            self.look_again(rows.clone());
            rows.for_each(|y| self.note_showing(y));
        }
        pays
    }

    /// Copy the block of rows shown that carries the most rows from `y` on.
    fn copy_whole(&mut self, y: usize) -> bool {
        let (w, h) = (self.w(), self.h());
        let (painted, showing) = (&self.scratch.facts.painted, &self.scratch.facts.showing);
        // By hash, then in full: hashes may collide.
        let carries = |r: usize, from: usize| {
            showing[from] == painted[r] && self.showing(y, from, 0..w) == self.row(r).next
        };
        let mut best: Option<(usize, usize)> = None;
        for from in (0..h).filter(|&from| from != y && showing[from] == painted[y]) {
            let most = h - y.max(from);
            let rows = (0..most).take_while(|&r| carries(y + r, from + r)).count();
            if rows > best.map_or(0, |(_, most)| most) {
                best = Some((from, rows));
            }
        }
        let Some((from, rows)) = best else {
            return false;
        };
        let saved: usize = (y..y + rows).map(|r| self.redraw_cost(r, 0..w)).sum();
        // A row right below the last one drawn is hardly a move away, and
        // a copy leaves the cursor above it, so the move is not saved.
        self.copy_block(
            &Block {
                rows: from..from + rows,
                cols: 0..w,
            },
            (y, 0),
            saved.saturating_sub(MOVE),
        )
    }

    /// Copy row `y`, and the rows below that slant alike, from the row
    /// above it moved some columns sideways, as a pattern drawn on a slant
    /// is.
    fn copy_shifted(&mut self, y: usize) -> bool {
        let (w, h) = (self.w(), self.h());
        // Whole rows only: in place, a shift of the row prices better.
        if y == 0 || w < 4 * MAX_OFFSET {
            return false;
        }
        let whole = |cells: Cells, cols: &Range<usize>| {
            [cols.start, cols.end]
                .iter()
                .all(|&x| x == w || !cells.cell(x).0.is_continuation())
        };
        // Whether row `r` is the row above it moved by `by` columns.
        let slants = |r: usize, by: isize| {
            let Moved { from, to, .. } = moved(&(0..w), by);
            let (shown, next) = (self.showing(y, r - 1, 0..w), self.row(r).next);
            whole(shown, &from) && whole(next, &to) && next.get(to) == shown.get(from)
        };
        // One cell of the row rules out most of the moves.
        let next = self.row(y).next;
        let x = next.telling(MAX_OFFSET..w - MAX_OFFSET);
        let near = self.showing(y, y - 1, x - MAX_OFFSET..x + MAX_OFFSET + 1);
        let lands = near.matching(next.cell(x));
        let Some(by) = (1..=MAX_OFFSET as isize)
            .flat_map(|by| [by, -by])
            .filter(|by| lands >> by.wrapping_add_unsigned(MAX_OFFSET) & 1 == 1)
            .find(|&by| slants(y, by))
        else {
            return false;
        };
        let rows = (y..h).take_while(|&r| slants(r, by)).count();
        let Moved { from, to, .. } = moved(&(0..w), by);
        // It leaves a move and the columns it opens on each row.
        let left = rows * (MOVE + 4 * by.unsigned_abs());
        let drawn: usize = (y..y + rows).map(|r| self.redraw_cost(r, 0..w)).sum();
        self.copy_block(
            &Block {
                rows: y - 1..y - 1 + rows,
                cols: from,
            },
            (y, to.start),
            drawn.saturating_sub(left),
        )
    }

    /// Draw one period of a row that repeats every few columns, and copy
    /// it across the row, doubling with each copy, when that costs less
    /// than drawing the row.
    fn copy_periodic(&mut self, y: usize) -> bool {
        let w = self.w();
        let row = self.row(y).next;
        let most = MAX_PERIOD.min(w / 4);
        if most < 2 {
            return false;
        }
        // One cell of the row rules out most of the periods.
        let x = row.telling(0..w - most);
        let again = row.get(x..x + most + 1).matching(row.cell(x));
        let repeats = |&p: &usize| again >> p & 1 == 1 && row.get(p..w) == row.get(0..w - p);
        // A single repeated scalar is REP's; a period starts a glyph.
        let period = (1..=most).find(repeats).filter(|&p| p > 1);
        let Some(p) = period.filter(|&p| !row.cell(p).0.is_continuation()) else {
            return false;
        };
        let whole = w / p * p;
        // Each copy takes what the last ones left, as far as it reaches.
        let copies = std::iter::successors(Some(p), |have| Some(have * 2))
            .take_while(|&have| have < whole)
            .map(|have| (Block::row(y, 0..have.min(whole - have)), (y, have)));
        let copied: usize = (copies.clone())
            .map(|(block, to)| self.term.copy(&block, to).encoded_len())
            .sum();
        if self.redraw_cost(y, 0..p) + copied >= self.redraw_cost(y, 0..w) {
            return false;
        }
        let first = Span {
            lo: 0,
            hi: p as u16,
        };
        self.render_row(y, first);
        self.flush(Goal::ANYWHERE);
        for (block, to) in copies {
            self.term.copy_rect(&mut self.o, &block, to);
        }
        self.look_again(y..y + 1);
        true
    }
}
