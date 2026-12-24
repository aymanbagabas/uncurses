//! Scheduling disjoint writes. Each movable stroke fixes the cursor and pen on exit.
//! The text therefore costs the same in every order. Only the transitions
//! between strokes matter. The last operation fixes the state consumed by
//! subsequent operations. It can be a move back to the required exit.

use std::ops::Range;

use super::super::canvas::View;
use super::super::term::moves::{Moves, Then};
use super::super::term::{Approach, Cursor, Edit, Out, Scalars, Stroke, Term, Text};
use super::super::{Glyph, Pen};
use super::path;
use crate::ansi::emit::Sink;

/// No more than this many strokes are buffered at once.
const CAPACITY: usize = 1024;
/// Enough for several batches on each of two alternating frames.
const SCHEDULES: usize = 8;

/// What a write leaves: where the cursor stands, and the pen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Head {
    cursor: Cursor,
    pen: Pen,
}

impl Head {
    fn current(term: &Term) -> Option<Self> {
        let cursor = term.cursor?;
        let pen = term.pen.filter(|p| !p.in_table())?;
        Some(Self { cursor, pen })
    }
}

/// How to finish a move by printing unchanged text. For each possible
/// landing point, keep the literal byte count (zero means unavailable).
/// The suffix uses the new pen. Only the preceding stroke in row order
/// can also print a prefix with its old pen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Prefix {
    bytes: [u8; 4],
    suffix: u16,
}

