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

use super::super::{Glyph, Pen};
use super::Pass;
use super::diff::{Cells, Drawn, MOVE, Price, cost_between, last_difference};
use crate::ansi::screen::{Dch, Ich};
use crate::renderer::Optimizations;

/// The widest shift tried.
const MAX_SHIFT: usize = 64;

/// The fewest bytes a shift writes: `CSI @` or `CSI P`.
const MIN_SHIFT: usize = 3;

/// The bytes of an erase to the end of the row, `CSI K`.
const ERASE: usize = 3;

/// The most shifts priced per row.
const MAX_CANDIDATES: usize = 4;

impl Pass<'_> {
    /// Shift the rest of row `y`, whose changes lie in `a..hi` from the
    /// first at `a`, when that leaves less to draw. Returns, when it shifted, the columns the shift
    /// lined up, which need no look.
    ///
    /// An insert of `k` at the first change `a` carries each cell shown from
    /// `a` on `k` columns right, and a delete brings each from `a + k` to
    /// `k` columns left, so the shifts worth pricing are where a cell
    /// carried lands on its match: two masks of a word each. Each is priced
    /// against drawing the row as it is, in a race that stops every price
    /// once a cheaper one is done.
    pub(super) fn shift_row(&mut self, y: u16, a: usize, hi: usize) -> Option<Range<usize>> {
        let caps = self.term.caps;
        let (ich, dch) = (caps.has(Optimizations::ICH), caps.has(Optimizations::DCH));
        let w = self.w();
        let row = usize::from(y) * w;
        let shown = &self.term.shown;
        if !(ich || dch) || hi - a < 4 || shown.glyphs[row + a].is_continuation() {
            return None;
        }
        let (next, shown) = (
            Cells::of(self.next, row..row + w),
            Cells::of(shown, row..row + w),
        );
        // A default blank lines up with every other one, so each shift is
        // found by the first cell from `a` that is not one: the shown cell an
        // insert carries, and the painted cell a delete must bring.
        let anchor = |cells: Cells| {
            let x = a + cells.get(a..hi).leading(Glyph::SPACE.0, Pen::DEFAULT.0);
            (x + 1 < hi && !Glyph(cells.glyph(x)).is_continuation()).then_some(x)
        };
        // Bit `k - 1` of each: shift `k` lands the anchor on its match.
        let lands = |from: Cells, to: Cells, x: usize| {
            to.get(x + 1..(x + 1 + MAX_SHIFT).min(hi))
                .matching(from.glyph(x), from.pen(x))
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
        let end = last_difference(self.next, &self.term.shown, row + a, row + hi) - row;
        if end <= a + 2 {
            return None;
        }
        // Only a landing short of the last change lines anything up.
        let short = |at: Option<usize>| {
            at.filter(|&x| x + 1 < end).map_or(0, |x| {
                1u64.checked_shl((end - x - 1) as u32)
                    .map_or(u64::MAX, |bit| bit - 1)
            })
        };
        inserts &= short(at_insert);
        deletes &= short(at_delete);
        if inserts | deletes == 0 {
            return None;
        }
        // Drawing the changes as they are, which a shift has to beat with at
        // least its own sequence.
        if cost_between(next.get(a..end), shown.get(a..end), MOVE, MIN_SHIFT) <= MIN_SHIFT {
            return None;
        }
        let starts_glyph = |x: usize| x >= w || !Glyph(shown.glyph(x)).is_continuation();
        // A shift saves at most what it lines up, and one cell never pays
        // for the sequence: the cell after the anchor must line up too.
        // Content that lines up later is another shift's.
        let aligned = |from: Cells, x: usize, to: Cells, y: usize| {
            x < w && y < w && from.holds(x, to.glyph(y), to.pen(y))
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
                (shifts[found], found) = (k as isize, found + 1);
            }
            if let Some(x) = at_delete
                && found < MAX_CANDIDATES
                && deletes >> bit & 1 == 1
                && starts_glyph(a + k)
                && aligned(next, x + 1, shown, x + k + 1)
            {
                (shifts[found], found) = (-(k as isize), found + 1);
            }
            inserts &= !(1 << bit);
            deletes &= !(1 << bit);
        }
        if found == 0 || !self.term.known(row + a..row + w) {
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
        let tail = w - widest(-1);
        let opened = Opened {
            head: next
                .get(a..a + widest(1))
                .drawn_mask(Glyph::SPACE.0, Pen::DEFAULT.0),
            tail: next.get(tail..w).drawn_mask(Glyph::SPACE.0, Pen::DEFAULT.0),
            tail_start: tail,
        };
        let mut race = [None; 1 + MAX_CANDIDATES];
        for (slot, &k) in race[1..].iter_mut().zip(&shifts[..found]) {
            *slot = Some((shifted(next, shown, a, k, &opened), k));
        }
        // Drawing the row as it is may end by erasing a tail of default
        // blanks, which needs no pen change, where that costs less than
        // drawing what changed in it.
        let tail = self.blank_tail(row).filter(|&(_, pen)| pen == Pen::DEFAULT);
        let plain = match tail.map(|(from, _)| from.max(a)) {
            Some(t) if t < end && self.term.known(row + t..row + w) => {
                let erase = cost_between(next.get(t..end), shown.get(t..end), MOVE, ERASE);
                Price::new(next.get(a..t), shown.get(a..t), MOVE, erase.min(ERASE))
            }
            _ => Price::new(next.get(a..end), shown.get(a..end), MOVE, 0),
        };
        race[0] = Some((plain, 0));
        let (shift, first) = cheapest(&mut race[..=found]);
        if shift == 0 {
            return None;
        }
        self.flush();
        let n = shift.unsigned_abs();
        // The shifted cells line up from where they land to the first one
        // the price found changed.
        let clean = match shift {
            1.. => {
                self.term.insert_chars(&mut self.o, a, y, n);
                a + n..first.map_or(w, |x| a + n + x)
            }
            _ => {
                self.term.delete_chars(&mut self.o, a, y, n);
                a..first.map_or(w - n, |x| a + x)
            }
        };
        Some(clean)
    }
}

