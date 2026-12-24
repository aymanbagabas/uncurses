//! Cursor moves and their exact costs.
//!
//! Every candidate is priced by the bytes it writes, from the encoded
//! lengths of the typed sequences, and the cheapest wins.

use crate::ansi::c0::{Bs, Cr, Ht, Lf};
use crate::ansi::cursor::{Cbt, Cha, Cht, Cub, Cud, Cuf, Cup, Cuu, Hpa, Ri, Vpa};
use crate::ansi::emit::Encoded;
use crate::ansi::sequence::wire;
use crate::renderer::Optimizations;
use crate::renderer::term::Spot;

/// The most control bytes a move repeats: from eight on, a sequence with
/// a count is shorter.
const MAX_CONTROLS: u16 = 7;

/// The columns between default tab stops.
pub(crate) const TAB_STOP: u16 = 8;

/// Tab stops at columns a frame chose, all below [`Stops::REACH`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Stops([u64; 4]);

impl Stops {
    /// The columns a layout of stops may name.
    pub const REACH: u16 = 256;

    /// The stops with one more at column `x`.
    #[must_use]
    pub fn with(mut self, x: u16) -> Self {
        debug_assert!(x < Self::REACH);
        self.0[usize::from(x / 64)] |= 1 << (x % 64);
        self
    }

    /// One every `step` columns below `width`, within reach.
    pub fn every(step: u16, width: u16) -> Self {
        (step..width.min(Self::REACH))
            .step_by(usize::from(step))
            .fold(Self::default(), Self::with)
    }

    /// Whether there is a stop at column `x`.
    pub fn has(self, x: u16) -> bool {
        x < Self::REACH && self.0[usize::from(x / 64)] & 1 << (x % 64) != 0
    }

    /// The stops of `self` that `other` lacks.
    #[must_use]
    pub fn minus(self, other: Self) -> Self {
        Self(std::array::from_fn(|word| self.0[word] & !other.0[word]))
    }

    /// The stops, left to right.
    pub fn iter(self) -> impl Iterator<Item = u16> {
        (0..4u16).flat_map(move |word| {
            let mut bits = self.0[usize::from(word)];
            std::iter::from_fn(move || {
                let bit = bits.trailing_zeros();
                (bit < 64).then(|| {
                    bits &= bits - 1;
                    word * 64 + bit as u16
                })
            })
        })
    }

    /// The first stop after column `x`.
    #[inline]
    fn after(self, x: u16) -> Option<u16> {
        let from = x + 1;
        let mut word = usize::from(from / 64);
        let mut bits = self.0.get(word)? & (!0 << (from % 64));
        loop {
            if bits != 0 {
                return Some(word as u16 * 64 + bits.trailing_zeros() as u16);
            }
            word += 1;
            bits = *self.0.get(word)?;
        }
    }

    /// The last stop at or before column `x`.
    #[inline]
    fn at_or_before(self, x: u16) -> Option<u16> {
        let x = x.min(Self::REACH - 1);
        let mut word = usize::from(x / 64);
        let mut bits = self.0[word] & (!0 >> (63 - x % 64));
        loop {
            if bits != 0 {
                return Some(word as u16 * 64 + 63 - bits.leading_zeros() as u16);
            }
            word = word.checked_sub(1)?;
            bits = self.0[word];
        }
    }

    /// The number of stops in columns `from..to`.
    #[inline]
    fn count(self, from: u16, to: u16) -> u16 {
        let below = |x: u16| -> u32 {
            let x = x.min(Self::REACH);
            let (word, bit) = (usize::from(x / 64), x % 64);
            let whole: u32 = self.0[..word].iter().map(|w| w.count_ones()).sum();
            whole
                + self
                    .0
                    .get(word)
                    .map_or(0, |w| (w & ((1 << bit) - 1)).count_ones())
        };
        (below(to).saturating_sub(below(from))) as u16
    }
}

