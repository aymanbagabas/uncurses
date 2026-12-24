//! Scheduling the writes of a frame. A stroke writes the same bytes
//! wherever it comes among the others, and so does an erase; only the moves
//! and pen changes between them depend on the order. So writes wait in a
//! [`Batch`], and go out along a [short path](super::path) from where the
//! terminal stands to what comes after them.

use std::ops::Range;

use fearless_simd::{Level, Simd, dispatch, prelude::*, u8x64};

use super::super::Pen;
use super::super::canvas::View;
use super::super::term::moves::{Moves, Then};
use super::super::term::{
    Cursor, Edit, EditOp, Known, LANES, Lead, Out, Places, Stroke, Table, Target, Targets, Term,
    Text, Ways,
};
use super::path::{Legs, Tour};

/// No more writes than this wait at once.
const CAPACITY: usize = 1024;

/// Where the terminal stands: its cursor, and its pen by its place in the
/// palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Head {
    cursor: Cursor,
    pen: u8,
}

/// What a batch leads into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Goal {
    /// Its own last write, which leaves the terminal somewhere no other can
    /// be priced from.
    Last,
    /// Something at a cell, with a pen, as far as either matters, that takes
    /// no more than `most` bytes to reach from anywhere.
    Rest {
        cell: Option<(u16, u16)>,
        pen: Option<Pen>,
        most: usize,
    },
}

impl Goal {
    /// Something that moves the cursor on its own.
    pub const ANYWHERE: Self = Self::Rest {
        cell: None,
        pen: None,
        most: 0,
    };

    /// Something at `cell`, with `pen` if that has a price.
    fn at(cell: (u16, u16), pen: Option<Pen>) -> Self {
        Self::Rest {
            cell: Some(cell),
            pen: pen.filter(|pen| !pen.in_table()),
            most: usize::MAX,
        }
    }
}

/// One write of a batch: at `target`, with `pen`, leaving `head`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Op {
    target: Target,
    pen: Pen,
    head: Head,
    /// The write that must come first, as it changes cells this one does.
    follows: Option<u16>,
    work: Work,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Work {
    /// A stroke, and an erase that goes on from its end with its pen, which
    /// takes neither a move nor a pen change there.
    Draw {
        stroke: Stroke,
        tail: Option<Edit>,
    },
    Edit(Edit),
}

impl Op {
    fn stroke(&self) -> Option<Stroke> {
        match self.work {
            Work::Draw { stroke, .. } => Some(stroke),
            Work::Edit(_) => None,
        }
    }

    /// Take `next` into this stroke, when it writes on with the same pen
    /// after one byte the terminal shows already: a move over it would take
    /// no less than printing it.
    fn append(&mut self, next: Stroke, at: &Target) -> bool {
        let Work::Draw {
            stroke, tail: None, ..
        } = &mut self.work
        else {
            return false;
        };
        let joins = (stroke.y, stroke.end + 1, stroke.pen) == (next.y, next.x, next.pen)
            && (stroke.text, next.text) == (Text::Ascii, Text::Ascii)
            && at.one_byte_on();
        if joins {
            stroke.end = next.end;
        }
        joins
    }

    /// Take `edit` in as the tail of this stroke, if it erases from where
    /// the stroke ends with the pen it leaves.
    fn erase(&mut self, edit: Edit) -> bool {
        let Work::Draw {
            stroke,
            tail: tail @ None,
            ..
        } = &mut self.work
        else {
            return false;
        };
        let goes_on = matches!(edit.op, EditOp::Erase { .. } | EditOp::EraseRest { .. })
            && matches!(self.head.cursor, Cursor::At { x, y } if y == edit.y
                && Target::edit(edit).from(x, false).is_some())
            && stroke.pen.erases_to(edit.blank());
        if goes_on {
            *tail = Some(edit);
        }
        goes_on
    }
}

/// What the writes of a batch have done to a row.
#[derive(Debug, Clone, Copy, Default)]
struct Row {
    /// The column after the last stroke, or where the last edit is.
    end: u16,
    /// The last write that edits it.
    edited: Option<u16>,
}

/// Strokes and edits waiting to go out together, in the order they came.
#[derive(Debug, Clone, Default)]
pub(in crate::renderer) struct Batch {
    ops: Vec<Op>,
    rows: Vec<Row>,
    palette: Palette,
    router: Router,
}

impl Batch {
    /// The pen the last write leaves.
    pub fn pen(&self) -> Option<Pen> {
        self.ops.last().map(|op| op.pen)
    }