impl Prefix {
    fn new(
        term: &Term,
        next: &View<'_>,
        (x, y): (u16, u16),
        pen: Pen,
        previous: Option<&Run>,
    ) -> Self {
        let row = usize::from(y) * term.w();
        let prev = previous.map(|r| r.stroke).filter(|s| s.y == y);
        let mut result = Self::default();
        let mut size = 0;
        // CUF can skip a gap of up to nine cells for four bytes.
        // Scan backwards, accepting only complete unchanged scalars.
        for n in 1..=x.min(result.bytes.len() as u16) {
            let i = row + usize::from(x - n);
            let (g, p) = (next.glyphs[i], next.pens[i]);
            if g == Glyph::UNKNOWN
                || g.cluster_index().is_some()
                || term.shown.glyphs[i] != g
                || term.shown.pens[i] != p
            {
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
            if result.suffix + width == n && pen.draws(g, p) {
                result.suffix = n;
            } else if !prev.is_some_and(|s| s.end <= x - n && s.pen.draws(g, p)) {
                break;
            }
            result.bytes[usize::from(n - 1)] = size;
        }
        result
    }

    /// The landing point must be a glyph boundary. Only moves from
    /// the original predecessor may rely on the old pen.
    fn landing(self, x: u16, start: u16, consecutive: bool) -> Option<(usize, u16)> {
        let n = x.checked_sub(start)?;
        let &bytes = self.bytes.get(usize::from(n.checked_sub(1)?))?;
        (bytes > 0 && (n <= self.suffix || consecutive))
            .then_some((usize::from(bytes), x - n.min(self.suffix)))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Run {
    stroke: Stroke,
    prefix: Prefix,
}

impl Run {
    /// Whether the run can go anywhere in its batch: its text is priced
    /// alone, and the head it leaves follows from its extent.
    fn plain(self) -> bool {
        matches!(self.stroke.text, Text::Ascii | Text::Scalars | Text::Glyphs)
    }

    /// Whether a move can bring the cursor back to where the run leaves it.
    /// None can recreate a pending wrap.
    fn returns(self, width: u16) -> bool {
        self.plain() && self.stroke.end < width
    }

    /// In a line of ASCII text, two words separated by one
    /// printable byte can share their encoder. Any explicit motion
    /// across that gap would cost at least as much as the byte.
    fn append(&mut self, next: Self) -> bool {
        let (a, b) = (self.stroke, next.stroke);
        if a.y == b.y
            && a.pen == b.pen
            && a.end + 1 == b.x
            && a.text == Text::Ascii
            && b.text == Text::Ascii
            && next.prefix.suffix != 0
            && next.prefix.bytes[0] == 1
        {
            self.stroke.end = b.end;
            return true;
        }
        false
    }

    fn exit(self, width: u16, autowrap: bool) -> Head {
        let Stroke { end, y, pen, .. } = self.stroke;
        let cursor = Cursor::after(end, y, width, autowrap);
        Head { cursor, pen }
    }
}

/// Strokes and edits waiting to go out together, in the order they came.
#[derive(Clone, Debug, Default)]
pub(in crate::renderer) struct Batch {
    runs: Vec<Run>,
    /// Each edit, after the runs that came before it.
    edits: Vec<(usize, Edit)>,
    plans: Vec<Schedule>,
    scratch: Scratch,
}

impl Batch {
    fn is_empty(&self) -> bool {
        self.runs.is_empty() && self.edits.is_empty()
    }

    pub fn last_pen(&self) -> Option<Pen> {
        self.runs.last().map(|r| r.stroke.pen)
    }

    /// Where the last stroke leaves the cursor, column and row.
    pub fn last_exit(&self) -> Option<(u16, u16)> {
        self.runs.last().map(|r| (r.stroke.end, r.stroke.y))
    }

    #[inline]
    pub fn push(&mut self, term: &mut Term, out: &mut Out<'_>, next: &View<'_>, stroke: Stroke) {
        let row = usize::from(stroke.y) * term.w();
        // Both frames must have glyph boundaries at both ends. The
        // renderer already guarantees this in the destination frame.
        // Rows a band has yet to reach take line feeds, which only a
        // direct move writes.
        if stroke.pen.in_table()
            || !term.holds(stroke.y)
            || term.shown.glyphs[row + usize::from(stroke.x)].is_continuation()
            || (stroke.end < term.width
                && term.shown.glyphs[row + usize::from(stroke.end)].is_continuation())
            || self.is_empty() && Head::current(term).is_none()
        {
            self.flush(term, out, next);
            term.paint(out, next, stroke, None);
            return;
        }
        if self.runs.len() == CAPACITY {
            self.flush(term, out, next);
        }
        let at = (stroke.x, stroke.y);
        let prefix = Prefix::new(term, next, at, stroke.pen, self.runs.last());
        let run = Run { stroke, prefix };
        // No run joins one an edit came after.
        let open = self
            .edits
            .last()
            .is_none_or(|&(at, _)| at < self.runs.len());
        if !(open && self.runs.last_mut().is_some_and(|prev| prev.append(run))) {
            self.runs.push(run);
        }
        // Neither cluster width nor a per-cell pen is needed to price an
        // incoming edge. Finish the batch here so that nothing depends on
        // that exit until the terminal executes it.
        if !run.plain() {
            self.flush(term, out, next);
        }
    }

    /// Queue `edit`, which the image takes now and the terminal when the
    /// batch goes out. Queued strokes that reach its cells go out first.
    pub fn edit(&mut self, term: &mut Term, out: &mut Out<'_>, next: &View<'_>, edit: Edit) {
        if self
            .runs
            .iter()
            .any(|r| r.stroke.y == edit.y && r.stroke.end > edit.first())
        {
            self.flush(term, out, next);
        }
        if self.is_empty() && Head::current(term).is_none() {
            return term.edit(out, edit);
        }
        term.take(edit);
        self.edits.push((self.runs.len(), edit));
    }

    /// Write the batch in the [order](Order) whose estimate costs less, and
    /// search a route only for the strokes it writes.
    pub fn flush(&mut self, term: &mut Term, out: &mut Out<'_>, next: &View<'_>) {
        let n = self.runs.len();
        if self.edits.is_empty() {
            self.route(term, out, next, 0..n);
            self.runs.clear();
            return;
        }
        let start = Head::current(term).expect("edits wait only behind a known cursor and pen");
        let edits = std::mem::take(&mut self.edits);
        let price = |batch: &mut Self, order: Order| {
            let mut at = (0, start);
            for (runs, edit) in order.steps(&edits, n) {
                at = batch.estimate(term, at, runs);
                if let Some(edit) = edit {
                    let (more, cursor, pen) = term.edit_price(edit, at.1.cursor, at.1.pen);
                    at = (at.0 + more, Head { cursor, pen });
                }
            }
            at.0
        };
        let ahead = price(self, Order::EditsFirst);
        let order = if ahead < price(self, Order::AsCame) {
            Order::EditsFirst
        } else {
            Order::AsCame
        };
        for (runs, edit) in order.steps(&edits, n) {
            self.route(term, out, next, runs);
            if let Some(edit) = edit {
                term.write(out, edit);
            }
        }
        self.runs.clear();
        self.edits = edits;
        self.edits.clear();
    }

    /// About what routing `runs` from `(cost, head)` comes to, by the
    /// cheaper of their own order and the one grouped by pen, before any
    /// search; and where it leaves the cursor and pen.
    fn estimate(
        &mut self,
        term: &Term,
        (cost, start): (usize, Head),
        runs: Range<usize>,
    ) -> (usize, Head) {
        if runs.is_empty() {
            return (cost, start);
        }
        let exit = self.runs[runs.end - 1].exit(term.width, term.caps.autowrap);
        let route = Route::new(term, start, &self.runs[runs]);
        let n = route.runs.len();
        let price = |order: &[usize]| {
            let mut from = None;
            let mut total = 0;
            for &i in order {
                total += route.cost(from, i, false);
                from = Some(i);
            }
            total
        };
        let order = &mut self.scratch.order;
        order.clear();
        order.extend(0..n);
        let mut best = price(order);
        if n > 2 {
            self.scratch.rank(&route);
            let Scratch { order, ranks, .. } = &mut self.scratch;
            // The last run stays last, where it leaves the cursor.
            let key = |i: usize| {
                let s = route.runs[i].stroke;
                (i == n - 1, ranks[i], s.y, s.x)
            };
            order.sort_unstable_by_key(|&i| key(i));
            best = best.min(price(order));
        }
        (cost + best, exit)
    }

    /// Write `runs` from where the cursor is.
    fn route(&mut self, term: &mut Term, out: &mut Out<'_>, next: &View<'_>, runs: Range<usize>) {
        if runs.is_empty() {
            return;
        }
        let start = Head::current(term).expect("only plain moves can start a batch");
        let route = Route::new(term, start, &self.runs[runs]);
        let Some(schedule) = Self::schedule(&mut self.plans, &mut self.scratch, &route) else {
            for (i, run) in route.runs.iter().enumerate() {
                let approach = route.approach(i.checked_sub(1), i).1;
                term.paint(out, next, run.stroke, Some(approach));
            }
            return;
        };
        for &(i, approach) in &schedule.code {
            term.paint(out, next, route.runs[usize::from(i)].stroke, Some(approach));
        }
        if schedule.restore {
            let exit = route.exit(route.runs.len() - 1);
            let Cursor::At { x, y } = exit.cursor else {
                unreachable!("only a run that returns is restored");
            };
            term.move_to(out, x, y, false);
            term.set_pen(out, exit.pen);
        }
    }

    /// The schedule for `route`, kept or compiled, or `None` where the runs
    /// go in the order they came.
    fn schedule<'a>(
        plans: &'a mut Vec<Schedule>,
        scratch: &mut Scratch,
        route: &Route<'_>,
    ) -> Option<&'a Schedule> {
        let runs = route.runs;
        if runs.len() == 1 || runs.len() == 2 && !runs[1].returns(route.width) {
            return None;
        }
        // Keep the most recently used schedules first. Several batches can
        // recur between edits on alternating frames.
        let index = plans
            .iter()
            .position(|s| s.matches(route))
            .unwrap_or_else(|| {
                if plans.len() < SCHEDULES {
                    plans.push(Schedule::default());
                }
                let i = plans.len() - 1;
                plans[i].compile(route, scratch);
                i
            });
        plans[..=index].rotate_right(1);
        Some(&plans[0])
    }
}

/// Where a batch's edits go among its strokes. Either leaves every cell the
/// same, as no edit reaches a stroke that came before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Order {
    /// Each edit between the strokes it came between.
    AsCame,
    /// Every edit first, then one route through all the strokes.
    EditsFirst,
}

