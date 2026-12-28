//! Arriving where a write starts: the move there, which may stop a few
//! columns short where printing again what the terminal already shows is
//! cheaper.

use fearless_simd::{Simd, prelude::*, u8x64};

use super::super::lanes::{load, ones};
use super::moves::{Then, Way};
use super::*;
use crate::ansi::emit::SLACK;
use crate::ansi::seq::SmallSeq;

/// The way to a cell: a move to column `start` of its row, then the cells
/// from there on printed again, with the old pen up to column `split` and
/// with the new one from it on.
#[derive(Debug, Clone, Copy)]
struct Approach {
    step: Step,
    start: u16,
    split: u16,
}

/// An approach and the change of pen it crosses, as the bytes they go out in:
/// what brings the terminal to a stroke, time after time for the stroke that
/// comes again by the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::renderer) struct Lead {
    pub start: u16,
    pub split: u16,
    /// The bytes of the move, and of the move and the change.
    step: u8,
    len: u8,
    bytes: [u8; Self::MOST],
}

impl Lead {
    /// Both true colors after a move to a cell take 50 bytes.
    const MOST: usize = 58;

    /// The bytes of `approach` and `change`, if they are few enough to keep.
    fn new(approach: Approach, change: Change) -> Option<Self> {
        const ROOM: usize = 192;
        let Approach { step, start, split } = approach;
        if (step, change).max_len() + SLACK > ROOM {
            return None;
        }
        let mut text = SmallSeq::<ROOM>::new();
        text.emit(step);
        let step = text.len() as u8;
        text.emit(change);
        let mut bytes = [0; Self::MOST];
        bytes
            .get_mut(..text.len())?
            .copy_from_slice(text.as_bytes());
        Some(Self {
            start,
            split,
            step,
            len: text.len() as u8,
            bytes,
        })
    }

    /// These bytes, with what is printed again before and after the change.
    #[inline(always)]
    pub fn over<'a>(&'a self, before: &'a [Glyph], after: &'a [Glyph]) -> Arrival<'a> {
        Arrival {
            lead: self,
            before: Scalars(before),
            after: Scalars(after),
        }
    }
}

/// A [`Lead`] going out over the cells it prints again.
pub(in crate::renderer) struct Arrival<'a> {
    lead: &'a Lead,
    before: Scalars<'a>,
    after: Scalars<'a>,
}

// SAFETY: the kept bytes in two parts, each stored whole, and the cells.
unsafe impl Emit for Arrival<'_> {
    #[inline(always)]
    fn max_len(&self) -> usize {
        2 * Lead::MOST + self.before.max_len() + self.after.max_len()
    }

    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        let (step, len) = (self.lead.step.into(), self.lead.len.into());
        if self.before.0.is_empty() {
            w.first_of(&self.lead.bytes, len);
        } else {
            w.first_of(&self.lead.bytes, step);
            self.before.emit(w);
            w.bytes(&self.lead.bytes[step..len]);
        }
        self.after.emit(w);
    }
}

/// The most columns before a write worth printing again: `CUF` crosses up
/// to nine cells in four bytes.
const REPRINTS: usize = 4;

/// Where a write starts: at `(x, y)`, or a few columns before, where what is
/// between may be printed again, or erased as well.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::renderer) struct Target {
    pub x: u16,
    pub y: u16,
    pub then: Then,
    /// The first column it may start from.
    first: u16,
    /// `prints[n - 1]` is what the last `n` columns before `x` take to print
    /// again, or zero where they do not start on a glyph. The last `own`
    /// columns print with the write's pen, and any before those with the pen
    /// of the stroke right before it on its row.
    prints: [u8; REPRINTS],
    own: u16,
    /// The columns between are to be erased with the rest, so it takes
    /// nothing to start from any of them.
    erases: bool,
}

/// Where the move to a [`Target`] ends, and the bytes that all of the way
/// takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::renderer) struct Landing {
    pub cost: u8,
    pub start: u16,
    way: Way,
}

impl Target {
    /// Column `x` of row `y` alone, with `then` written there.
    pub fn cell((x, y): (u16, u16), then: Then) -> Self {
        Self {
            x,
            y,
            then,
            first: x,
            prints: [0; REPRINTS],
            own: 0,
            erases: false,
        }
    }

    /// Where `edit` is written from: an erase to the end of its row, from
    /// any column it may.
    pub fn edit(edit: Edit) -> Self {
        let first = edit.first();
        Self {
            first,
            erases: true,
            ..Self::cell((edit.x, edit.y), Then::Edit)
        }
    }

