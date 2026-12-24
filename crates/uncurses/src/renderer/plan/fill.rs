//! Filling rectangles of one glyph instead of drawing them row by row.
//!
//! The side of a border, a scroll bar's track and the body of a dialog put
//! one glyph on row after row, and each row takes a move to get there and
//! the glyph. Where the terminal offers rectangular editing, one `DECFRA`
//! writes them all with the terminal's pen, and leaves the cursor alone.
//!
//! Text may lie on a fill: the body of a dialog is filled whole, and what
//! it says is drawn over it. So a rectangle is priced by what it spares
//! the rows it crosses: a row it finishes, all its drawing, and a row with
//! more to draw, the cells it covers. Only a cell that repeats down its
//! column over `MIN_ROWS` rows can start a rectangle, which keeps text that
//! changes everywhere from costing the search much.

use std::ops::Range;

use super::super::lanes::below;
use super::Pass;
use super::diff::{Cell, MOVE, Pair};
use super::tally::REPEAT;
use crate::renderer::term::{Block, Fill};
use crate::renderer::{Glyph, Optimizations, Pen};

/// The fewest rows a rectangle spans: on fewer, drawing in place or an
/// erase does as well.
const MIN_ROWS: usize = 3;

/// The most rectangles a frame prices.
const MAX_FILLS: usize = 64;

/// About the bytes an erase of a stretch of blanks takes.
const ERASE: usize = 4;

/// The most rectangles followed down the rows at once.
const MAX_OPEN: usize = 256;

/// The cells of the word at `from` before column `end`.
#[inline(always)]
fn before(end: usize, from: usize) -> u64 {
    below(end.saturating_sub(from).min(64))
}