impl Order {
    /// The batch as it goes out: each span of the `n` runs, then the edit
    /// after it, the last span with none. Each edit came after the number
    /// of runs it is queued with.
    fn steps(
        self,
        edits: &[(usize, Edit)],
        n: usize,
    ) -> impl Iterator<Item = (Range<usize>, Option<Edit>)> + '_ {
        let cut = move |k: usize| match (self, edits.get(k)) {
            (_, None) => n,
            (Self::AsCame, Some(&(at, _))) => at,
            (Self::EditsFirst, Some(_)) => 0,
        };
        (0..=edits.len()).map(move |k| {
            let from = k.checked_sub(1).map_or(0, cut);
            (from..cut(k), edits.get(k).map(|&(_, edit)| edit))
        })
    }
}

/// The planner only sees initial state and the independent writes. It
/// cannot read the framebuffer or mutate the terminal.
struct Route<'a> {
    moves: Moves,
    width: u16,
    autowrap: bool,
    start: Head,
    runs: &'a [Run],
}

impl<'a> Route<'a> {
    fn new(term: &Term, start: Head, runs: &'a [Run]) -> Self {
        Self {
            moves: term.caps.moves,
            width: term.width,
            autowrap: term.caps.autowrap,
            start,
            runs,
        }
    }

    fn exit(&self, i: usize) -> Head {
        self.runs[i].exit(self.width, self.autowrap)
    }