    /// The start of a write in `pen` that `next` shows, over the cells
    /// before it that the terminal shows as the frame wants them: those
    /// `pen` draws, and past those the ones the pen of `before` does, if
    /// that stroke is on the same row.
    pub fn over(
        term: &Term,
        next: &View<'_>,
        (x, y, then): (u16, u16, Then),
        pen: Pen,
        before: Option<Stroke>,
    ) -> Self {
        let mut target = Self::cell((x, y), then);
        let row = usize::from(y) * term.w();
        let before = before.filter(|s| s.y == y);
        let mut size = 0;
        for n in 1..=x.min(REPRINTS as u16) {
            let i = row + usize::from(x - n);
            let (g, p) = (next.glyphs[i], next.pens[i]);
            if g.cluster_index().is_some() || term.shown.glyphs[i] != g || term.shown.pens[i] != p {
                break;
            }
            if g.is_continuation() {
                continue;
            }
            let width = u16::from(g.width());
            if width > n {
                break;
            }
            size += g.utf8().1 as u8;
            if target.own + width == n && pen.draws(g, p) {
                target.own = n;
            } else if !before.is_some_and(|s| s.end <= x - n && s.pen.draws(g, p)) {
                break;
            }
            target.prints[usize::from(n - 1)] = size;
            target.first = x - n;
        }
        target
    }

    /// Whether the terminal shows the one byte before it as it is wanted,
    /// in its pen or the last one's.
    pub fn one_byte_on(&self) -> bool {
        self.own > 0 && self.prints[0] == 1
    }

    /// Whether some columns before it print only in the pen of the write
    /// before.
    pub fn takes_the_old_pen(&self) -> bool {
        self.then == Then::Glyph && self.first < self.x - self.own
    }

    /// What starting from column `start` takes to reach `x`, if it may start
    /// there. Only right `after` the stroke before does the old pen print
    /// any.
    #[inline(always)]
    pub fn from(&self, start: u16, after: bool) -> Option<u8> {
        if start < self.first || start > self.x {
            return None;
        }
        let n = self.x - start;
        if n == 0 || self.erases {
            return Some(0);
        }
        let bytes = self.prints[usize::from(n - 1)];
        (bytes > 0 && (n <= self.own || after)).then_some(bytes)
    }

    /// The cheapest way there from `from`, over every column it may start
    /// from.
    #[inline]
    pub fn land(&self, ways: &mut Ways, from: Cursor, after: bool) -> Landing {
        let here = Landing {
            cost: 0,
            way: Way::Kept,
            start: self.x,
        };
        if from == (self.x, self.y).into() {
            return here;
        }
        let row = ways.row(from, self.y, self.then);
        let (cost, way) = ways.along(&row, self.x);
        let mut best = Landing { cost, way, ..here };
        let mut offer = |start: u16| {
            if let Some(bytes) = self.from(start, after)
                && row.least().saturating_add(bytes) < best.cost
            {
                let (cost, way) = ways.along(&row, start);
                let cost = cost.saturating_add(bytes);
                if cost < best.cost {
                    best = Landing { cost, way, start };
                }
            }
        };
        if self.erases {
            // What it takes to start does not grow between these.
            offer(self.first);
            if let Some((x, _)) = from.cell() {
                offer(x);
            }
        } else {
            (self.first..self.x).rev().for_each(offer);
        }
        best
    }
}

/// Up to 64 targets side by side, to price the ways to all of them at once
/// from one cursor after another.
#[derive(Debug, Clone)]
pub(in crate::renderer) struct Targets {
    all: Vec<Target>,
    rows: Places,
    columns: Places,
    /// The bytes to print again from so many columns before each, or
    /// [`NEVER`] where it may not start.
    prints: [Lanes; REPRINTS],
    /// Those that take nothing to start before their column, and those that
    /// a wait to wrap leads to from the row before.
    erases: u64,
    wrapped: u64,
    /// By row and column, from anywhere.
    absolute: Lanes,
    /// From the first column of its row, past a carriage return.
    returned: Lanes,
    /// Between rows, in the first column and in another.
    down_left: Known,
    down: Known,
    /// Along the row.
    across: Known,
}

impl Default for Targets {
    fn default() -> Self {
        Self {
            all: Vec::with_capacity(LANES),
            rows: Places::default(),
            columns: Places::default(),
            prints: [[NEVER; LANES]; REPRINTS],
            erases: 0,
            wrapped: 0,
            absolute: [0; LANES],
            returned: [0; LANES],
            down_left: Known::default(),
            down: Known::default(),
            across: Known::default(),
        }
    }
}