    /// Where the last write leaves the cursor.
    pub fn exit(&self) -> Option<Cursor> {
        self.ops.last().map(|op| op.head.cursor)
    }

    /// Whether a write can wait: there is a known cursor and pen to price
    /// the way from.
    fn open(&self, term: &Term) -> bool {
        let known = || term.cursor.is_some() && term.pen.is_some_and(|pen| !pen.in_table());
        !self.ops.is_empty() || known()
    }

    fn add(&mut self, op: Op, end: u16) {
        let y = usize::from(op.target.y);
        if self.rows.len() <= y {
            self.rows.resize(y + 1, Row::default());
        }
        let row = &mut self.rows[y];
        row.end = row.end.max(end);
        if op.stroke().is_none() {
            row.edited = Some(self.ops.len() as u16);
        }
        self.ops.push(op);
    }

    fn row(&self, y: u16) -> Row {
        self.rows.get(usize::from(y)).copied().unwrap_or_default()
    }

    /// The last write that edits row `y`, if a stroke over `cols` must
    /// follow it: it changes some of them, or follows one that may.
    fn edited(&self, y: u16, cols: Range<u16>) -> Option<u16> {
        let i = self.row(y).edited?;
        let op = &self.ops[usize::from(i)];
        let (Work::Edit(edit)
        | Work::Draw {
            tail: Some(edit), ..
        }) = op.work
        else {
            return None;
        };
        (op.follows.is_some() || edit.reaches(cols)).then_some(i)
    }

    /// Queue `stroke` of `next`.
    #[inline]
    pub fn push(&mut self, term: &mut Term, out: &mut Out<'_>, next: &View<'_>, stroke: Stroke) {
        let Stroke {
            x,
            y,
            end,
            pen,
            text,
        } = stroke;
        let row = usize::from(y) * term.w();
        let splits =
            |x: u16| x < term.width && term.shown.glyphs[row + usize::from(x)].is_continuation();
        // A write that cuts a glyph the terminal shows changes cells past
        // its own, a row a band has yet to reach takes line feeds, and a pen
        // of the table has no price.
        if pen.in_table() || !term.holds(y) || splits(x) || splits(end) || !self.open(term) {
            self.flush(term, out, next, Goal::at((x, y), Some(pen)));
            return term.paint(out, next, stroke, None);
        }
        let before = self.ops.last().and_then(Op::stroke);
        let target = Target::over(term, next, (x, y, Then::Glyph), pen, before);
        let cursor = Cursor::after(end, y, term.width, term.caps.autowrap);
        let follows = self.edited(y, x..end);
        if let Some(last) = self.ops.last_mut()
            && last.append(stroke, &target)
        {
            (last.head.cursor, last.follows) = (cursor, last.follows.or(follows));
            self.rows[usize::from(y)].end = end;
            return;
        }
        let op = Op {
            target,
            pen,
            head: Head {
                cursor,
                pen: self.palette.place(pen),
            },
            follows,
            work: Work::Draw { stroke, tail: None },
        };
        self.add(op, end);
        // Where a cluster leaves the cursor, and a pen per cell the pen,
        // only the terminal knows once it has drawn them.
        if !matches!(text, Text::Ascii | Text::Scalars | Text::Glyphs) {
            self.flush(term, out, next, Goal::Last);
        } else if self.ops.len() == CAPACITY {
            self.flush(term, out, next, Goal::ANYWHERE);
        }
    }

    /// Queue `edit`, which the image takes now and the terminal when the
    /// batch goes out. Writes that reach its cells go out first.
    pub fn edit(&mut self, term: &mut Term, out: &mut Out<'_>, next: &View<'_>, edit: Edit) {
        let row = self.row(edit.y);
        if row.end > edit.first() {
            self.flush(term, out, next, Goal::at((edit.x, edit.y), None));
        }
        if !self.open(term) {
            return term.edit(out, edit);
        }
        term.take(edit);
        if self.ops.last_mut().is_some_and(|last| last.erase(edit)) {
            self.rows[usize::from(edit.y)].edited = Some(self.ops.len() as u16 - 1);
            return;
        }
        let pen = edit.pen(self.pen().or(term.pen));
        let op = Op {
            target: Target::edit(edit),
            pen,
            head: Head {
                cursor: (edit.x, edit.y).into(),
                pen: self.palette.place(pen),
            },
            follows: self.row(edit.y).edited,
            work: Work::Edit(edit),
        };
        self.add(op, edit.x);
    }