/// The cells a shift of row opens: inserts at the shift's column, deletes
/// at the row's end.
struct Opened<'a> {
    head: Drawn<'a>,
    tail: Drawn<'a>,
    tail_start: usize,
}

/// The price of drawing the rest of a row from column `a` after shifting
/// it by `shift`: the shift itself, the bytes drawn over the default blanks
/// it opens, and what still differs from the shifted row.
fn shifted<'a>(
    next: Cells<'a>,
    shown: Cells<'a>,
    a: usize,
    shift: isize,
    opened: &Opened<'_>,
) -> Price<'a> {
    let w = next.len();
    let n = shift.unsigned_abs();
    if shift > 0 {
        // Opened at `a..a + n`, where the cursor stays: its drawn cells are
        // reached from `a` and crossed between; the rest comes from
        // `a..w - n`, and is reached from past the last of them.
        let head = &opened.head;
        let (fixed, gap) = match head.ends(0..n) {
            Some(ends) => (
                ends.start.min(MOVE) + head.bytes(0..n) + head.gaps(0..n, MOVE),
                n - ends.end,
            ),
            None => (0, n),
        };
        let fixed = Ich::new(n as u16).map_or(0, Ich::encoded_len) + fixed;
        Price::new(next.get(a + n..w), shown.get(a..w - n), MOVE, fixed).with_gap(gap)
    } else {
        // `a..w - n` comes from `a + n..w`, reached from `a`, where the
        // cursor stays; `w - n..w` opens, and takes a move to reach.
        let tail = w - opened.tail_start;
        let cells = tail - n..tail;
        let drawn = opened.tail.bytes(cells.clone());
        let fixed = Dch::new(n as u16).map_or(0, Dch::encoded_len)
            + drawn
            + if drawn > 0 {
                MOVE + opened.tail.gaps(cells, MOVE)
            } else {
                0
            };
        Price::new(next.get(a..w - n), shown.get(a + n..w), MOVE, fixed).with_gap(0)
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