impl Pass<'_> {
    /// Fill every rectangle that wants one glyph, where that takes fewer
    /// bytes than drawing it. With `copies`, the rows this frame may copy
    /// from rows the terminal shows are left to that.
    ///
    /// A rectangle's corners are the screen's, so a band is left alone.
    pub(super) fn fill_rectangles(&mut self, copies: bool) {
        if !self.term.caps.has(Optimizations::RECT) || self.term.band() {
            return;
        }
        let mut changes: Vec<usize> = (0..self.h()).map(|y| self.changes(y)).collect();
        if copies {
            let mut shown = self.scratch.facts.showing.clone();
            shown.sort_unstable();
            for (changes, painted) in changes.iter_mut().zip(&self.scratch.facts.painted) {
                if *changes > 0 && shown.binary_search(painted).is_ok() {
                    *changes = 0;
                }
            }
        }
        // A rectangle spans `MIN_ROWS` rows that each have more to draw.
        if !changes.windows(MIN_ROWS).any(|rows| !rows.contains(&0)) {
            return;
        }
        let mut fills = self.find_fills(&changes);
        if fills.is_empty() {
            return;
        }
        let mut gains: Vec<isize> = fills
            .iter()
            .map(|fill| self.fill_gain(fill, &changes))
            .collect();
        while let Some((at, &gain)) = gains.iter().enumerate().max_by_key(|&(_, gain)| *gain)
            && gain > 0
        {
            let fill = fills.swap_remove(at);
            gains.swap_remove(at);
            self.term.fill(&mut self.o, &fill);
            let rows = fill.block.rows;
            self.look_again(rows.clone());
            for y in rows.clone() {
                changes[y] = self.changes(y);
                if copies {
                    self.note_showing(y);
                }
            }
            for (other, gain) in fills.iter().zip(&mut gains) {
                let others = &other.block.rows;
                if *gain > 0 && others.start < rows.end && rows.start < others.end {
                    *gain = self.fill_gain(other, &changes);
                }
            }
        }
    }

    /// The cells of row `y` still to draw.
    fn changes(&self, y: usize) -> usize {
        let (row, cols) = (self.row(y), self.changed_cols(y));
        let word = |from: usize| row.get(from..cols.end.min(from + 64)).changed();
        (cols.clone().step_by(64))
            .map(|from| word(from).count_ones() as usize)
            .sum()
    }

    /// The rectangles of `MIN_ROWS` rows or more that want one glyph, the
    /// largest first, with `changes` cells of each row to draw.
    fn find_fills(&self, changes: &[usize]) -> Vec<Fill> {
        // Open rectangles are kept sorted, so a run meets only those of its
        // glyph and pen.
        let key = |fill: &Fill| {
            let Block { rows, cols } = &fill.block;
            (fill.glyph.0, fill.pen.0, cols.start, cols.end, rows.start)
        };
        let (mut open, mut next, mut found) = (Vec::<Fill>::new(), Vec::new(), Vec::new());
        let standing = self.standing(changes);
        let mut runs = Vec::new();
        for (y, standing) in standing.chunks_exact(self.w().div_ceil(64)).enumerate() {
            runs.clear();
            self.runs_to_fill(y, standing, &mut runs);
            next.clear();
            for (cols, glyph, pen) in runs.drain(..) {
                let first =
                    open.partition_point(|fill| (fill.glyph.0, fill.pen.0) < (glyph.0, pen.0));
                let mut whole = false;
                for fill in open[first..]
                    .iter()
                    .take_while(|fill| fill.glyph == glyph && fill.pen == pen)
                {
                    let Block { rows, cols: open } = &fill.block;
                    let shared = cols.start.max(open.start)..cols.end.min(open.end);
                    if shared.is_empty() {
                        continue;
                    }
                    whole |= shared == cols;
                    next.push(Fill {
                        block: Block {
                            rows: rows.start..y + 1,
                            cols: shared,
                        },
                        glyph,
                        pen,
                    });
                }
                // A rectangle starts only where it reaches `MIN_ROWS` rows.
                if !whole
                    && [cols.start, cols.end - 1].into_iter().any(|x| {
                        (y + 1..y + MIN_ROWS).all(|below| self.takes(below, x, glyph, pen))
                    })
                {
                    next.push(Fill {
                        block: Block::row(y, cols),
                        glyph,
                        pen,
                    });
                }
            }
            // Two runs may reach one rectangle the same way.
            next.sort_unstable_by_key(key);
            next.dedup();
            for fill in open.drain(..) {
                if fill.block.rows.len() >= MIN_ROWS
                    // It went on unchanged, so it is not done.
                    && next.binary_search_by_key(&key(&fill), key).is_err()
                {
                    found.push(fill);
                }
            }
            next.truncate(MAX_OPEN);
            std::mem::swap(&mut open, &mut next);
        }
        found.extend((open.into_iter()).filter(|fill| fill.block.rows.len() >= MIN_ROWS));
        found.sort_by_key(|fill| {
            let Block { rows, cols } = &fill.block;
            std::cmp::Reverse(rows.len() * (cols.len() + MOVE))
        });
        found.truncate(MAX_FILLS);
        found
    }

    /// A bit for each cell painted like the ones above and below it, over
    /// `MIN_ROWS` rows with `changes`, a whole number of words a row.
    fn standing(&self, changes: &[usize]) -> Vec<u64> {
        let words = self.w().div_ceil(64);
        // Those like the one below them, then those of three such rows.
        let mut alike = vec![0; self.h() * words];
        for (y, pair) in changes.windows(2).enumerate() {
            if pair.contains(&0) {
                continue;
            }
            let (row, below_it) = (self.row(y).next, self.row(y + 1).next);
            for (k, alike) in alike[y * words..][..words].iter_mut().enumerate() {
                let cols = 64 * k..row.len().min(64 * (k + 1));
                let pair = Pair {
                    next: row.get(cols.clone()),
                    shown: below_it.get(cols.clone()),
                };
                *alike = !pair.changed() & below(cols.len());
            }
        }
        let mut standing = vec![0; alike.len()];
        for at in words..alike.len() - words {
            let column = alike[at - words] & alike[at];
            for row in 0..MIN_ROWS {
                standing[at - words + row * words] |= column;
            }
        }
        standing
    }

    /// The stretches of row `y` with something to draw that one fill
    /// covers: blanks of one ground and the text drawn over them, and runs
    /// of one glyph in one pen, such as the side of a border.
    ///
    /// A rectangle reaches the row only through a cell that is one of
    /// `MIN_ROWS` alike down its column, a blank of its ground or the glyph
    /// it fills with: those `standing` has a bit for.
    fn runs_to_fill(&self, y: usize, standing: &[u64], runs: &mut Vec<(Range<usize>, Glyph, Pen)>) {
        let (row, changed) = (self.row(y), self.changed_cols(y));
        let next = row.next;
        let mut offer = |cols: Range<usize>, glyph: Glyph, pen: Pen| {
            if !row.get(cols.clone()).same() {
                runs.push((cols, glyph, pen));
            }
        };
        let (mut blanks_to, mut glyphs_to) = (0, 0);
        for (k, &stands) in standing.iter().enumerate() {
            let from = 64 * k;
            let blank = next
                .get(from..next.len().min(from + 64))
                .glyph_mask(Glyph::SPACE);
            let mut left = stands & before(changed.end, from) & !before(changed.start, from);
            left &= !(blank & before(blanks_to, from) | !blank & before(glyphs_to, from));
            while left != 0 {
                let bit = left.trailing_zeros() as usize;
                left &= left - 1;
                let x = from + bit;
                let cell = next.cell(x);
                let Cell(glyph, pen) = cell;
                if glyph == Glyph::SPACE {
                    // Blanks of one ground, and the text drawn over them,
                    // which covers a fill beneath it.
                    if pen != pen.on_blank() {
                        continue;
                    }
                    let ground = row.ground_around(x, pen);
                    blanks_to = ground.end;
                    left &= !(blank & before(blanks_to, from));
                    // Mostly text gains little from a ground beneath it.
                    if next.get(ground.clone()).count(cell) * 3 > ground.len() {
                        offer(ground, glyph, pen);
                    }
                } else if self.fills_with(glyph) {
                    // A run of one glyph in one pen, such as the side of a
                    // border.
                    let run = x - next.get(0..x).trailing(cell)
                        ..x + next.get(x..next.len()).leading(cell);
                    glyphs_to = run.end;
                    left &= blank | !before(glyphs_to, from);
                    offer(run, glyph, pen);
                }
            }
        }
    }

    /// Whether a fill of `glyph` in `pen` serves cell `x` of row `y`: it
    /// shows that, or it is to show text on that ground, for a blank.
    #[inline]
    fn takes(&self, y: usize, x: usize, glyph: Glyph, pen: Pen) -> bool {
        let i = y * self.w() + x;
        y < self.h()
            && if glyph == Glyph::SPACE {
                self.next.pens[i].0 & pen.ground_bits() == pen.0
            } else {
                self.next.glyphs[i] == glyph && self.next.pens[i] == pen
            }
    }

    /// Whether the terminal fills a rectangle with `glyph`: `DECFRA` takes
    /// the printable characters of Latin-1, and some terminals any.
    fn fills_with(&self, glyph: Glyph) -> bool {
        let Some(c) = glyph.scalar_value().filter(|_| glyph.width() == 1) else {
            return false;
        };
        // foot reads the character as one byte, and takes `~` as none.
        matches!(u32::from(c), 0x20..0x7e | 0xa0..=0xff)
            || self.term.caps.has(Optimizations::FILL) && u32::from(c) <= 0xffff
    }

    /// About the bytes `fill` saves, or fewer than one when it does not,
    /// with `changes` cells of each row still to draw.
    ///
    /// A row the fill leaves finished saves what repainting it costs, and
    /// one with more to draw what the cells the fill covers would take.
    /// A cell the fill would spoil, unchanged and unlike it, rules it out.
    fn fill_gain(&mut self, fill: &Fill, changes: &[usize]) -> isize {
        let Block { rows, cols } = &fill.block;
        let once = self.glyph_len(fill.glyph);
        let repeats =
            self.term.caps.has(Optimizations::REP) && fill.glyph.cluster_index().is_none();
        let wanted = Cell(fill.glyph, fill.pen);
        let mut saved = 0;
        for y in rows.clone() {
            let row = self.row(y).get(cols.clone());
            let mut covered = 0;
            for from in (0..row.len()).step_by(64) {
                let word = row.get(from..row.len().min(from + 64));
                let (changed, takes) = (word.changed(), word.next.matching(wanted));
                if !(changed | takes) & below(word.len()) != 0 {
                    return 0;
                }
                covered += (changed & takes).count_ones() as usize;
            }
            saved += if covered == 0 {
                0
            } else if changes[y] == covered {
                self.repaint_cost(y)
            } else if fill.glyph == Glyph::SPACE {
                covered.min(ERASE)
            } else if repeats {
                (once * covered).min(once + REPEAT)
            } else {
                once * covered
            };
        }
        let start = self.term.pen.unwrap_or_default();
        let filled = self.term.fill_pen(fill);
        let cost = self.term.fill_of(fill).encoded_len() + self.pen_cost(start, filled);
        // No wide glyph crosses an edge, and no cell is another writer's.
        if saved <= cost
            || !self.term.takes_fill(fill)
            || self.cuts(&fill.block)
            || !self.owns(&fill.block)
        {
            return 0;
        }
        (saved - cost) as isize
    }
}