impl Targets {
    /// Take `targets` in place of the last.
    #[inline(always)]
    pub fn set<S: Simd>(
        &mut self,
        s: S,
        ways: &mut Ways,
        targets: impl IntoIterator<Item = Target>,
    ) {
        self.all.clear();
        self.all.extend(targets);
        for known in [&mut self.down_left, &mut self.down, &mut self.across] {
            known.clear();
        }
        (self.erases, self.wrapped) = (0, 0);
        self.prints = [[NEVER; LANES]; REPRINTS];
        let (mut rows, mut columns) = ([NEVER; LANES], [NEVER; LANES]);
        for (v, t) in self.all.iter().enumerate() {
            rows[v] = ways.named_row(t.y);
            columns[v] = ways.named_column(t.x);
            if t.erases {
                self.erases |= 1 << v;
                columns[v] = columns[v].min(ways.named_column(t.first));
            }
            self.wrapped |= u64::from(t.x == 0 && t.then == Then::Glyph) << v;
            for (n, prints) in (0..t.own).zip(&mut self.prints) {
                let bytes = t.prints[usize::from(n)];
                prints[v] = if bytes > 0 { bytes } else { NEVER };
            }
        }
        self.rows.set(self.all.iter().map(|t| t.y));
        self.columns.set(self.all.iter().map(|t| t.x));
        let home = self.across(s, ways, Cursor::HOME);
        self.returned = home.saturating_add(1).to_array();
        let named = load(s, &rows).saturating_add(home.min(load(s, &columns)));
        self.absolute = named.to_array();
    }

    /// The bytes along the row from where `from` is on its own.
    #[inline(always)]
    fn across<S: Simd>(&mut self, s: S, ways: &mut Ways, from: Cursor) -> u8x64<S> {
        // Past the last column a cursor waits to wrap.
        let x = from.cell().map(|(x, _)| x);
        self.across.get(
            s,
            x.map_or(0, |x| x + 1),
            #[inline(always)]
            || {
                let mut across = ways.across_each(s, from, &self.columns);
                for v in ones(self.erases) {
                    let target = &self.all[v];
                    let kept = x.and_then(|x| target.from(x, false));
                    let first = kept.unwrap_or_else(|| ways.across(from, target.first));
                    let lane = &mut across.as_mut_slice()[v];
                    *lane = first.min(*lane);
                }
                // The column kept may be one to print on from.
                let Some(x) = x else { return across };
                for (to, prints) in (x + 1..).zip(&self.prints) {
                    let prints = load(s, prints).min(across);
                    across = self.columns.at(s, to).select(prints, across);
                }
                across
            },
        )
    }

    /// The bytes of the way to each target from `from`, none of them right
    /// after the stroke before it, and [`NEVER`] in the lanes past them. The
    /// one it [lands](Target::land) by takes no more: of the columns before
    /// it, only the one the cursor would keep, and the first to erase, are
    /// weighed here.
    #[inline(always)]
    pub fn from<S: Simd>(&mut self, s: S, ways: &mut Ways, from: Cursor) -> u8x64<S> {
        let (y, rows) = (from.row(), &self.rows);
        let back = self.down_left.get(
            s,
            y,
            #[inline(always)]
            || ways.down_each(s, y, rows, true),
        );
        let mut costs = load(s, &self.absolute).min(back.saturating_add(load(s, &self.returned)));
        // Only the terminal knows the column a drifting cursor would keep.
        if !matches!(from, Cursor::Adrift { .. }) {
            let kept = if matches!(from, Cursor::At { x: 0, .. }) || !ways.favors_left() {
                back
            } else {
                self.down.get(
                    s,
                    y,
                    #[inline(always)]
                    || ways.down_each(s, y, rows, false),
                )
            };
            costs = costs.min(kept.saturating_add(self.across(s, ways, from)));
        }
        if let Cursor::Wrapping { y } = from {
            // A glyph at the start of the next row rides the wrap.
            for v in ones(self.wrapped & self.rows.at(s, y + 1).to_bitmask()) {
                costs.as_mut_slice()[v] = 0;
            }
        }
        costs
    }
}

impl Term {
    /// What brings the terminal from where it stands to `target` with
    /// `pen`, `after` as in [`Target::from`].
    pub(in crate::renderer) fn lead(
        &mut self,
        target: Target,
        after: bool,
        pen: Pen,
    ) -> Option<Lead> {
        let change = self.pen.filter(|wire| !wire.in_table())?.to(pen);
        Lead::new(self.approach(target, after)?, change)
    }

