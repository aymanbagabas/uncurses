//! Scheduling disjoint writes. Each movable stroke fixes the cursor and pen on exit.
//! The text therefore costs the same in every order. Only the transitions
//! between strokes matter. The last operation fixes the state consumed by
//! subsequent operations. It can be a move back to the required exit.

use super::super::canvas::View;
use super::super::pen::PenSgr;
use super::super::term::moves::Moves;
use super::super::term::{Approach, Cursor, Out, Scalars, Stroke, Term, Text};
use super::super::{Glyph, Pen};
use super::path;
use crate::ansi::emit::Sink;

/// No more than this many strokes are buffered at once.
const CAPACITY: usize = 1024;
/// Enough for several batches on each of two alternating frames.
const SCHEDULES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Head {
    x: u16,
    y: u16,
    pen: Pen,
}

impl Head {
    fn current(term: &Term) -> Option<Self> {
        let Cursor::At { x, y } = term.cursor else {
            return None;
        };
        let pen = term.pen.filter(|p| !p.in_table())?;
        Some(Self { x, y, pen })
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
    fn new(term: &Term, next: &View<'_>, target: Head, previous: Option<&Run>) -> Self {
        let Head { x, y, pen } = target;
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
    fn movable(self, width: u16) -> bool {
        self.stroke.end < width
            && matches!(self.stroke.text, Text::Ascii | Text::Scalars | Text::Glyphs)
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

    fn exit(self) -> Head {
        let Stroke { end, y, pen, .. } = self.stroke;
        Head { x: end, y, pen }
    }
}

#[derive(Clone, Debug, Default)]
pub(in crate::renderer) struct Batch {
    runs: Vec<Run>,
    plans: Vec<Schedule>,
    order: Vec<usize>,
}

impl Batch {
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
            || self.runs.is_empty() && Head::current(term).is_none()
        {
            self.flush(term, out, next);
            term.paint(out, next, stroke, None);
            return;
        }
        if self.runs.len() == CAPACITY {
            self.flush(term, out, next);
        }
        let target = Head {
            x: stroke.x,
            y: stroke.y,
            pen: stroke.pen,
        };
        let prefix = Prefix::new(term, next, target, self.runs.last());
        let run = Run { stroke, prefix };
        if !self.runs.last_mut().is_some_and(|prev| prev.append(run)) {
            self.runs.push(run);
        }
        // Neither wrap, cluster width nor a per-cell pen is needed
        // to price an incoming edge. Finish the batch here so that
        // nothing depends on that exit until the terminal executes it.
        if !run.movable(term.width) {
            self.flush(term, out, next);
        }
    }

    pub fn flush(&mut self, term: &mut Term, out: &mut Out<'_>, next: &View<'_>) {
        if self.runs.is_empty() {
            return;
        }
        let route = Route {
            moves: term.caps.moves,
            width: term.width,
            start: Head::current(term).expect("only plain moves can start a batch"),
            runs: &self.runs,
        };
        if self.runs.len() == 1 || self.runs.len() == 2 && !self.runs[1].movable(term.width) {
            for (i, run) in self.runs.iter().enumerate() {
                let from = i.checked_sub(1);
                let approach = route.approach(from, i).1;
                term.paint(out, next, run.stroke, Some(approach));
            }
        } else {
            // Keep the most recently used schedules first. Several
            // batches can recur between edits on alternating frames.
            let index = self
                .plans
                .iter()
                .position(|s| s.matches(&route))
                .unwrap_or_else(|| {
                    if self.plans.len() < SCHEDULES {
                        self.plans.push(Schedule::default());
                    }
                    let i = self.plans.len() - 1;
                    self.plans[i].compile(&route, &mut self.order);
                    i
                });
            if index != 0 {
                self.plans[..=index].rotate_right(1);
            }
            let schedule = &self.plans[0];
            for &(i, approach) in &schedule.code {
                term.paint(out, next, self.runs[usize::from(i)].stroke, Some(approach));
            }
            if schedule.restore {
                let exit = self.runs.last().unwrap().exit();
                term.move_to(out, exit.x, exit.y, false);
                term.set_pen(out, exit.pen);
            }
        }
        self.runs.clear();
    }
}

/// The planner only sees initial state and the independent writes. It
/// cannot read the framebuffer or mutate the terminal.
struct Route<'a> {
    moves: Moves,
    width: u16,
    start: Head,
    runs: &'a [Run],
}

impl Route<'_> {
    fn source(&self, from: Option<usize>) -> Head {
        from.map_or(self.start, |i| self.runs[i].exit())
    }

