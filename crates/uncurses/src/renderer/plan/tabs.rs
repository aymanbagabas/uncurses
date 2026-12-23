//! Tab stops where changes start.
//!
//! A pane whose left edge misses every default stop takes a move naming
//! its column on each row: `\n\x1b[40D`, or `\x1b[5;21H`. With a stop on
//! that column, a carriage return and a tab, or a back tab, get there
//! instead. So a frame whose stretches of changes start again and again at
//! a few columns weighs adding stops there, to those it holds or to the
//! default ones, or keeping only those, against keeping the stops the
//! terminal holds: the moves
//! between its stretches, priced with each layout, and the bytes that set
//! it. The cheapest wins, and stays for the frames after.

use super::Pass;
use super::diff::MOVE;
use crate::renderer::Optimizations;
use crate::renderer::term::Tabs;
use crate::renderer::term::moves::{Moves, Stops, TAB_STOP};

/// The most columns a frame adds stops at.
const MAX_STOPS: usize = 4;

/// The bytes a change of stops must save beyond twice its own.
const MARGIN: usize = 8;

/// The bytes HTS, `ESC H`, takes.
const SET: usize = 2;

/// The fewest stretches starting on a column that earn it a stop.
const MIN_STARTS: u8 = 3;

impl Pass<'_> {
    /// Give the terminal the tab stops that cost this frame's changes the
    /// fewest bytes to reach, setting them included.
    pub(super) fn lay_tabs(&mut self) {
        let caps = self.term.caps;
        let width = self.term.width;
        if !caps.has(Optimizations::TABS | Optimizations::TAB_STOPS) || width > Stops::REACH {
            return;
        }
        let mut starts = std::mem::take(&mut self.scratch.starts);
        self.stretches(&mut starts);
        // Most of the screen drawn again goes out in the order of its pens,
        // not of its rows, which the rows' moves do not tell.
        let drawn: usize = starts.iter().map(|&(x, end, _)| usize::from(end - x)).sum();
        if drawn * 2 > self.w() * self.h() {
            self.scratch.starts = starts;
            return;
        }
        let mut counts = [0u8; Stops::REACH as usize];
        for &(x, _, _) in &starts {
            let count = &mut counts[usize::from(x)];
            *count = count.saturating_add(1);
        }
        let held = match self.term.tabs {
            Tabs::Default => Some(Stops::every(TAB_STOP, width)),
            Tabs::Set(stops) => Some(stops),
            Tabs::Unknown => None,
        };
        let mut columns: Vec<u16> = (1..width)
            .filter(|&x| {
                counts[usize::from(x)] >= MIN_STARTS && !held.is_some_and(|held| held.has(x))
            })
            .collect();
        if columns.is_empty() && held.is_some() {
            self.scratch.starts = starts;
            return;
        }
        columns.sort_by_key(|&x| std::cmp::Reverse(counts[usize::from(x)]));
        columns.truncate(MAX_STOPS);
        // A frame that wants what the last one weighed and kept, and visits
        // those columns no more often, keeps it too.
        let wanted = columns.iter().copied().fold(Stops::default(), Stops::with);
        let visits: u32 = columns
            .iter()
            .map(|&x| u32::from(counts[usize::from(x)]))
            .sum();
        if self
            .scratch
            .weighed
            .is_some_and(|(w, h, v)| (w, h) == (wanted, held) && visits <= v)
        {
            self.scratch.starts = starts;
            return;
        }
        let current = match held {
            Some(stops) => caps.moves.with_stops(Some(stops), true, caps.optimizations),
            None => caps.moves,
        };
        // A stop saves at most all but a byte of each move onto its column,
        // and setting one takes a move and two bytes.
        let reach: usize = starts
            .windows(2)
            .filter(|pair| wanted.has(pair[1].0))
            .map(|pair| step_between(pair, current, width).saturating_sub(1))
            .sum();
        if reach < 2 * (SET + 1) + MARGIN {
            self.scratch.weighed = Some((wanted, held, visits));
            self.scratch.starts = starts;
            return;
        }
        // Stops added to those held, to the default ones, or alone.
        let default = Stops::every(TAB_STOP, width);
        let mut layouts = vec![default];
        let (mut onto_held, mut onto_default, mut alone) =
            (held.unwrap_or(default), default, Stops::default());
        for &x in &columns {
            (onto_held, onto_default, alone) =
                (onto_held.with(x), onto_default.with(x), alone.with(x));
            for layout in [onto_held, onto_default, alone] {
                if !layouts.contains(&layout) {
                    layouts.push(layout);
                }
            }
        }
        let current = price(&starts, current, width);
        let mut best = (current, held);
        for layout in layouts {
            if held == Some(layout) {
                continue;
            }
            let stops = (layout != default).then_some(layout);
            let moves = caps.moves.with_stops(stops, true, caps.optimizations);
            // The rows are priced roughly, so a change must save what it
            // costs twice over, and a little more.
            let setup = self.term.set_tabs_cost(stops);
            let cost = price(&starts, moves, width) + 2 * setup + MARGIN;
            if cost < best.0 {
                best = (cost, Some(layout));
            }
        }
        if let (_, Some(layout)) = best
            && held != Some(layout)
        {
            self.term
                .set_tabs(&mut self.o, (layout != default).then_some(layout));
            self.scratch.weighed = None;
        } else {
            self.scratch.weighed = Some((wanted, held, visits));
        }
        self.scratch.starts = starts;
    }

    /// Each stretch of changes, as its first column, its end and its row,
    /// in the order rows are drawn: the cells of a row that differ, with
    /// gaps shorter than a move drawn through.
    fn stretches(&self, starts: &mut Vec<(u16, u16, u16)>) {
        starts.clear();
        let w = self.w();
        for (y, span) in self.damage.iter().enumerate() {
            if !span.changed() {
                continue;
            }
            let (row, hi) = (y * w, usize::from(span.hi).min(w));
            let mut open: Option<(usize, usize)> = None;
            for from in (usize::from(span.lo)..hi).step_by(64) {
                let mut changed = self.changed_bits(row + from..row + (from + 64).min(hi));
                while changed != 0 {
                    let x = from + changed.trailing_zeros() as usize;
                    changed &= changed - 1;
                    open = match open {
                        Some((start, end)) if x - end < MOVE => Some((start, x + 1)),
                        Some((start, end)) => {
                            starts.push((start as u16, end as u16, y as u16));
                            Some((x, x + 1))
                        }
                        None => Some((x, x + 1)),
                    };
                }
            }
            if let Some((start, end)) = open {
                starts.push((start as u16, end as u16, y as u16));
            }
        }
    }
}

/// About the bytes `moves` takes from the end of each stretch to the start
/// of the next.
fn price(starts: &[(u16, u16, u16)], moves: Moves, width: u16) -> usize {
    starts
        .windows(2)
        .map(|pair| step_between(pair, moves, width))
        .sum()
}

/// The bytes `moves` takes from the end of the first of `pair` to the
/// start of the second.
fn step_between(pair: &[(u16, u16, u16)], moves: Moves, width: u16) -> usize {
    let ((_, end, y0), (x, _, y)) = (pair[0], pair[1]);
    moves.step(false, (end.min(width - 1), y0), (x, y), width).0
}
