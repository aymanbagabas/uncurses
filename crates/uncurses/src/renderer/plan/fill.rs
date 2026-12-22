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

use super::Pass;
use super::copy::REPEAT;
use super::diff::MOVE;
use super::scroll::band_hash;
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

/// Cells that want one glyph in one pen, `rows` of `cols`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Fill {
    pub rows: Range<usize>,
    pub cols: Range<usize>,
    pub glyph: Glyph,
    pub pen: Pen,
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
            let hashes = &self.scratch.copy_hashes;
            let mut shown: Vec<u64> = hashes.iter().map(|&(shown, _)| shown).collect();
            shown.sort_unstable();
            for (y, &(was, wanted)) in hashes.iter().enumerate() {
                if was != wanted && shown.binary_search(&wanted).is_ok() {
                    changes[y] = 0;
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
        self.scratch.repaint.clear();
        self.scratch.repaint.resize(self.h(), u32::MAX);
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
            // What the fill drew changes what the rows it crossed cost.
            self.scratch.repaint[fill.rows.clone()].fill(u32::MAX);
            let (w, shown) = (self.w(), self.term.shown.view());
            for y in fill.rows.clone() {
                changes[y] = self.changes(y);
                // A row copied later is found by what it shows now.
                if let Some(hashes) = self.scratch.copy_hashes.get_mut(y) {
                    hashes.0 = band_hash(&shown, y * w..(y + 1) * w);
                }
            }
            for (other, gain) in fills.iter().zip(&mut gains) {
                if *gain > 0 && other.rows.start < fill.rows.end && fill.rows.start < other.rows.end
                {
                    *gain = self.fill_gain(other, &changes);
                }
            }
        }
    }

    /// The cells of row `y` still to draw.
    fn changes(&self, y: usize) -> usize {
        let span = self.damage[y];
        if !span.changed() {
            return 0;
        }
        let (row, hi) = (y * self.w(), usize::from(span.hi).min(self.w()));
        (usize::from(span.lo)..hi)
            .step_by(64)
            .map(|from| {
                let bits = self.changed_bits(row + from..row + (from + 64).min(hi));
                bits.count_ones() as usize
            })
            .sum()
    }

    /// The rectangles of `MIN_ROWS` rows or more that want one glyph, the
    /// largest first, with `changes` cells of each row to draw.
    fn find_fills(&self, changes: &[usize]) -> Vec<Fill> {
        // Open rectangles are kept sorted, so a run meets only those of its
        // glyph and pen.
        let key = |fill: &Fill| {
            let Fill {
                rows,
                cols,
                glyph,
                pen,
            } = fill;
            (glyph.0, pen.0, cols.start, cols.end, rows.start)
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
                    let shared = cols.start.max(fill.cols.start)..cols.end.min(fill.cols.end);
                    if shared.is_empty() {
                        continue;
                    }
                    whole |= shared == cols;
                    next.push(Fill {
                        rows: fill.rows.start..y + 1,
                        cols: shared,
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
                        rows: y..y + 1,
                        cols,
                        glyph,
                        pen,
                    });
                }
            }
            // Two runs may reach one rectangle the same way.
            next.sort_unstable_by_key(key);
            next.dedup();
            for fill in open.drain(..) {
                if fill.rows.len() >= MIN_ROWS
                    // It went on unchanged, so it is not done.
                    && next.binary_search_by_key(&key(&fill), key).is_err()
                {
                    found.push(fill);
                }
            }
            next.truncate(MAX_OPEN);
            std::mem::swap(&mut open, &mut next);
        }
        found.extend(open.into_iter().filter(|fill| fill.rows.len() >= MIN_ROWS));
        found.sort_by_key(|fill| std::cmp::Reverse(fill.rows.len() * (fill.cols.len() + MOVE)));
        found.truncate(MAX_FILLS);
        found
    }

    /// The stretches of row `y` with something to draw that one fill
    /// covers: blanks of one ground and the text drawn over them, and runs
    /// of one glyph in one pen, such as the side of a border.
    fn runs_to_fill(&self, y: usize, runs: &mut Vec<(Range<usize>, Glyph, Pen)>) {
        let w = self.w();
        let span = self.damage[y];
        if !span.changed() {
            return;
        }
        let row = y * w;
        let (glyphs, pens) = (self.next.glyphs, self.next.pens);
        let (lo, hi) = (usize::from(span.lo), usize::from(span.hi).min(w));
        // A rectangle reaches this row only through a cell that repeats
        // the one above or below it, glyph and pen alike: a blank of its
        // ground, or the glyph it fills with. Those are found first, 64
        // columns at a time, with no branch.
        let repeats = |other: Option<usize>, from: usize, to: usize| {
            other.map_or(0, |other| {
                let (here, there) = (row + from..row + to, other + from..other + to);
                let (glyphs, near) = (&glyphs[here.clone()], &glyphs[there.clone()]);
                let (pens, pens_near) = (&pens[here], &pens[there]);
                let mut mask = 0u64;
                for k in 0..glyphs.len() {
                    mask |= u64::from((glyphs[k] == near[k]) & (pens[k] == pens_near[k])) << k;
                }
                mask
            })
        };
        let (above, below) = (
            (y > 0).then(|| row - w),
            (y + 1 < self.h()).then(|| row + w),
        );
        let (mut blanks_to, mut glyphs_to) = (lo, lo);
        for from in (lo..hi).step_by(64) {
            let to = (from + 64).min(hi);
            let mut mask = repeats(above, from, to) | repeats(below, from, to);
            while mask != 0 {
                let x = from + mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let i = row + x;
                let (glyph, pen) = (glyphs[i], pens[i]);
                if glyph == Glyph::SPACE {
                    // Blanks of one ground, and the text drawn over them,
                    // which covers a fill beneath it.
                    let ground = pen.on_blank();
                    if x < blanks_to || pen != ground {
                        continue;
                    }
                    let under = |x: usize| {
                        let i = row + x;
                        pens[i].on_blank() == ground && (glyphs[i] == Glyph::SPACE || !self.same(i))
                    };
                    let start = x - (lo..x).rev().take_while(|&x| under(x)).count();
                    let end = x + (x..w).take_while(|&x| under(x)).count();
                    blanks_to = end;
                    // Mostly text gains little from a ground beneath it.
                    let blank = (row + start..row + end)
                        .filter(|&i| glyphs[i] == Glyph::SPACE && pens[i] == ground)
                        .count();
                    if blank * 3 > end - start
                        && (row + start..row + end).any(|i| !self.same(i))
                        && self.joins(y, start..end, Glyph::SPACE, ground)
                    {
                        runs.push((start..end, Glyph::SPACE, ground));
                    }
                    continue;
                }
                // A run of one glyph in one pen, such as the side of a border.
                if x < glyphs_to || glyph.width() != 1 {
                    continue;
                }
                let start = x
                    - (lo..x)
                        .rev()
                        .take_while(|&x| glyphs[row + x] == glyph && pens[row + x] == pen)
                        .count();
                let end = x
                    + (i..row + w)
                        .take_while(|&i| glyphs[i] == glyph && pens[i] == pen)
                        .count();
                glyphs_to = end;
                if self.fills_with(glyph)
                    && (row + start..row + end).any(|i| !self.same(i))
                    && self.joins(y, start..end, glyph, pen)
                {
                    runs.push((start..end, glyph, pen));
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
        let w = self.w();
        let once = self.glyph_len(fill.glyph);
        let rep = self.term.caps.has(Optimizations::REP);
        let mut saved = 0;
        for y in fill.rows.clone() {
            let row = y * w;
            let mut covered = 0;
            for i in row + fill.cols.start..row + fill.cols.end {
                let takes = self.next.glyphs[i] == fill.glyph && self.next.pens[i] == fill.pen;
                match (self.same(i), takes) {
                    (true, false) => return 0,
                    (false, true) => covered += 1,
                    _ => {}
                }
            }
            if covered == 0 {
                continue;
            }
            saved += if changes[y] == covered {
                self.cached_repaint_cost(y)
            } else if fill.glyph == Glyph::SPACE {
                covered.min(ERASE)
            } else if rep && fill.glyph.cluster_index().is_none() {
                (once * covered).min(once + REPEAT)
            } else {
                once * covered
            };
        }
        let start = self.term.pen.unwrap_or_default();
        let filled = self.term.fill_pen(fill);
        let cost = self.term.fill_of(fill).encoded_len() + self.pen_cost(start, filled);
        if saved <= cost || !self.term.takes_fill(fill) {
            return 0;
        }
        for y in fill.rows.clone() {
            // No wide glyph crosses an edge, and no cell is another
            // writer's.
            for x in [fill.cols.start, fill.cols.end] {
                if x < w && self.straddles(y * w, x) {
                    return 0;
                }
            }
            if !self.owned(y * w + fill.cols.start..y * w + fill.cols.end) {
                return 0;
            }
        }
        (saved - cost) as isize
    }
}