    /// An extra destination represents the original exit. It consumes
    /// motion and pen changes, but has no text or printable prefix.
    #[inline]
    fn cost(&self, from: Option<usize>, to: usize, single: bool) -> usize {
        let a = self.source(from);
        let (motion, pen) = if to == self.runs.len() {
            let b = self.runs[to - 1].exit();
            (
                self.moves.step(false, (a.x, a.y), (b.x, b.y), self.width).0,
                b.pen,
            )
        } else {
            (self.approach(from, to).0, self.runs[to].stroke.pen)
        };
        if single {
            // The initial SGR is common to all orders.
            motion
        } else {
            motion + PenSgr::between(a.pen, pen).map_or(0, PenSgr::encoded_len)
        }
    }

    #[inline(always)]
    fn approach(&self, from: Option<usize>, to: usize) -> (usize, Approach) {
        let Run { stroke, prefix } = self.runs[to];
        prefix.approach(
            self.moves,
            self.width,
            self.source(from),
            (stroke.x, stroke.y),
            from.is_some_and(|i| i + 1 == to),
        )
    }
}

impl Prefix {
    /// Land at the target, the old column, or a tab stop. Printable
    /// suffixes are priced in UTF-8 bytes on either side of the SGR.
    #[inline(always)]
    fn approach(
        self,
        moves: Moves,
        width: u16,
        a: Head,
        (x, y): (u16, u16),
        consecutive: bool,
    ) -> (usize, Approach) {
        let candidate = |start, split, size| {
            let (bytes, step) = moves.step(false, (a.x, a.y), (start, y), width);
            (bytes + size, Approach { step, start, split })
        };
        let mut best = candidate(x, x, 0);
        if best.0 == 0 || self == Self::default() {
            return best;
        }
        let stop = if moves.tabs {
            moves.stop_at_or_before(x)
        } else {
            0
        };
        for at in [a.x, stop] {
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
        if self.cursor == (Cursor::At { x, y }) {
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
            let target = Head {
                x,
                y,
                pen: from.pen,
            };
            let prefix = Prefix::new(self, &self.shown.view(), target, None);
            let (_, plan) = prefix.approach(self.caps.moves, self.width, from, (x, y), false);
            let start = end - usize::from(x - plan.start);
            out.bytes
                .emit((plan.step, Scalars(&self.shown.glyphs[start..end])));
            self.cursor = Cursor::At { x, y };
        } else {
            self.move_to(out, x, y, false);
        }
    }
}

/// A schedule reads its payload from this frame. Only the positions and
/// possible prefix landings affect the moves. Every interior run is
/// movable by construction. A return also requires a movable last run.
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

/// Retain instructions and their preconditions. The glyphs, encoding and
/// actual SGR come from the current frame. With one pen the initial SGR
/// is common to every order, even if that pen changes between frames.
#[derive(Clone, Debug, Default)]
struct Schedule {
    layout: Vec<Geometry>,
    // Empty for monochrome batches.
    palette: Vec<Pen>,
    source: Option<(Moves, u16, Head)>,
    restore: bool,
    code: Vec<(u16, Approach)>,
}

impl Schedule {
    fn matches(&self, route: &Route<'_>) -> bool {
        let Some((moves, width, old)) = self.source else {
            return false;
        };
        if (moves, width, old.x, old.y) != (route.moves, route.width, route.start.x, route.start.y)
            || self.layout.len() != route.runs.len()
            || self.restore && !route.runs.last().unwrap().movable(route.width)
        {
            return false;
        }
        let single = self.palette.is_empty();
        if !single && old.pen != route.start.pen {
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

    fn compile(&mut self, route: &Route<'_>, order: &mut Vec<usize>) {
        let runs = route.runs;
        let last = runs.last().unwrap().stroke.pen;
        let single = runs.iter().all(|r| r.stroke.pen == last);
        self.palette.clear();
        if !single {
            self.palette.extend(runs.iter().map(|r| r.stroke.pen));
        }
        self.layout.clear();
        self.layout.extend(runs.iter().map(Geometry::from));
        self.source = Some((route.moves, route.width, route.start));
        let n = runs.len();
        let flexible = runs[n - 1].movable(route.width);
        let key = |i: usize| {
            let s = runs[i].stroke;
            (i == n - 1, s.pen == last, s.pen.0, s.x, s.y)
        };
        path::choose(order, n + usize::from(flexible), key, |a, b| {
            route.cost(a, b, single)
        });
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

#[cfg(test)]
mod tests {
    use super::*;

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
