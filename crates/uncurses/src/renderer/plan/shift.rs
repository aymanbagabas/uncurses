//! Shifting the rest of a row instead of repainting it.
//!
//! Typing into a line of an editor, or deleting from one, moves everything
//! after the cursor sideways. Repainting writes every moved cell; the
//! terminal can move them itself with `ICH`, which opens blanks and pushes
//! the rest of the row right, or `DCH`, which removes cells and pulls the
//! rest left. Before a changed row is drawn, the pass looks for a shift
//! that leaves fewer cells to draw, prices both ways exactly enough to
//! choose, and shifts the row in the terminal model; drawing then writes
//! only what still differs.

use std::ops::Range;

use super::super::lanes::below;
use super::Pass;
use super::diff::{Cell, Cells, Drawn, MOVE, Pair, Price};
use super::rows::erase_rest;
use crate::ansi::screen::{Dch, Ich};
use crate::renderer::Optimizations;
use crate::renderer::term::{EditOp, Moved, moved};

/// The widest shift tried.
const MAX_SHIFT: usize = 64;

/// The fewest bytes a shift writes: `CSI @` or `CSI P`.
const MIN_SHIFT: usize = 3;

/// The most shifts priced per row.
const MAX_CANDIDATES: usize = 4;

impl Pass<'_> {
    /// Shift the rest of row `y`, whose changes lie in `a..hi` from the
    /// first at `a`, when that leaves less to draw. Returns, when it shifted,
    /// the columns the shift lined up, which need no look.
    ///
    /// An insert of `k` at the first change `a` carries each cell shown from
    /// `a` on `k` columns right, and a delete brings each from `a + k` to
    /// `k` columns left, so the shifts worth pricing are where a cell
    /// carried lands on its match: two masks of a word each. Each is priced
    /// against drawing the row as it is, in a race that stops every price
    /// once a cheaper one is done.
    pub(super) fn shift_row(&mut self, y: usize, a: usize, hi: usize) -> Option<Range<usize>> {
        let caps = self.term.caps;
        let (ich, dch) = (caps.has(Optimizations::ICH), caps.has(Optimizations::DCH));
        let w = self.w();
        let row = self.row(y);
        let Pair { next, shown } = row;
        if !(ich || dch) || hi - a < 4 || shown.cell(a).0.is_continuation() {
            return None;
        }
        // A default blank lines up with every other one, so each shift is
        // found by the first cell from `a` that is not one: the shown cell an
        // insert carries, and the painted cell a delete must bring.
        let anchor = |cells: Cells| {
            let x = a + cells.get(a..hi).leading(Cell::BLANK);
            (x + 1 < hi && !cells.cell(x).0.is_continuation()).then_some(x)
        };
        // Bit `k - 1` of each: shift `k` lands the anchor on its match.
        let lands = |from: Cells, to: Cells, x: usize| {
            to.get(x + 1..(x + 1 + MAX_SHIFT).min(hi))
                .matching(from.cell(x))
        };
        let (at_insert, at_delete) = (anchor(shown), anchor(next));
        let mut inserts = match at_insert {
            Some(x) if ich => lands(shown, next, x),
            _ => 0,
        };
        let mut deletes = match at_delete {
            Some(x) if dch => lands(next, shown, x),
            _ => 0,
        };
        // Most changed rows end here, before any scan for their last change.
        if inserts | deletes == 0 {
            return None;
        }
        let end = a + row.get(a..hi).last_change();
        if end <= a + 2 {
            return None;
        }
        // Only a landing short of the last change lines anything up.
        let short = |at: Option<usize>| below(at.map_or(0, |x| end.saturating_sub(x + 1)));
        inserts &= short(at_insert);
        deletes &= short(at_delete);
        if inserts | deletes == 0 {
            return None;
        }
        // Drawing the changes as they are, which a shift has to beat with at
        // least its own sequence.
        if row.get(a..end).cost_within(MIN_SHIFT) <= MIN_SHIFT {
            return None;
        }
        let starts_glyph = |x: usize| x >= w || !shown.cell(x).0.is_continuation();
        // A shift saves at most what it lines up, and one cell never pays
        // for the sequence: the cell after the anchor must line up too.
        // Content that lines up later is another shift's.
        let aligned = |from: Cells, x: usize, to: Cells, y: usize| {
            x < w && y < w && from.cell(x) == to.cell(y)
        };
        let mut shifts = [0isize; MAX_CANDIDATES];
        let mut found = 0;
        while found < MAX_CANDIDATES && (inserts | deletes) != 0 {
            let bit = (inserts | deletes).trailing_zeros();
            let k = bit as usize + 1;
            // A shift must not split a wide glyph at either edge.
            if let Some(x) = at_insert
                && inserts >> bit & 1 == 1
                && starts_glyph(w - k)
                && aligned(next, x + k + 1, shown, x + 1)
            {
                (shifts[found], found) = (-(k as isize), found + 1);
            }
            if let Some(x) = at_delete
                && found < MAX_CANDIDATES
                && deletes >> bit & 1 == 1
                && starts_glyph(a + k)
                && aligned(next, x + 1, shown, x + k + 1)
            {
                (shifts[found], found) = (k as isize, found + 1);
            }
            inserts &= !(1 << bit);
            deletes &= !(1 << bit);
        }
        if found == 0 || !self.owned(y * w + a..y * w + w) {
            return None;
        }
        // The cells inserts open are a prefix of the row from `a`, and those
        // deletes open a suffix of it: one mask each, as long as the widest
        // shift, prices them all.
        let widest = |sign: isize| {
            shifts[..found]
                .iter()
                .filter(|&&k| k.signum() == sign)
                .map(|k| k.unsigned_abs())
                .max()
                .unwrap_or(0)
        };
        let tail = w - widest(1);
        let opened = Opened {
            head: next.get(a..a + widest(-1)).drawn(Cell::BLANK),
            tail: next.get(tail..w).drawn(Cell::BLANK),
            tail_start: tail,
        };
        let mut race = [None; 1 + MAX_CANDIDATES];
        for (slot, &by) in race[1..].iter_mut().zip(&shifts[..found]) {
            *slot = Some((shifted(row, a, by, &opened), by));
        }
        // Drawing the row as it is may end by erasing a tail of default
        // blanks, which needs no pen change, where that costs less than
        // drawing what changed in it.
        let tail = self
            .blank_tail(y)
            .filter(|&(_, pen)| Cell::blank(pen) == Cell::BLANK);
        let plain = match tail.map(|(from, _)| from.max(a)) {
            Some(t) if t < end && self.owned(y * w + t..y * w + w) => {
                let erase = row.get(t..end).cost_within(erase_rest());
                Price::new(row.get(a..t), erase.min(erase_rest()))
            }
            _ => Price::new(row.get(a..end), 0),
        };
        race[0] = Some((plain, 0));
        let (shift, first) = cheapest(&mut race[..=found]);
        if shift == 0 {
            return None;
        }
        // The shifted cells line up from where they land to the first one
        // the price found changed.
        let to = moved(&(a..w), shift).to;
        self.edit(a, y, EditOp::Shift(shift));
        Some(to.start..first.map_or(to.end, |x| to.start + x))
    }
}