    /// The way from where the cursor is to `target`, `after` as in
    /// [`Target::from`].
    fn approach(&mut self, target: Target, after: bool) -> Option<Approach> {
        let from = self.cursor?;
        let Landing { cost, start, way } = target.land(&mut self.ways, from, after);
        let to = (start, target.y);
        let step = self.caps.moves.along(way, from, to, self.width)?;
        debug_assert_eq!(
            step.encoded_len() + usize::from(target.from(start, after)?),
            usize::from(cost)
        );
        let split = target.x - target.own.min(target.x - start);
        Some(Approach { step, start, split })
    }

    /// Move the cursor to `(x, y)`, finishing by printing again what the
    /// terminal shows before it where that is cheaper: an approach with no
    /// stroke after it and no change of pen, as for a caret or an edit. It
    /// reads what the terminal shows, whatever is painted for the next
    /// frame.
    pub(crate) fn place(&mut self, out: &mut Out<'_>, x: u16, y: u16) {
        if self.cursor == Some(Cursor::At { x, y }) {
            return;
        }
        let end = usize::from(y) * self.w() + usize::from(x);
        let whole = |g: &Glyph| !g.is_continuation();
        let pen = self.pen.filter(|pen| {
            !pen.in_table() && self.holds(y) && self.shown.glyphs.get(end).is_some_and(whole)
        });
        let approach = pen.and_then(|pen| {
            let shown = &self.shown.view();
            let target = Target::over(self, shown, (x, y, Then::Edit), pen, None);
            self.approach(target, false)
        });
        let (Some(pen), Some(approach)) = (pen, approach) else {
            return self.move_to(out, x, y, false);
        };
        let cells = end - usize::from(x - approach.start)..end;
        out.bytes
            .emit((approach.step, Scalars(&self.shown.glyphs[cells.clone()])));
        self.shown.note_reprint(cells, !pen.hides());
        self.cursor = Some(Cursor::At { x, y });
    }
}

#[cfg(test)]
mod tests {
    use fearless_simd::{Level, dispatch};

    use super::*;

    /// The looked-up price of a way is what it writes, and pricing the ways
    /// to many targets at once comes to the same.
    #[test]
    fn a_way_is_priced_at_what_it_writes() {
        use Optimizations as O;
        const W: u16 = 30;
        const H: u16 = 12;
        let print = |x, y| Target {
            first: x - 3,
            prints: [1, 2, 5, 0],
            own: 1,
            ..Target::cell((x, y), Then::Glyph)
        };
        let erase = |x, y| {
            let op = EditOp::EraseRest {
                from: x / 2,
                blank: Pen::DEFAULT,
            };
            Target::edit(Edit { x, y, op })
        };
        let rows = [0, 1, 2, 5, 9, H - 1];
        let columns = [0, 3, 8, 9, 17, W - 2];
        let cells = || rows.iter().flat_map(|&y| columns.map(|x| (x, y)));
        let targets: Vec<_> = cells()
            .flat_map(|(x, y)| {
                let cell = Target::cell((x, y), Then::Glyph);
                [Some(cell), (x > 2).then(|| print(x, y)), Some(erase(x, y))]
            })
            .flatten()
            .collect();
        let row = |y| [Cursor::Wrapping { y }, Cursor::Adrift { y }];
        let spots = cells()
            .map(Cursor::from)
            .chain(rows.into_iter().flat_map(row));
        for optimizations in [
            O::empty(),
            O::CHA | O::BS | O::TABS | O::ONLCR,
            O::CHA | O::VPA | O::BS | O::TABS,
            O::all(),
        ] {
            for relative in [false, true] {
                let moves = Moves::new(optimizations, relative);
                let mut ways = Ways::new(moves, W, H);
                for some in targets.chunks(LANES) {
                    let mut side = Targets::default();
                    dispatch!(Level::baseline(), s => {
                        side.set(s, &mut ways, some.iter().copied());
                    });
                    for spot in spots.clone() {
                        let costs = dispatch!(Level::baseline(), s => {
                            side.from(s, &mut ways, spot).to_array()
                        });
                        for (target, cost) in some.iter().zip(costs) {
                            let landing = target.land(&mut ways, spot, false);
                            // A column before it may be cheaper to start from.
                            let before = landing.start < target.x;
                            assert!(
                                landing.cost == cost || before && landing.cost < cost,
                                "{spot:?} -> {target:?} by {landing:?}, not {cost}"
                            );
                            let to = (landing.start, target.y);
                            let (step, _) = moves.step(spot, to, W, target.then);
                            let printed = target.from(landing.start, false).unwrap();
                            assert_eq!(
                                step + usize::from(printed),
                                usize::from(landing.cost),
                                "{spot:?} -> {target:?} by {landing:?}"
                            );
                        }
                    }
                }
            }
        }
    }
}