/// The moves a terminal and its line discipline allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Moves {
    cha: bool,
    hpa: bool,
    vpa: bool,
    bs: bool,
    /// A tab moves to the next stop, or to the last column past the last
    /// of them.
    pub(in crate::renderer) tabs: bool,
    /// The stops a frame chose, or `None` for one every eight columns.
    stops: Option<Stops>,
    /// `CHT` and `CBT` move forward and back by tab stops.
    cht: bool,
    cbt: bool,
    /// The host may turn a line feed into a carriage return and a line
    /// feed, so a line feed neither keeps the column nor is sure to return
    /// the carriage.
    onlcr: bool,
    /// Rows have no absolute address: the frame is a band of the screen
    /// whose top row only the terminal knows.
    relative: bool,
}

impl Moves {
    /// Whether a line feed also returns the carriage.
    #[inline(always)]
    pub fn onlcr(self) -> bool {
        self.onlcr
    }

    pub fn new(optimizations: Optimizations, relative: bool) -> Self {
        Self {
            cha: optimizations.contains(Optimizations::CHA),
            hpa: optimizations.contains(Optimizations::HPA),
            vpa: optimizations.contains(Optimizations::VPA) && !relative,
            bs: optimizations.contains(Optimizations::BS),
            tabs: optimizations.contains(Optimizations::TABS),
            stops: None,
            // Both count stops, which only `TABS` vouches for.
            cht: optimizations.contains(Optimizations::TABS | Optimizations::CHT),
            cbt: optimizations.contains(Optimizations::TABS | Optimizations::CBT),
            onlcr: optimizations.contains(Optimizations::ONLCR),
            relative,
        }
    }

    /// The moves with the terminal's tab stops at `stops`, every eight
    /// columns for `None`, or with no tab moves at all while the stops
    /// are not `known`.
    #[must_use]
    pub fn with_stops(
        self,
        stops: Option<Stops>,
        known: bool,
        optimizations: Optimizations,
    ) -> Self {
        let tabs = known && optimizations.contains(Optimizations::TABS);
        Self {
            tabs,
            stops,
            cht: tabs && optimizations.contains(Optimizations::CHT),
            cbt: tabs && optimizations.contains(Optimizations::CBT),
            ..self
        }
    }

    /// The last tab stop at or before column `x`, or the first column.
    #[inline(always)]
    pub fn stop_at_or_before(self, x: u16) -> u16 {
        match self.stops {
            Some(stops) => stops.at_or_before(x).unwrap_or(0),
            None => x & !(TAB_STOP - 1),
        }
    }

    /// The cheapest step from `from` to `to` in rows `width` columns wide,
    /// with `then` written next.
    #[inline(always)]
    pub fn step_from(self, from: Spot, to: (u16, u16), width: u16, then: Then) -> (usize, Step) {
        match from {
            Spot::At { x, y } => self.step(false, (x, y), to, width),
            Spot::Wrapping { y } if then == Then::Glyph && to == (0, y + 1) => (0, Step::NONE),
            Spot::Wrapping { y } => self.out_of_wrap(y, to, width),
            Spot::Adrift { y } => self.step(true, (0, y), to, width),
        }
    }

    /// The cheapest step to `(x, y)` from the end of row `from`, waiting to
    /// wrap. A carriage return ends the wait, and so does naming a column,
    /// in every terminal; a move between rows first does not in all of them.
    #[inline]
    fn out_of_wrap(self, from: u16, (x, y): (u16, u16), width: u16) -> (usize, Step) {
        let (len, step) = self.step(true, (width - 1, from), (x, y), width);
        let mut best = Shortest(len, step);
        if let Some(column) = self.column(x) {
            let (v, vertical) = self.vertical(from, y);
            best.offer_priced(
                column.encoded_len() + v,
                Step::ColumnFirst(column, vertical),
            );
        }
        (best.0, best.1)
    }

    /// The move that names column `x`, if the terminal has one.
    #[inline(always)]
    fn column(self, x: u16) -> Option<Column> {
        if self.cha {
            Some(Column::Cha(x))
        } else if self.hpa {
            Some(Column::Hpa(x))
        } else {
            None
        }
    }

