//! Tab stops where changes start.
//!
//! A pane whose left edge misses every default stop takes a move naming
//! its column on each row: `\n\x1b[40D`, or `\x1b[5;21H`. With a stop on
//! that column, a carriage return and a tab, or a back tab, get there
//! instead. So a frame whose stretches of changes start again and again at
//! a few columns weighs adding stops there, to those it holds or to the
//! default ones, or keeping only those, against keeping the stops the
//! terminal holds: the moves between its stretches, priced with each
//! layout, and the bytes that set it. The cheapest wins, and stays for the
//! frames after.

use super::super::lanes::ones;
use super::Pass;
use super::diff::MOVE;
use crate::renderer::Optimizations;
use crate::renderer::term::moves::{Moves, Stops, Then};

/// The most columns a frame adds stops at.
const MAX_STOPS: usize = 4;

/// The bytes a change of stops must save beyond twice its own.
const MARGIN: usize = 8;

/// The bytes HTS, `ESC H`, takes.
const SET: usize = 2;

/// The fewest stretches starting on a column that earn it a stop.
const MIN_STARTS: u8 = 3;

/// Cells of row `y` that differ, from `x` to `end`, with gaps shorter than a
/// move drawn through.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Change {
    x: u16,
    end: u16,
    y: u16,
}

/// The stops a frame wanted on top of those held, which did not pay for
/// themselves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Weighed {
    wanted: Stops,
    held: Option<Stops>,
    /// How often its changes started on the wanted columns.
    visits: u32,
}

impl Pass<'_> {
    /// Give the terminal the tab stops that cost this frame's changes the
    /// fewest bytes to reach, setting them included.
    pub(super) fn lay_tabs(&mut self) {
        let caps = self.term.caps;
        if !caps.has(Optimizations::TABS | Optimizations::TAB_STOPS)
            || self.term.width > Stops::REACH
        {
            return;
        }
        let mut changes = std::mem::take(&mut self.scratch.changes);
        self.list_changes(&mut changes);
        if let Some(layout) = self.better_stops(&changes) {
            self.term.set_tabs(&mut self.o, layout);
        }
        self.scratch.changes = changes;
    }

    /// The stops worth setting before drawing `changes`, if any are.
    fn better_stops(&mut self, changes: &[Change]) -> Option<Stops> {
        // Most of the screen drawn again goes out in the order of its pens,
        // not of its rows, which the rows' moves do not tell.
        let drawn: usize = changes.iter().map(|c| usize::from(c.end - c.x)).sum();
        if drawn * 2 > self.w() * self.h() {
            return None;
        }
        let (moves, width, held) = (self.term.caps.moves, self.term.width, self.term.tabs);
        let mut counts = [0u8; Stops::REACH as usize];
        for change in changes {
            let count = &mut counts[usize::from(change.x)];
            *count = count.saturating_add(1);
        }
        let count = |x: u16| counts[usize::from(x)];
        let mut columns: Vec<u16> = (1..width)
            .filter(|&x| count(x) >= MIN_STARTS && !held.is_some_and(|held| held.has(x)))
            .collect();
        if columns.is_empty() && held.is_some() {
            return None;
        }
        columns.sort_by_key(|&x| std::cmp::Reverse(count(x)));
        columns.truncate(MAX_STOPS);
        // A frame that wants what the last one weighed and kept, and visits
        // those columns no more often, keeps it too.
        let wanted = columns.iter().copied().fold(Stops::default(), Stops::with);
        let visits = columns.iter().map(|&x| u32::from(count(x))).sum();
        let weighed = Weighed {
            wanted,
            held,
            visits,
        };
        let as_often = |last: Weighed| Weighed {
            visits: visits.max(last.visits),
            ..weighed
        };
        if (self.scratch.weighed).is_some_and(|last| last == as_often(last)) {
            return None;
        }
        self.scratch.weighed = Some(weighed);
        // A stop saves at most all but a byte of each move onto its column,
        // and setting one takes a move and two bytes.
        let current = moves.with_stops(held);
        let reach: usize = changes
            .windows(2)
            .filter(|pair| wanted.has(pair[1].x))
            .map(|pair| step_between(pair, current, width).saturating_sub(1))
            .sum();
        if reach < 2 * (SET + 1) + MARGIN {
            return None;
        }
        // Stops added to those held, to the default ones, or alone.
        let mut bases = [
            held.unwrap_or(Stops::DEFAULT),
            Stops::DEFAULT,
            Stops::default(),
        ];
        let mut layouts = vec![Stops::DEFAULT];
        for &x in &columns {
            bases = bases.map(|stops| stops.with(x));
            for layout in bases {
                if !layouts.contains(&layout) {
                    layouts.push(layout);
                }
            }
        }
        // The rows are priced roughly, so a change must save what it costs
        // twice over, and a little more.
        let (cost, layout) = (layouts.into_iter())
            .filter(|&layout| held != Some(layout))
            .map(|layout| {
                let setup = 2 * self.term.set_tabs_cost(layout) + MARGIN;
                (
                    price(changes, moves.with_stops(Some(layout)), width) + setup,
                    layout,
                )
            })
            .min_by_key(|&(cost, _)| cost)?;
        (cost < price(changes, current, width)).then(|| {
            self.scratch.weighed = None;
            layout
        })
    }

    /// Each stretch of changes, in the order rows are drawn.
    fn list_changes(&self, changes: &mut Vec<Change>) {
        changes.clear();
        for y in 0..self.h() {
            let (row, cols) = (self.row(y), self.changed_cols(y));
            let mut open: Option<Change> = None;
            for from in cols.clone().step_by(64) {
                for x in ones(row.get(from..cols.end.min(from + 64)).changed()) {
                    let x = (from + x) as u16;
                    match &mut open {
                        Some(change) if usize::from(x - change.end) < MOVE => change.end = x + 1,
                        _ => {
                            let end = x + 1;
                            changes.extend(open.replace(Change {
                                x,
                                end,
                                y: y as u16,
                            }));
                        }
                    }
                }
            }
            changes.extend(open);
        }
    }
}

/// About the bytes `moves` takes from the end of each stretch to the start
/// of the next.
fn price(changes: &[Change], moves: Moves, width: u16) -> usize {
    changes
        .windows(2)
        .map(|pair| step_between(pair, moves, width))
        .sum()
}

/// The bytes `moves` takes from the end of the first of `pair` to the
/// start of the second.
fn step_between(pair: &[Change], moves: Moves, width: u16) -> usize {
    let (from, to) = (pair[0], pair[1]);
    let from = (from.end.min(width - 1), from.y).into();
    moves.step(from, (to.x, to.y), width, Then::Edit).0
}