    /// Write the batch, on the way to `goal`.
    pub fn flush(&mut self, term: &mut Term, out: &mut Out<'_>, next: &View<'_>, goal: Goal) {
        if self.ops.is_empty() {
            return;
        }
        let known = "writes wait only behind a known cursor and pen";
        let start = Head {
            cursor: term.cursor.expect(known),
            pen: self.palette.place(term.pen.expect(known)),
        };
        let mut before = None;
        let prices = &mut Prices {
            palette: &mut self.palette,
            ways: &mut term.ways,
        };
        let ends = Ends {
            start,
            goal,
            moves: term.caps.moves,
            width: term.width,
        };
        let route = self.router.route(&mut self.ops, prices, ends);
        for (i, lead) in &mut route.legs {
            let after = before.replace(*i).is_some_and(|before| before + 1 == *i);
            let op = &route.ops[usize::from(*i)];
            match op.work {
                Work::Draw { stroke, tail } => {
                    if lead.is_none() {
                        *lead = term.lead(op.target, after, stroke.pen);
                    }
                    debug_assert_eq!(*lead, term.lead(op.target, after, stroke.pen));
                    term.paint(out, next, stroke, lead.as_ref());
                    if let Some(edit) = tail {
                        term.write(out, edit, op.pen);
                    }
                }
                Work::Edit(edit) => term.write(out, edit, op.pen),
            }
        }
        for op in &route.ops {
            self.rows[usize::from(op.target.y)] = Row::default();
        }
        self.ops.clear();
        self.palette.tidy();
    }
}

/// What the way through a batch depends on, but for its writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ends {
    start: Head,
    goal: Goal,
    moves: Moves,
    width: u16,
}

/// The way through a batch: its writes in the order they go out, each with
/// what leads to it once that was worked out.
#[derive(Debug, Clone)]
struct Route {
    ends: Ends,
    /// What it took from the start it was found for to its first write.
    entry: u8,
    ops: Vec<Op>,
    legs: Vec<(u16, Option<Lead>)>,
}

impl Route {
    /// The writes whose order is not worth finding again for one byte.
    const WORTH: usize = 16;

    /// Whether this is a way through `ops` between `ends` too: the same
    /// writes, and a start that takes hardly more to its first one than when
    /// it was found, so it is about as short as it was then.
    fn serves(&mut self, ops: &[Op], prices: &mut Prices<'_>, ends: Ends) -> bool {
        let Ends { start, .. } = ends;
        if (Ends { start, ..self.ends }) != ends || self.ops != ops {
            return false;
        }
        if self.ends.start != start {
            let op = |i: u16| &ops[usize::from(i)];
            let spare = (ops.len() / Self::WORTH) as u8;
            if prices.entry(start, op(self.legs[0].0)) > self.entry.saturating_add(spare) {
                return false;
            }
            // An edit leaves the pen it finds, and may leave the cursor
            // where it found it, so what leads on from there changes too.
            for (i, lead) in &mut self.legs {
                *lead = None;
                if op(*i).stroke().is_some() {
                    break;
                }
            }
            self.ends = ends;
        }
        true
    }
}

/// Finds the order the writes of a batch go out in.
#[derive(Debug, Clone)]
struct Router {
    level: Level,
    order: Vec<u16>,
    /// The last routes found, the latest first. No write holds the text it
    /// writes, so a clock or a spinner takes one route tick after tick.
    routes: Vec<Route>,
    /// The turn each write takes, by its pen.
    turns: Vec<u8>,
    targets: Targets,
    /// The pens of the targets.
    pens: Places,
    /// The changes to them.
    changes: Known,
    legs: Legs,
}

impl Default for Router {
    fn default() -> Self {
        Self {
            level: Level::new(),
            order: Vec::new(),
            routes: Vec::with_capacity(Self::ROUTES),
            turns: Vec::new(),
            targets: Targets::default(),
            pens: Places::default(),
            changes: Known::default(),
            legs: Legs::default(),
        }
    }
}

/// What the way from one write to the next is priced by: the pens, and the
/// moves.
struct Prices<'a> {
    palette: &'a mut Palette,
    ways: &'a mut Ways,
}

impl Prices<'_> {
    /// The bytes from `start` to `op`.
    fn entry(&mut self, start: Head, op: &Op) -> u8 {
        let landing = op.target.land(self.ways, start.cursor, false);
        landing
            .cost
            .saturating_add(self.palette.change(start.pen, op.head.pen))
    }
}