    /// The cheapest step from `(cx, cy)` to `(x, y)` in rows `width`
    /// columns wide. With `cr`, the cursor waits to wrap and a carriage
    /// return must come first, unless the step returns the carriage itself.
    #[inline]
    pub fn step(
        self,
        cr: bool,
        (cx, cy): (u16, u16),
        (x, y): (u16, u16),
        width: u16,
    ) -> (usize, Step) {
        let mut best = if self.relative {
            // A band has no row addresses.
            Shortest(usize::MAX, Step::NONE)
        } else {
            Shortest::of(Step::Absolute(Cup::new(y, x), None))
        };
        // There are two possible origins for a relative move. Keeping
        // the column requires a settled cursor. Returning to column zero
        // cancels wrap and makes LF safe even with ONLCR.
        let from_left = cr || cx == 0 || x == 0 && y > cy;
        if !from_left {
            let (v, vertical) = self.vertical(cy, y);
            let (h, horizontal) = self.horizontal(cx, x, width);
            best.offer_priced(v + h, Step::Relative(false, vertical, horizontal));
        }
        // From the left a tab or two may reach the column, and a return
        // and a tab are the least that takes.
        let reachable = self.stops.is_some() || x <= TAB_STOP * MAX_CONTROLS;
        let tab_from_left = Cr.encoded_len() + Ht.encoded_len();
        if from_left || self.relative || (self.tabs && reachable && best.0 > tab_from_left) {
            let (h, horizontal) = self.horizontal(0, x, width);
            if !self.relative {
                let home = Cup::new(y, 0);
                best.offer_priced(home.encoded_len() + h, Step::Absolute(home, horizontal));
            }
            let reset = cr || cx != 0;
            let (v, vertical) = Self {
                onlcr: false,
                ..self
            }
            .vertical(cy, y);
            let cr = reset.then_some(Cr).encoded_len();
            best.offer_priced(cr + v + h, Step::Relative(reset, vertical, horizontal));
        }
        (best.0, best.1)
    }

    /// The cheapest move within a row `width` columns wide, from column
    /// `from` to column `to`.
    #[inline]
    pub fn horizontal(self, from: u16, to: u16, width: u16) -> (usize, Option<Horizontal>) {
        use Horizontal::*;
        if from == to {
            return (0, None);
        }
        let mut best = Shortest::of(if to > from {
            Forward(to - from)
        } else {
            Back(from - to)
        });
        if to < from && self.bs && from - to <= MAX_CONTROLS {
            best.offer(Backspace(from - to));
        }
        if to == 0 {
            best.offer(Return);
        }
        if let Some(column) = self.column(to) {
            best.offer(To(column));
        }
        if let Some(stops) = self.stops.filter(|_| self.tabs) {
            return self.horizontal_by(stops, from, to, width, best);
        }
        // The Linux console keeps stops for the first 256 columns only, and
        // past them a tab goes to the last column; other terminals keep
        // more. So on a wider screen tabs land on stops below it.
        let reach = if width > Stops::REACH {
            Stops::REACH
        } else {
            u16::MAX
        };
        if self.tabs && to > from {
            let last = width.saturating_sub(1);
            let stop = |at: u16| (at | 7).saturating_add(1).min(last);
            let limit = if self.cht { u16::MAX } else { MAX_CONTROLS };
            // Tabs to the last stop at or before `to`: one per multiple of
            // eight passed, and one more onto the last column when that is
            // `to` and past the last multiple. Then forward.
            let mut tabs = (to.min(reach - 1) / 8).saturating_sub(from / 8).min(limit);
            let mut at = if tabs == 0 {
                from
            } else {
                (from / 8 + tabs) * 8
            };
            if to == last && at < last && tabs < limit && stop(at) == last {
                (at, tabs) = (last, tabs + 1);
            }
            if tabs > 0 {
                best.offer(Tabs {
                    run: TabRun::new(tabs, self.cht),
                    forward: to - at,
                    back: 0,
                });
            }
            // One tab more, past `to`, then back.
            let past = stop(at);
            if self.bs
                && tabs < limit
                && past > to
                && past - to <= MAX_CONTROLS
                && (past < reach || past == last)
            {
                best.offer(Tabs {
                    run: TabRun::new(tabs + 1, self.cht),
                    forward: 0,
                    back: past - to,
                });
            }
        }
        // Back by stops to the last one at or before `to`, then forward.
        if self.cbt && to < from && from <= reach && to / 8 < from.div_ceil(8) {
            best.offer(BackTabs {
                stops: (from - 1) / 8 - to / 8 + 1,
                forward: to % 8,
            });
        }
        (best.0, Some(best.1))
    }