/// The cells a shift of a row opens: inserts at the shift's column, deletes
/// at the row's end.
struct Opened<'a> {
    head: Drawn<'a>,
    tail: Drawn<'a>,
    tail_start: usize,
}

/// The price of drawing the rest of `row` from column `a` after shifting it
/// `by`: the shift itself, the bytes drawn over the default blanks it
/// opens, and what still differs from the shifted row.
fn shifted<'a>(row: Pair<'a>, a: usize, by: isize, opened: &Opened<'_>) -> Price<'a> {
    let w = row.len();
    let n = by.unsigned_abs();
    let Moved { from, to, .. } = moved(&(a..w), by);
    let kept = Pair {
        next: row.next.get(to),
        shown: row.shown.get(from),
    };
    if by > 0 {
        // What stays is reached from `a`, where the cursor is; what opens
        // takes a move.
        let tail = w - opened.tail_start;
        let cells = tail - n..tail;
        let drawn = match opened.tail.bytes(cells.clone()) {
            0 => 0,
            bytes => MOVE + bytes + opened.tail.gaps(cells),
        };
        let delete = Dch::new(n as u16).map_or(0, |s| s.encoded_len());
        Price::new(kept, delete + drawn).with_gap(0)
    } else {
        // What opens starts at `a`, where the cursor is, and is crossed
        // between its drawn cells; what stays is reached from the last.
        let head = &opened.head;
        let (drawn, gap) = match head.ends(0..n) {
            Some(ends) => (
                ends.start.min(MOVE) + head.bytes(0..n) + head.gaps(0..n),
                n - ends.end,
            ),
            None => (0, n),
        };
        let insert = Ich::new(n as u16).map_or(0, |s| s.encoded_len());
        Price::new(kept, insert + drawn).with_gap(gap)
    }
}

/// The shift of the cheapest price in `race`, the first on a tie, and the
/// first cell that price found changed, raced: the price lowest so far
/// takes the next step until it is done.
fn cheapest(race: &mut [Option<(Price<'_>, isize)>]) -> (isize, Option<usize>) {
    loop {
        let (price, shift) = race
            .iter_mut()
            .flatten()
            .reduce(|best, entry| {
                if entry.0.cost() < best.0.cost() {
                    entry
                } else {
                    best
                }
            })
            .expect("the race has the unshifted row");
        if price.done() {
            return (*shift, price.first());
        }
        price.step();
    }
}