impl Router {
    /// How many routes to keep: enough for the few batches of each of two
    /// frames in turn.
    const ROUTES: usize = 8;

    /// The way through `ops` between `ends`, as it was found before or now.
    fn route(&mut self, ops: &mut Vec<Op>, prices: &mut Prices<'_>, ends: Ends) -> &mut Route {
        let again = |route: &mut Route| route.serves(ops, prices, ends);
        if let Some(at) = self.routes.iter_mut().position(again) {
            self.routes[..=at].rotate_right(1);
        } else {
            self.order(ops, prices, ends);
            // The route unused the longest leaves its room to the new one.
            let spare = if self.routes.len() == Self::ROUTES {
                self.routes.pop()
            } else {
                None
            };
            let (mut room, mut legs) = spare.map(|r| (r.ops, r.legs)).unwrap_or_default();
            room.clear();
            legs.clear();
            legs.extend(self.order.iter().map(|&i| (i, None)));
            let ops = std::mem::replace(ops, room);
            let entry = prices.entry(ends.start, &ops[usize::from(legs[0].0)]);
            self.routes.insert(
                0,
                Route {
                    ends,
                    entry,
                    ops,
                    legs,
                },
            );
        }
        &mut self.routes[0]
    }

    /// Order `ops` from one of `ends` to the other.
    fn order(&mut self, ops: &[Op], prices: &mut Prices<'_>, ends: Ends) {
        self.order.clear();
        self.order.extend(0..ops.len() as u16);
        let free = ops.len() - usize::from(ends.goal == Goal::Last);
        // Writes in hardly a pen twice, as of a gradient, have the pens to
        // price and nothing to gain from it.
        if free < 2 || prices.palette.full() {
            return;
        }
        const WINDOW: usize = LANES - 1;
        if free > WINDOW {
            // More than fit side by side: the writes of a pen come together
            // first, so that those worth joining are close.
            self.take_turns(&ops[..free], prices, ends.start);
            let turns = &self.turns;
            self.order[..free].sort_by_key(|&i| turns[usize::from(i)]);
        }
        for at in (0..free).step_by(WINDOW) {
            let window = at..free.min(at + WINDOW);
            dispatch!(self.level, s => self.shorten(s, ops, window, prices, ends));
        }
    }

    /// Shorten the way through the writes at `window` of the order, from
    /// the one before to the one after or the goal.
    #[inline(always)]
    fn shorten<S: Simd>(
        &mut self,
        s: S,
        ops: &[Op],
        window: Range<usize>,
        prices: &mut Prices<'_>,
        Ends { start, goal, .. }: Ends,
    ) {
        let op = |i: &u16| &ops[usize::from(*i)];
        let before = window.start.checked_sub(1).map(|at| self.order[at]);
        let after = self.order.get(window.end).copied();
        let mut ids = [0; LANES];
        let ids = &mut ids[..=window.len()];
        ids[1..].copy_from_slice(&self.order[window.clone()]);
        // Stop 0 is what comes before as one leaves it, and what comes after
        // as one gets there.
        let to = std::iter::once(after.as_ref().unwrap_or(&ids[1])).chain(&ids[1..]);
        self.targets
            .set(s, prices.ways, to.clone().map(|i| op(i).target));
        self.changes.clear();
        self.pens.set(to.map(|i| op(i).head.pen.into()));
        let from = std::iter::once(before.as_ref()).chain(ids[1..].iter().map(Some));
        for (u, from) in from.enumerate() {
            let head = from.map_or(start, |i| op(i).head);
            let moves = self.targets.from(s, prices.ways, head.cursor);
            let changes = (prices.palette).change_each(s, head.pen, &self.pens, &mut self.changes);
            let mut legs = [0; LANES];
            moves.saturating_add(changes).store_array(&mut legs);
            if after.is_none() {
                legs[0] = goal.cost(prices, head);
            }
            self.legs.set(u, &legs);
        }
        // What only the write right before another changes: the old pen may
        // print cells between the two.
        for v in 1..ids.len() {
            let Op {
                target,
                follows,
                head: Head { pen, .. },
                ..
            } = *op(&ids[v]);
            let lane = |i: u16| ids[1..].iter().position(|&id| id == i).map(|at| at + 1);
            if target.takes_the_old_pen()
                && let Some(u) = lane(ids[v] - 1)
            {
                let head = op(&ids[u]).head;
                let landing = target.land(prices.ways, head.cursor, true);
                let change = prices.palette.change(head.pen, pen);
                self.legs.set_one(u, v, landing.cost.saturating_add(change));
            }
            if let Some(first) = follows.and_then(lane) {
                self.legs.keep_behind(first, v);
            }
        }
        let mut tour = Tour::new(ids.len());
        tour.shorten(s, &mut self.legs);
        for (at, &stop) in window.zip(tour.path()) {
            self.order[at] = ids[usize::from(stop)];
        }
    }

