//! Pricing what drawing cells takes, closer than their count: with the pen
//! they are drawn in, and runs at what repeating or erasing them costs.

use std::ops::Range;

use super::Pass;
use super::diff::{Cell, MOVE, glyph_bytes};
use crate::renderer::{Glyph, Optimizations, Pen};

/// About the bytes that repeat a glyph with `REP`, or erase a run of blanks.
pub(super) const REPEAT: usize = 5;

/// About the bytes a change to or from a pen kept in a table takes.
const PEN: usize = 12;

/// The bytes drawing a row takes so far, and where that leaves the terminal:
/// its pen, and how many of the bytes the row holds are behind the cursor.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Tally {
    pub cost: usize,
    pen: Pen,
    /// `None` before anything is drawn.
    at: Option<usize>,
}

impl Tally {
    /// The bytes drawn since `earlier`.
    #[inline]
    pub fn since(&self, earlier: &Self) -> usize {
        self.cost - earlier.cost
    }
}

impl Pass<'_> {
    /// Nothing drawn, from the terminal's pen.
    pub(super) fn tally(&self) -> Tally {
        Tally {
            cost: 0,
            pen: self.term.pen.unwrap_or_default(),
            at: None,
        }
    }

    /// Add drawing `bytes` of `glyph` in `pen`, past `at` bytes the row holds
    /// before them, to `tally`: the shorter way over the gap before, and the
    /// change of pen.
    #[inline]
    pub(super) fn draw(&self, tally: &mut Tally, Cell(glyph, pen): Cell, at: usize, bytes: usize) {
        tally.cost += tally.at.map_or(MOVE, |from| (at - from).min(MOVE)) + bytes;
        tally.at = Some(at + bytes);
        // A blank is drawn with any pen that looks like it there.
        if tally.pen != pen && !(glyph == Glyph::SPACE && tally.pen.on_blank() == pen) {
            tally.cost += self.pen_cost(tally.pen, pen);
            tally.pen = pen;
        }
    }

    /// About the bytes drawing the changed cells of row `y` within `cols`
    /// takes.
    ///
    /// A row found to copy is priced once, so this counts more closely than
    /// [`repaint_cost`](Self::repaint_cost), which prices every row that
    /// may scroll.
    pub(super) fn redraw_cost(&self, y: usize, cols: Range<usize>) -> usize {
        let row = self.over(y, y, cols);
        let rep = self.term.caps.has(Optimizations::REP);
        let mut tally = self.tally();
        let (mut x, mut at) = (0, 0);
        while x < row.len() {
            let cell = row.next.cell(x);
            let once = self.glyph_len(cell.0);
            if row.shown.cell(x) == cell {
                at += once;
                x += 1;
                continue;
            }
            let run = (x..row.len())
                .take_while(|&x| row.next.cell(x) == cell && row.shown.cell(x) != cell)
                .count();
            let bytes = if cell.0 == Glyph::SPACE || rep && cell.0.cluster_index().is_none() {
                (once * run).min(once + REPEAT)
            } else {
                once * run
            };
            self.draw(&mut tally, cell, at, bytes);
            at += bytes;
            x += run;
        }
        tally.cost
    }

    /// The bytes `glyph` takes.
    #[inline]
    pub(super) fn glyph_len(&self, glyph: Glyph) -> usize {
        match glyph.cluster_index() {
            Some(index) => self.o.clusters.get(index).len(),
            None => glyph_bytes(glyph),
        }
    }

    /// About the bytes the change from pen `from` to `to` takes.
    pub(super) fn pen_cost(&self, from: Pen, to: Pen) -> usize {
        if from.in_table() || to.in_table() {
            return PEN;
        }
        let profile = self.term.caps.profile;
        from.reduced(profile).cost_to(to.reduced(profile))
    }
}