    fn source(&self, from: Option<usize>) -> Head {
        from.map_or(self.start, |i| self.exit(i))
    }

    /// An extra destination represents the original exit. It consumes
    /// motion and pen changes, but has no text or printable prefix.
    #[inline]
    fn cost(&self, from: Option<usize>, to: usize, single: bool) -> usize {
        let a = self.source(from);
        let (motion, pen) = if to == self.runs.len() {
            let b = self.exit(to - 1);
            let Cursor::At { x, y } = b.cursor else {
                unreachable!("only a run that returns is restored");
            };
            let step = self
                .moves
                .step_from(a.cursor, (x, y), self.width, Then::Edit);
            (step.0, b.pen)
        } else {
            (self.approach(from, to).0, self.runs[to].stroke.pen)
        };
        if single {
            // The initial SGR is common to all orders.
            motion
        } else {
            motion + a.pen.cost_to(pen)
        }
    }

    #[inline(always)]
    fn approach(&self, from: Option<usize>, to: usize) -> (usize, Approach) {
        let Run { stroke, prefix } = self.runs[to];
        prefix.approach(
            self.moves,
            self.width,
            self.source(from),
            ((stroke.x, stroke.y), Then::Glyph),
            from.is_some_and(|i| i + 1 == to),
        )
    }
}

impl Prefix {
    /// Land at the target, the old column, or a tab stop, with `then`
    /// written at the target. Printable suffixes are priced in UTF-8 bytes
    /// on either side of the SGR.
    #[inline(always)]
    fn approach(
        self,
        moves: Moves,
        width: u16,
        a: Head,
        ((x, y), then): ((u16, u16), Then),
        consecutive: bool,
    ) -> (usize, Approach) {
        let candidate = |start, split, size| {
            // Landing short of the target prints the cells between.
            let then = if start < x { Then::Glyph } else { then };
            let (bytes, step) = moves.step_from(a.cursor, (start, y), width, then);
            (bytes + size, Approach { step, start, split })
        };
        let mut best = candidate(x, x, 0);
        if best.0 == 0 || self == Self::default() {
            return best;
        }
        let stop = moves.stop_at_or_before(x).unwrap_or(0);
        // A cursor on a known column may land where it is.
        let old = a.cursor.cell().map_or(stop, |(x, _)| x);
        for at in [old, stop] {
            if let Some((bytes, split)) = self.landing(x, at, consecutive)
                && bytes <= best.0
            {
                let price = candidate(at, split, bytes);
                if price.0 < best.0 {
                    best = price;
                }
            }
        }
        best
    }
}