    /// [`horizontal`](Self::horizontal) with tab stops at `stops`, given the
    /// best move that names no stop.
    #[inline(never)]
    fn horizontal_by(
        self,
        stops: Stops,
        from: u16,
        to: u16,
        width: u16,
        mut best: Shortest<Horizontal>,
    ) -> (usize, Option<Horizontal>) {
        use Horizontal::*;
        let last = width.saturating_sub(1);
        let next = |at: u16| stops.after(at).map_or(last, |stop| stop.min(last));
        if to > from {
            let limit = if self.cht { u16::MAX } else { MAX_CONTROLS };
            // Tabs to the last stop at or before `to`, and one more onto the
            // last column when that is `to` past the last stop. Then forward.
            let mut tabs = stops.count(from + 1, to + 1).min(limit);
            let mut at = from;
            for _ in 0..tabs {
                at = next(at);
            }
            if to == last && at < last && tabs < limit && next(at) == last {
                (at, tabs) = (last, tabs + 1);
            }
            if tabs > 0 {
                best.offer(Tabs {
                    run: TabRun::new(tabs, self.cht),
                    forward: to - at,
                    back: 0,
                });
            }
            // One tab more, past `to`, then back.
            let past = next(at);
            if self.bs && tabs < limit && past > to && past - to <= MAX_CONTROLS {
                best.offer(Tabs {
                    run: TabRun::new(tabs + 1, self.cht),
                    forward: 0,
                    back: past - to,
                });
            }
        } else if self.cbt {
            // Back by stops to the last one at or before `to`, or the first
            // column, then forward.
            let at = stops.at_or_before(to).unwrap_or(0);
            best.offer(BackTabs {
                stops: stops.count(at + 1, from) + 1,
                forward: to - at,
            });
        }
        (best.0, Some(best.1))
    }

    /// The cheapest move between rows that keeps the column.
    #[inline]
    pub fn vertical(self, from: u16, to: u16) -> (usize, Option<Vertical>) {
        use Vertical::*;
        if from == to {
            return (0, None);
        }
        let mut best = Shortest::of(if to > from {
            Down(to - from)
        } else {
            Up(from - to)
        });
        // A reverse index moves up a row, and scrolls only at the top
        // margin; the canvas leaves the margins at the screen's edges, so
        // from below the first row it only moves. A band's rows may start
        // above the screen, where no row is below the margin.
        if from == to + 1 && !self.relative {
            best.offer(ReverseIndex);
        }
        // Without ONLCR a line feed moves down and keeps the column.
        if to > from && !self.onlcr && to - from <= MAX_CONTROLS {
            best.offer(LineFeed(to - from));
        }
        if self.vpa {
            best.offer(Row(to));
        }
        (best.0, Some(best.1))
    }
}

/// What a move leads into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Then {
    /// A glyph, which carries a cursor waiting to wrap onto the next row.
    Glyph,
    /// An edit or anything else that writes no glyph.
    Edit,
}

/// A cursor move.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Step {
    Absolute(Cup, Option<Horizontal>),
    /// An optional carriage return, then a vertical and a horizontal step.
    Relative(bool, Option<Vertical>, Option<Horizontal>),
    /// A column named first, then a vertical step: out of a wait to wrap,
    /// naming the column ends the wait in every terminal.
    ColumnFirst(Column, Option<Vertical>),
}

impl Step {
    /// No move at all.
    pub const NONE: Self = Self::Relative(false, None, None);
}

wire! {
    Step {
        Self::Absolute(cup, h) => (cup, h),
        Self::Relative(cr, v, h) => (cr.then_some(Cr), v, h),
        Self::ColumnFirst(column, v) => (column, v),
    }
}

/// A move to a column by its number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Column {
    Cha(u16),
    /// For a terminal without `CHA`.
    Hpa(u16),
}