    /// Give each write the turn of its pen, or of the write it follows if
    /// that is later.
    ///
    /// The pens take turns from the start on, each time the one nearest by
    /// the way to its first write and its change. Many take turns as they
    /// came.
    fn take_turns(&mut self, ops: &[Op], prices: &mut Prices<'_>, start: Head) {
        const NEAREST: usize = 16;
        let mut seen = [false; PENS];
        // The first and last write of each pen, as they came.
        let mut pens: Vec<(&Op, &Op)> = Vec::new();
        for op in ops {
            if std::mem::replace(&mut seen[usize::from(op.head.pen)], true) {
                let ours = pens.iter_mut().find(|(first, _)| first.pen == op.pen);
                ours.expect("a pen seen").1 = op;
            } else {
                pens.push((op, op));
            }
        }
        let mut turns = [0; PENS];
        let mut head = start;
        for turn in 0..pens.len() {
            if pens.len() <= NEAREST {
                let cost = |&k: &usize| {
                    let to = pens[k].0;
                    let change = prices.palette.change(head.pen, to.head.pen);
                    change.saturating_add(to.target.land(prices.ways, head.cursor, false).cost)
                };
                let nearest = (turn..pens.len()).min_by_key(cost);
                pens.swap(turn, nearest.unwrap_or(turn));
            }
            head = pens[turn].1.head;
            turns[usize::from(head.pen)] = turn as u8;
        }
        self.turns.clear();
        for op in ops {
            let first = op.follows.map_or(0, |i| self.turns[usize::from(i)]);
            self.turns.push(first.max(turns[usize::from(op.head.pen)]));
        }
    }
}

impl Goal {
    /// The bytes to there from `head`.
    fn cost(self, prices: &mut Prices<'_>, head: Head) -> u8 {
        let Self::Rest { cell, pen, most } = self else {
            unreachable!("the last write is the goal");
        };
        let motion = cell.map_or(0, |to| prices.ways.cheapest(head.cursor, to, Then::Edit).0);
        let change = pen.map_or(0, |pen| {
            let pen = prices.palette.place(pen);
            prices.palette.change(head.pen, pen)
        });
        motion.saturating_add(change).min(most.min(255) as u8)
    }
}

/// The most pens a palette has places for.
const PENS: usize = 64;

/// The pens of a batch and of those before it, as most frames draw with the
/// pens of the last, and the bytes of the changes between them.
#[derive(Debug, Clone)]
struct Palette {
    pens: Vec<Pen>,
    changes: Table,
}

impl Default for Palette {
    fn default() -> Self {
        Self {
            pens: Vec::with_capacity(PENS),
            changes: Table::new(PENS),
        }
    }
}

impl Palette {
    /// Whether pens past the last place share it, and have no price.
    fn full(&self) -> bool {
        self.pens.len() == PENS
    }

    /// Between batches, make room for as many pens as any may price.
    fn tidy(&mut self) {
        if self.pens.len() > PENS / 2 {
            *self = Self::default();
        }
    }

    #[inline]
    fn place(&mut self, pen: Pen) -> u8 {
        let known = self.pens.iter().rposition(|&p| p == pen);
        let place = known.unwrap_or_else(|| {
            if !self.full() {
                self.pens.push(pen);
            }
            self.pens.len() - 1
        });
        place as u8
    }

    /// The bytes of the change from the pen at `from` to the one at `to`.
    #[inline(always)]
    fn change(&mut self, from: u8, to: u8) -> u8 {
        let pen = |at: u8| self.pens[usize::from(at)];
        let price = || pen(from).cost_to(pen(to));
        self.changes.get(from.into(), to.into(), price)
    }

    /// Those of the changes from there to each of `to`, `known` once asked.
    #[inline(always)]
    fn change_each<S: Simd>(&mut self, s: S, from: u8, to: &Places, known: &mut Known) -> u8x64<S> {
        let pens = &self.pens;
        let price = |to: u16| pens[usize::from(from)].cost_to(pens[usize::from(to)]);
        let from = u16::from(from);
        known.get(
            s,
            from,
            #[inline(always)]
            || self.changes.each(s, from, to, price),
        )
    }
}
