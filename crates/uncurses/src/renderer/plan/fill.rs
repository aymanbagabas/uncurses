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
//! more to draw, the cells it covers. Only cells that repeat the one above
//! or below them can start a rectangle, which keeps text that changes
//! everywhere from costing the search much.

use std::ops::Range;

use super::super::lanes::{below, ones};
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
            let mut shown: Vec<u64> = (0..self.h()).map(|y| self.shown_hash(y)).collect();
            shown.sort_unstable();
            for (y, changes) in changes.iter_mut().enumerate() {
                if *changes > 0 && shown.binary_search(&self.painted_hash(y)).is_ok() {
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
        let mut runs = Vec::new();
        for (y, &change) in changes.iter().enumerate() {
            runs.clear();
            if change > 0 {
                self.runs_to_fill(y, &mut runs);
            }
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

    /// The stretches of row `y` with something to draw that one fill
    /// covers: blanks of one ground and the text drawn over them, and runs
    /// of one glyph in one pen, such as the side of a border.
    fn runs_to_fill(&self, y: usize, runs: &mut Vec<(Range<usize>, Glyph, Pen)>) {
        let w = self.w();
        let (row, changed) = (self.row(y), self.changed_cols(y));
        let next = row.next;
        // A rectangle reaches this row only through a cell that repeats
        // the one above or below it, glyph and pen alike: a blank of its
        // ground, or the glyph it fills with.
        let near = [y.checked_sub(1), Some(y + 1).filter(|&y| y < self.h())];
        let repeats = |cols: Range<usize>| {
            near.into_iter().flatten().fold(0, |mask, y| {
                let beside = Pair {
                    next: next.get(cols.clone()),
                    shown: self.row(y).next.get(cols.clone()),
                };
                mask | !beside.changed() & below(cols.len())
            })
        };
        // The stretch around `x` of cells that `holds`.
        let around = |x: usize, holds: &dyn Fn(usize) -> bool| {
            let before = (changed.start..x).rev().take_while(|&x| holds(x)).count();
            let after = (x..w).take_while(|&x| holds(x)).count();
            x - before..x + after
        };
        let mut offer = |cols: Range<usize>, glyph: Glyph, pen: Pen| {
            if !row.get(cols.clone()).same() && self.joins(y, cols.clone(), glyph, pen) {
                runs.push((cols, glyph, pen));
            }
        };
        let (mut blanks_to, mut glyphs_to) = (0, 0);
        for from in changed.clone().step_by(64) {
            for x in ones(repeats(from..changed.end.min(from + 64))) {
                let x = from + x;
                let cell = next.cell(x);
                let Cell(glyph, pen) = cell;
                if glyph == Glyph::SPACE {
                    // Blanks of one ground, and the text drawn over them,
                    // which covers a fill beneath it.
                    if x < blanks_to || pen != pen.on_blank() {
                        continue;
                    }
                    let ground = around(x, &|x| {
                        let Cell(glyph, over) = next.cell(x);
                        over.on_blank() == pen
                            && (glyph == Glyph::SPACE || next.cell(x) != row.shown.cell(x))
                    });
                    blanks_to = ground.end;
                    // Mostly text gains little from a ground beneath it.
                    let blank = ground.clone().filter(|&x| next.cell(x) == cell).count();
                    if blank * 3 > ground.len() {
                        offer(ground, glyph, pen);
                    }
                } else if x >= glyphs_to && glyph.width() == 1 {
                    // A run of one glyph in one pen, such as the side of a
                    // border.
                    let run = around(x, &|x| next.cell(x) == cell);
                    glyphs_to = run.end;
                    if self.fills_with(glyph) {
                        offer(run, glyph, pen);
                    }
                }
            }
        }
    }

    /// Whether a run of `glyph` in `pen` over columns `cols` of row `y` may
    /// belong to a rectangle: through one of its columns, the cells that
    /// take it reach `MIN_ROWS` rows.
    #[inline]
    fn joins(&self, y: usize, cols: Range<usize>, glyph: Glyph, pen: Pen) -> bool {
        cols.into_iter().any(|x| {
            let up = (1..MIN_ROWS)
                .take_while(|&d| d <= y && self.takes(y - d, x, glyph, pen))
                .count();
            up + 1 >= MIN_ROWS || (1..MIN_ROWS - up).all(|d| self.takes(y + d, x, glyph, pen))
        })
    }

    /// Whether a fill of `glyph` in `pen` serves cell `x` of row `y`: it
    /// shows that, or it is to show text on that ground, for a blank.
    #[inline]
    fn takes(&self, y: usize, x: usize, glyph: Glyph, pen: Pen) -> bool {
        let i = y * self.w() + x;
        y < self.h()
            && if glyph == Glyph::SPACE {
                self.next.pens[i].on_blank() == pen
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