wire! {
    Column {
        Self::Cha(x) => Cha(x),
        Self::Hpa(x) => Hpa(x),
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Horizontal {
    Forward(u16),
    Back(u16),
    Backspace(u16),
    To(Column),
    Return,
    /// Forward by tab stops, then a move forward or backspaces.
    Tabs {
        run: TabRun,
        forward: u16,
        back: u16,
    },
    /// Back by `CBT` stops, then forward.
    BackTabs {
        stops: u16,
        forward: u16,
    },
}

wire! {
    Horizontal {
        Self::Forward(n) => Cuf::new(n),
        Self::Back(n) => Cub::new(n),
        Self::Backspace(n) => Bs.times(n),
        Self::To(column) => column,
        Self::Return => Cr,
        Self::Tabs { run, forward, back } => (run, Cuf::new(forward), Bs.times(back)),
        Self::BackTabs { stops, forward } => (Cbt::new(stops), Cuf::new(forward)),
    }
}

/// Forward tab stops, written as tabs or as one `CHT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TabRun {
    Tabs(u16),
    Cht(u16),
}

impl TabRun {
    /// `stops` tab stops, as a `CHT` when `cht` allows one and it is
    /// shorter, or the stops are more than tabs are written for.
    fn new(stops: u16, cht: bool) -> Self {
        let (tabs, csi) = (Self::Tabs(stops), Self::Cht(stops));
        if cht && (stops > MAX_CONTROLS || csi.encoded_len() < tabs.encoded_len()) {
            csi
        } else {
            tabs
        }
    }
}

wire! {
    TabRun {
        Self::Tabs(n) => Ht.times(n),
        Self::Cht(n) => Cht::new(n),
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Vertical {
    Down(u16),
    Up(u16),
    LineFeed(u16),
    Row(u16),
    ReverseIndex,
}

wire! {
    Vertical {
        Self::Down(n) => Cud::new(n),
        Self::Up(n) => Cuu::new(n),
        Self::LineFeed(n) => Lf.times(n),
        Self::Row(y) => Vpa(y),
        Self::ReverseIndex => Ri,
    }
}

/// The shortest move offered so far, and its length.
#[derive(Debug, Clone, Copy)]
struct Shortest<T>(usize, T);

impl<T: Encoded> Shortest<T> {
    #[inline(always)]
    fn of(first: T) -> Self {
        Self(first.encoded_len(), first)
    }

    /// Keep `candidate` if it is shorter.
    #[inline(always)]
    fn offer(&mut self, candidate: T) {
        self.offer_priced(candidate.encoded_len(), candidate);
    }

    /// Keep `candidate`, whose length is `len`, if it is shorter.
    #[inline(always)]
    fn offer_priced(&mut self, len: usize, candidate: T) {
        debug_assert_eq!(len, candidate.encoded_len());
        if len < self.0 {
            *self = Self(len, candidate);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ansi::emit::{assert_sent, seq, to_vec};
    use crate::ansi::screen::Ech;

    /// Every step costs what it writes, and a band's steps never name a row.
    #[test]
    fn costs_are_the_bytes_written() {
        for optimizations in [
            Optimizations::empty(),
            Optimizations::xterm(),
            Optimizations::xterm() | Optimizations::BS | Optimizations::ONLCR,
            Optimizations::modern() | Optimizations::BS,
            Optimizations::xterm() | Optimizations::TABS,
            Optimizations::xterm() | Optimizations::TABS | Optimizations::BS,
            Optimizations::all(),
        ] {
            for (relative, cr) in [(false, false), (false, true), (true, false), (true, true)] {
                let moves = Moves::new(optimizations, relative);
                for from in [(0, 0), (3, 2), (79, 23), (12, 9)] {
                    for to in [
                        (0, 0),
                        (0, 3),
                        (8, 0),
                        (8, 3),
                        (5, 2),
                        (31, 2),
                        (78, 9),
                        (47, 3),
                        (1, 2),
                        (79, 23),
                        (0, 10),
                        (12, 9),
                        (11, 8),
                    ] {
                        let (cost, step) = moves.step(cr, from, to, 80);
                        assert_eq!(cost, to_vec(&step).len(), "{from:?} -> {to:?} {step:?}");
                        // A band has no row addresses.
                        let bytes = to_vec(&step);
                        assert!(
                            !relative || !bytes.ends_with(b"H") && !bytes.ends_with(b"d"),
                            "{from:?} -> {to:?} {step:?}"
                        );
                    }
                }
            }
        }
    }

    /// From wherever the cursor stands, a step lands on its target as the
    /// terminal moves, for what follows it: a glyph after a wait to wrap
    /// goes on to the next row by itself, an erase there finds the target
    /// settled, and a drifting cursor arrives whatever column it is on.
    #[test]
    fn steps_land_where_the_terminal_moves() {
        use Optimizations as O;
        let (w, h) = (9, 4);
        let cells = || (0..h).flat_map(move |y| (0..w).map(move |x| (x, y)));
        // Each spot, with every column the cursor may really be on.
        let spots = cells()
            .map(|(x, y)| (Spot::At { x, y }, x))
            .chain((0..h).map(|y| (Spot::Wrapping { y }, w - 1)))
            .chain(cells().map(|(x, y)| (Spot::Adrift { y }, x)));
        for optimizations in [O::empty(), O::BS, O::CHA | O::VPA | O::BS, O::TABS] {
            let moves = Moves::new(optimizations, false);
            for (spot, column) in spots.clone() {
                let (Spot::At { y, .. } | Spot::Wrapping { y } | Spot::Adrift { y }) = spot;
                for (to, then) in cells().flat_map(|to| [(to, Then::Glyph), (to, Then::Edit)]) {
                    let (cost, step) = moves.step_from(spot, to, w, then);
                    let step = to_vec(&step);
                    assert_eq!(cost, step.len(), "{spot:?} -> {to:?}");
                    let mut vt = vt100::Parser::new(h, w, 0);
                    vt.process(".".repeat(usize::from(w * h)).as_bytes());
                    vt.process(&seq![Cup::new(y, column)]);
                    if let Spot::Wrapping { .. } = spot {
                        vt.process(b"w");
                    }
                    vt.process(&step);
                    vt.process(&match then {
                        Then::Glyph => seq!["g"],
                        Then::Edit => seq![Ech::new(1)],
                    });
                    let landed = vt.screen().cell(to.1, to.0).unwrap().contents();
                    let want = if then == Then::Glyph { "g" } else { "" };
                    assert_eq!(
                        landed, want,
                        "{optimizations:?} {spot:?} at {column} -> {to:?} {then:?} {step:?}"
                    );
                }
            }
        }
    }

    /// Where a terminal with tab stops at `stops`, or every eight columns,
    /// leaves the cursor after `bytes`, from column `at` of a row `width`
    /// wide. Its default stops end at column 256, as the Linux console's do,
    /// past which a tab goes to the last column.
    fn replay(bytes: &[u8], mut at: u16, width: u16, stops: Option<Stops>) -> u16 {
        let last = width - 1;
        let next_stop = |x: u16| match stops {
            Some(stops) => stops
                .iter()
                .find(|&stop| stop > x)
                .unwrap_or(last)
                .min(last),
            None if x / 8 + 1 < 32 => ((x / 8 + 1) * 8).min(last),
            None => last,
        };
        let prev_stop = |x: u16| match stops {
            Some(stops) => stops.iter().filter(|&stop| stop < x).last().unwrap_or(0),
            None => (x.saturating_sub(1) / 8 * 8).min(248),
        };
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'\t' => at = next_stop(at),
                0x08 => at = at.saturating_sub(1),
                b'\r' => at = 0,
                0x1b => {
                    let len = bytes[i + 2..]
                        .iter()
                        .position(|b| !b.is_ascii_digit())
                        .unwrap();
                    let digits = std::str::from_utf8(&bytes[i + 2..i + 2 + len]).unwrap();
                    let n: u16 = digits.parse().unwrap_or(1);
                    i += 2 + len;
                    at = match bytes[i] {
                        b'C' => (at + n).min(last),
                        b'D' => at.saturating_sub(n),
                        b'G' | b'`' => n - 1,
                        b'I' => (0..n).fold(at, |x, _| next_stop(x)),
                        b'Z' => (0..n).fold(at, |x, _| prev_stop(x)),
                        other => panic!("not a horizontal move: {}", other as char),
                    };
                }
                other => panic!("not a horizontal move: {other:#x}"),
            }
            i += 1;
        }
        at
    }

    /// Every horizontal move lands where it says, and costs what it writes,
    /// whatever the terminal allows.
    #[test]
    fn horizontal_moves_land_on_their_target() {
        use Optimizations as O;
        for optimizations in [
            O::empty(),
            O::BS,
            O::CHA,
            O::HPA,
            O::TABS,
            O::TABS | O::BS,
            O::TABS | O::CHT,
            O::TABS | O::CBT | O::BS,
            O::all(),
        ] {
            for width in [1, 7, 8, 9, 17, 80, 83, 300] {
                let chosen = [3, 20, 21, 46, 79, 82]
                    .into_iter()
                    .filter(|&x| x < width)
                    .fold(Stops::default(), Stops::with);
                let layouts = if width <= Stops::REACH {
                    vec![None, Some(Stops::default()), Some(chosen)]
                } else {
                    vec![None]
                };
                for stops in layouts {
                    let moves =
                        Moves::new(optimizations, false).with_stops(stops, true, optimizations);
                    // Every column of a narrow row; of a wide one, a sample
                    // and the columns about the last default stop.
                    let columns: Vec<u16> = if width > 100 {
                        (0..width)
                            .step_by(7)
                            .chain(240..264)
                            .chain([width - 2, width - 1])
                            .collect()
                    } else {
                        (0..width).collect()
                    };
                    for &from in &columns {
                        for &to in &columns {
                            let (cost, horizontal) = moves.horizontal(from, to, width);
                            let bytes = horizontal.map(|h| to_vec(&h)).unwrap_or_default();
                            assert_eq!(
                                cost,
                                bytes.len(),
                                "{optimizations:?} {stops:?} {from} -> {to} in {width}"
                            );
                            assert_eq!(
                                replay(&bytes, from, width, stops),
                                to,
                                "{optimizations:?} {stops:?} {from} -> {to} in {width}: {:?}",
                                String::from_utf8_lossy(&bytes)
                            );
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn the_cheapest_step_wins() {
        let moves = Moves::new(Optimizations::xterm() | Optimizations::BS, false);
        assert_eq!(
            to_vec(&moves.step(false, (10, 3), (8, 3), 80).1),
            b"\x08\x08"
        );
        assert_eq!(to_vec(&moves.step(false, (10, 3), (0, 4), 80).1), b"\r\n");
        assert_eq!(to_vec(&moves.step(true, (79, 3), (0, 5), 80).1), b"\r\n\n");
        assert_eq!(to_vec(&moves.step(false, (10, 3), (10, 5), 80).1), b"\n\n");
        let cooked = Moves::new(Optimizations::xterm() | Optimizations::ONLCR, false);
        assert_eq!(
            to_vec(&cooked.step(false, (10, 3), (0, 5), 80).1),
            b"\r\n\n"
        );
        assert_eq!(to_vec(&cooked.step(false, (0, 3), (0, 5), 80).1), b"\n\n");
        assert_eq!(
            to_vec(&cooked.step(false, (10, 3), (10, 5), 80).1),
            seq![Cud::new(2)]
        );
        let tabs = Moves::new(
            Optimizations::xterm() | Optimizations::TABS | Optimizations::BS,
            false,
        );
        assert_eq!(
            to_vec(&tabs.step(false, (7, 0), (32, 0), 160).1),
            b"\t\t\t\t"
        );
        assert_eq!(
            to_vec(&tabs.step(false, (33, 0), (39, 0), 160).1),
            b"\t\x08"
        );
        assert_eq!(
            to_vec(&tabs.step(false, (41, 0), (55, 0), 160).1),
            b"\t\t\x08"
        );
        assert_eq!(
            to_vec(&tabs.step(false, (79, 23), (8, 0), 80).1),
            seq![Cup::new(0, 0), "\t"]
        );
        assert_eq!(to_vec(&tabs.step(false, (79, 3), (8, 3), 80).1), b"\r\t");
        let cooked = Moves::new(Optimizations::TABS | Optimizations::ONLCR, false);
        assert_eq!(
            to_vec(&cooked.step(false, (79, 3), (8, 4), 80).1),
            b"\r\n\t"
        );
        assert_eq!(
            to_vec(&tabs.step(false, (65529, 3), (65533, 3), 65535).1),
            b"\t\x08"
        );
        // The last stop is the last column.
        assert_eq!(to_vec(&tabs.step(false, (72, 0), (78, 0), 80).1), b"\t\x08");
        assert_sent!(to_vec(&moves.step(false, (4, 7), (0, 6), 80).1), Ri, "\r");
        let vpa = Moves::new(Optimizations::modern(), false);
        assert_sent!(to_vec(&vpa.step(false, (4, 40), (4, 5), 80).1), Vpa(5));
    }
}