impl Term {
    /// Move the cursor to `(x, y)`, finishing by printing again what the
    /// terminal shows before it where that is cheaper: an approach with no
    /// following stroke and no pen change, as for a caret or an edit. Read
    /// what is on screen, even if the caller has already started painting
    /// the next frame.
    pub(crate) fn place(&mut self, out: &mut Out<'_>, x: u16, y: u16) {
        if self.cursor == Some(Cursor::At { x, y }) {
            return;
        }
        let end = usize::from(y) * self.w() + usize::from(x);
        if let Some(from) = Head::current(self)
            && self.holds(y)
            && self
                .shown
                .glyphs
                .get(end)
                .is_some_and(|g| !g.is_continuation())
        {
            let prefix = Prefix::new(self, &self.shown.view(), (x, y), from.pen, None);
            let (_, plan) = prefix.approach(
                self.caps.moves,
                self.width,
                from,
                ((x, y), Then::Edit),
                false,
            );
            let start = end - usize::from(x - plan.start);
            out.bytes
                .emit((plan.step, Scalars(&self.shown.glyphs[start..end])));
            self.shown.note_reprint(start..end, !from.pen.hides());
            self.cursor = Some(Cursor::At { x, y });
        } else {
            self.move_to(out, x, y, false);
        }
    }
}

/// A schedule reads its payload from this frame. Only the positions and
/// possible prefix landings affect the moves. Every interior run is
/// plain by construction. A return also requires a last run that returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Geometry {
    x: u16,
    end: u16,
    y: u16,
    prefix: Prefix,
}

impl From<&Run> for Geometry {
    fn from(run: &Run) -> Self {
        let Stroke { x, end, y, .. } = run.stroke;
        Self {
            x,
            end,
            y,
            prefix: run.prefix,
        }
    }
}

/// What a route starts from, and what its moves cost by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Source {
    moves: Moves,
    width: u16,
    autowrap: bool,
    start: Head,
}

impl Source {
    fn of(route: &Route<'_>) -> Self {
        Self {
            moves: route.moves,
            width: route.width,
            autowrap: route.autowrap,
            start: route.start,
        }
    }
}

/// Retain instructions and their preconditions. The glyphs, encoding and
/// actual SGR come from the current frame. With one pen the initial SGR
/// is common to every order, even if that pen changes between frames.
#[derive(Clone, Debug, Default)]
struct Schedule {
    layout: Vec<Geometry>,
    // Empty for monochrome batches.
    palette: Vec<Pen>,
    source: Option<Source>,
    restore: bool,
    code: Vec<(u16, Approach)>,
}

impl Schedule {
    fn matches(&self, route: &Route<'_>) -> bool {
        // One pen opens every order alike, whatever the terminal holds.
        let single = self.palette.is_empty();
        let mut source = Source::of(route);
        if single {
            source.start.pen = self.source.map_or(source.start.pen, |old| old.start.pen);
        }
        if self.source != Some(source)
            || self.layout.len() != route.runs.len()
            || self.restore && !route.runs.last().unwrap().returns(route.width)
        {
            return false;
        }
        let first = route.runs[0].stroke.pen;
        self.layout
            .iter()
            .zip(route.runs)
            .enumerate()
            .all(|(i, (saved, run))| {
                let pen = if single { first } else { self.palette[i] };
                run.stroke.pen == pen && *saved == Geometry::from(run)
            })
    }

    fn compile(&mut self, route: &Route<'_>, scratch: &mut Scratch) {
        let runs = route.runs;
        let last = runs.last().unwrap().stroke.pen;
        let single = runs.iter().all(|r| r.stroke.pen == last);
        self.palette.clear();
        if !single {
            self.palette.extend(runs.iter().map(|r| r.stroke.pen));
        }
        self.layout.clear();
        self.layout.extend(runs.iter().map(Geometry::from));
        self.source = Some(Source::of(route));
        let n = runs.len();
        let flexible = runs[n - 1].returns(route.width);
        scratch.rank(route);
        let Scratch {
            order,
            spare,
            ranks,
            ..
        } = scratch;
        // Each pen's strokes together, in reading order or by columns.
        let group = |i: usize| (i == n - 1, ranks[i]);
        let rows = |i: usize| (group(i), runs[i].stroke.y, runs[i].stroke.x);
        let columns = |i: usize| (group(i), runs[i].stroke.x, runs[i].stroke.y);
        path::choose(
            order,
            spare,
            n + usize::from(flexible),
            [&rows, &columns],
            |a, b| route.cost(a, b, single),
        );
        if flexible {
            order.pop();
        }
        self.restore = order[n - 1] != n - 1;
        self.code.clear();
        let mut from = None;
        for &i in order.iter() {
            const {
                assert!(CAPACITY <= u16::MAX as usize);
            }
            self.code.push((i as u16, route.approach(from, i).1));
            from = Some(i);
        }
    }
}

/// Buffers for compiling a schedule.
#[derive(Clone, Debug, Default)]
struct Scratch {
    order: Vec<usize>,
    spare: Vec<usize>,
    /// Each run's place among the pens of its batch.
    ranks: Vec<u16>,
    /// Each pen's first and last run in reading order, and its place
    /// among the pens in the order of their bits.
    groups: Vec<(usize, usize, u16)>,
}

/// No more pens than this are chained by their transitions.
const CHAINED: usize = 16;

impl Scratch {
    /// Rank the pens of a batch: the pen it ends with last, and before it
    /// the others in the order a route through them costs least, each
    /// chosen greedily for the SGR and the move from the last stroke of the
    /// pen before. With many pens, they keep the order of their bits.
    fn rank(&mut self, route: &Route<'_>) {
        let runs = route.runs;
        let last = runs.last().unwrap().stroke.pen;
        self.spare.clear();
        self.spare.extend(0..runs.len());
        self.spare.sort_unstable_by_key(|&i| {
            let s = runs[i].stroke;
            (s.pen == last, s.pen.0, s.y, s.x)
        });
        self.groups.clear();
        self.ranks.clear();
        self.ranks.resize(runs.len(), 0);
        for (k, &i) in self.spare.iter().enumerate() {
            if k == 0 || runs[i].stroke.pen != runs[self.spare[k - 1]].stroke.pen {
                self.groups.push((i, i, self.groups.len() as u16));
            }
            let group = self.groups.last_mut().unwrap();
            group.1 = i;
            self.ranks[i] = group.2;
        }
        let count = self.groups.len();
        if !(3..=CHAINED).contains(&count) {
            return;
        }
        // The last pen stays last.
        let mut from = None;
        for k in 0..count - 2 {
            let next = (k..count - 1)
                .min_by_key(|&g| route.cost(from, self.groups[g].0, false))
                .unwrap();
            self.groups.swap(k, next);
            from = Some(self.groups[k].1);
        }
        let mut place = [0; CHAINED];
        for (k, &(.., bits)) in self.groups.iter().enumerate() {
            place[usize::from(bits)] = k as u16;
        }
        for rank in &mut self.ranks {
            *rank = place[usize::from(*rank)];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renderer::term::EditOp;

    /// Either order writes every run once, in the order they came, and each
    /// edit after the runs it came after, or after none.
    #[test]
    fn both_orders_write_each_run_once_around_the_edits() {
        let edit = |x| Edit {
            x,
            y: 0,
            op: EditOp::Shift(-1),
        };
        for queued in [
            vec![],
            vec![0],
            vec![0, 0],
            vec![2, 2, 5],
            vec![1, 3, 6],
            vec![6],
        ] {
            let n = 6;
            let edits: Vec<_> = queued.iter().map(|&at| (at, edit(at as u16))).collect();
            for order in [Order::AsCame, Order::EditsFirst] {
                let (mut runs, mut written) = (0, Vec::new());
                for (span, edit) in order.steps(&edits, n) {
                    assert_eq!(span.start, runs, "{order:?} {queued:?}");
                    runs = span.end;
                    written.extend(edit.map(|e| (e.x as usize, runs)));
                }
                assert_eq!(runs, n);
                let after = |at| if order == Order::AsCame { at } else { 0 };
                let want: Vec<_> = queued.iter().map(|&at| (at, after(at))).collect();
                assert_eq!(written, want, "{order:?}");
            }
        }
    }

    #[test]
    fn schedules_keep_only_geometry_and_instructions() {
        let old = size_of::<Run>() + size_of::<(usize, Approach)>();
        let single = size_of::<Geometry>() + size_of::<(u16, Approach)>();
        assert!(single + size_of::<Pen>() < old);
        eprintln!(
            "bytes per cached write, original {old}, one pen {single}, mixed {}",
            single + size_of::<Pen>()
        );
    }
}
