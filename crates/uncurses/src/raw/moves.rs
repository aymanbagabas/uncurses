//! Cursor moves and their exact costs.
//!
//! Every candidate is priced by the bytes it writes, from the encoded
//! lengths of the typed sequences, and the cheapest wins.

use crate::ansi::cursor::{Cha, Cub, Cud, Cuf, Cup, Cuu, Vpa};
use crate::ansi::emit::{CSI_LEN, Emit, Writer, csi_len};
use crate::renderer::Optimizations;

/// The longest run of control bytes a move writes in one store.
const MAX_CONTROLS: u16 = 7;

/// The moves a terminal and its line discipline allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Moves {
    cha: bool,
    vpa: bool,
    bs: bool,
    /// A tab moves to the next of the default stops, every eight columns,
    /// or to the last column past the last of them.
    tabs: bool,
    /// The host may turn a line feed into a carriage return and a line
    /// feed, so a line feed neither keeps the column nor is sure to return
    /// the carriage.
    onlcr: bool,
}

impl Moves {
    pub fn new(optimizations: Optimizations) -> Self {
        Self {
            cha: optimizations.contains(Optimizations::CHA),
            vpa: optimizations.contains(Optimizations::VPA),
            bs: optimizations.contains(Optimizations::BS),
            tabs: optimizations.contains(Optimizations::TABS),
            onlcr: optimizations.contains(Optimizations::ONLCR),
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
        let absolute = Cup::new(y, x);
        let mut best = (absolute.encoded_len(), Step::Absolute(absolute));
        if x == 0 && y > cy && y - cy < MAX_CONTROLS {
            // A carriage return and line feeds, which reach the first column
            // whatever the host does to a line feed.
            let cost = 1 + usize::from(y - cy);
            if cost < best.0 {
                best = (cost, Step::Lines { n: y - cy });
            }
        }
        if !cr && cx == 0 && x == 0 && y > cy && y - cy <= MAX_CONTROLS {
            // From the first column a line feed lands in the first column
            // whatever the host does to it.
            let cost = usize::from(y - cy);
            if cost < best.0 {
                best = (
                    cost,
                    Step::Relative(false, Some(Vertical::LineFeed(y - cy)), None),
                );
            }
        }
        let (cx, cr) = if cr { (0, true) } else { (cx, false) };
        let (v_len, v) = self.vertical(cy, y);
        let (h_len, h) = self.horizontal(cx, x, width);
        let cost = usize::from(cr) + v_len + h_len;
        if cost < best.0 {
            best = (cost, Step::Relative(cr, v, h));
        }
        best
    }

    /// The cheapest move within a row `width` columns wide, from column
    /// `from` to column `to`.
    #[inline]
    pub fn horizontal(self, from: u16, to: u16, width: u16) -> (usize, Option<Horizontal>) {
        use Horizontal::*;
        if from == to {
            return (0, None);
        }
        let mut best = if to > from {
            (csi_len(u32::from(to - from)), Forward(to - from))
        } else {
            (csi_len(u32::from(from - to)), Back(from - to))
        };
        if to < from && self.bs && from - to <= MAX_CONTROLS && usize::from(from - to) < best.0 {
            best = (usize::from(from - to), Backspace(from - to));
        }
        if to == 0 && 1 < best.0 {
            best = (1, Return);
        }
        if self.cha && Cha(to).encoded_len() < best.0 {
            best = (Cha(to).encoded_len(), Column(to));
        }
        if self.tabs && to > from {
            let last = width.saturating_sub(1);
            let stop = |at: u16| ((at / 8 + 1) * 8).min(last);
            // Tabs to the last stop at or before `to`: one per multiple of
            // eight passed, and one more onto the last column when that is
            // `to` and past the last multiple. Then forward.
            let mut tabs = (to / 8 - from / 8).min(MAX_CONTROLS);
            let mut at = if tabs == 0 {
                from
            } else {
                (from / 8 + tabs) * 8
            };
            if to == last && at < last && tabs < MAX_CONTROLS && stop(at) == last {
                (at, tabs) = (last, tabs + 1);
            }
            let rest = to - at;
            let cost = usize::from(tabs)
                + if rest > 0 {
                    csi_len(u32::from(rest))
                } else {
                    0
                };
            if tabs > 0 && cost < best.0 {
                best = (
                    cost,
                    Tabs {
                        tabs,
                        forward: rest,
                        back: 0,
                    },
                );
            }
            // One tab more, past `to`, then back.
            let past = stop(at);
            if self.bs && tabs < MAX_CONTROLS && past > to && past - to <= MAX_CONTROLS {
                let cost = usize::from(tabs + 1 + past - to);
                if cost < best.0 {
                    best = (
                        cost,
                        Tabs {
                            tabs: tabs + 1,
                            forward: 0,
                            back: past - to,
                        },
                    );
                }
            }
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
        let mut best = if to > from {
            (csi_len(u32::from(to - from)), Down(to - from))
        } else {
            (csi_len(u32::from(from - to)), Up(from - to))
        };
        // A reverse index moves up a row in two bytes, and scrolls only at
        // the top margin; the canvas leaves the margins at the screen's
        // edges, so from below the first row it only moves.
        if from == to + 1 && from > 0 && 2 < best.0 {
            best = (2, ReverseIndex);
        }
        // Without ONLCR a line feed moves down and keeps the column.
        if to > from && !self.onlcr && to - from <= MAX_CONTROLS && usize::from(to - from) < best.0
        {
            best = (usize::from(to - from), LineFeed(to - from));
        }
        if self.vpa && Vpa(to).encoded_len() < best.0 {
            best = (Vpa(to).encoded_len(), Row(to));
        }
        (best.0, Some(best.1))
    }
}

/// A cursor move.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Step {
    Absolute(Cup),
    /// An optional carriage return, then a vertical and a horizontal step.
    Relative(bool, Option<Vertical>, Option<Horizontal>),
    /// A carriage return and `n` line feeds.
    Lines {
        n: u16,
    },
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Horizontal {
    Forward(u16),
    Back(u16),
    Backspace(u16),
    Column(u16),
    Return,
    /// Tabs, then a move forward or backspaces.
    Tabs {
        tabs: u16,
        forward: u16,
        back: u16,
    },
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Vertical {
    Down(u16),
    Up(u16),
    LineFeed(u16),
    Row(u16),
    /// `ESC M`, up one row.
    ReverseIndex,
}

/// `n` copies of a control byte, up to [`MAX_CONTROLS`], as one store.
#[inline(always)]
fn controls(w: &mut Writer<'_>, byte: u8, n: u16) {
    debug_assert!(n <= MAX_CONTROLS);
    w.word(u64::from(byte) * 0x0101_0101_0101_0101, usize::from(n));
}

// SAFETY: at most a carriage return, a vertical step, and a horizontal
// one, or a carriage return and `MAX_CONTROLS` line feeds.
unsafe impl Emit for Step {
    #[inline(always)]
    fn max_len(&self) -> usize {
        1 + CSI_LEN + HORIZONTAL_LEN
    }

    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        match *self {
            Self::Absolute(cup) => cup.emit(w),
            Self::Relative(cr, v, h) => {
                if cr {
                    w.byte(b'\r');
                }
                v.emit(w);
                h.emit(w);
            }
            Self::Lines { n } => {
                w.byte(b'\r');
                controls(w, b'\n', n);
            }
        }
    }
}

/// The longest horizontal step: tabs, then a forward move or backspaces.
const HORIZONTAL_LEN: usize = MAX_CONTROLS as usize + CSI_LEN;

// SAFETY: each arm writes one sequence within `CSI_LEN`, or tabs and then
// such a sequence or backspaces.
unsafe impl Emit for Horizontal {
    #[inline(always)]
    fn max_len(&self) -> usize {
        HORIZONTAL_LEN
    }

    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        match *self {
            Self::Forward(n) => Cuf::new(n).emit(w),
            Self::Back(n) => Cub::new(n).emit(w),
            Self::Column(x) => Cha(x).emit(w),
            Self::Return => w.byte(b'\r'),
            Self::Backspace(n) => controls(w, 0x08, n),
            Self::Tabs {
                tabs,
                forward,
                back,
            } => {
                controls(w, b'\t', tabs);
                if forward > 0 {
                    Cuf::new(forward).emit(w);
                }
                controls(w, 0x08, back);
            }
        }
    }
}

// SAFETY: each arm writes one sequence within `CSI_LEN`.
unsafe impl Emit for Vertical {
    #[inline(always)]
    fn max_len(&self) -> usize {
        CSI_LEN
    }

    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        match *self {
            Self::Down(n) => Cud::new(n).emit(w),
            Self::Up(n) => Cuu::new(n).emit(w),
            Self::LineFeed(n) => controls(w, b'\n', n),
            Self::Row(y) => Vpa(y).emit(w),
            Self::ReverseIndex => w.array(*b"\x1bM"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ansi::emit::to_vec;

    /// Every step costs what it writes.
    #[test]
    fn costs_are_the_bytes_written() {
        for optimizations in [
            Optimizations::empty(),
            Optimizations::xterm(),
            Optimizations::xterm() | Optimizations::BS | Optimizations::ONLCR,
            Optimizations::modern() | Optimizations::BS,
            Optimizations::xterm() | Optimizations::TABS,
            Optimizations::xterm() | Optimizations::TABS | Optimizations::BS,
        ] {
            let moves = Moves::new(optimizations);
            for cr in [false, true] {
                for from in [(0, 0), (3, 2), (79, 23), (12, 9)] {
                    for to in [
                        (0, 0),
                        (0, 3),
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
                    }
                }
            }
        }
    }

    /// The tab stops reached in closed form are those a tab at a time
    /// reaches.
    #[test]
    fn tab_moves_match_tabbing_one_stop_at_a_time() {
        let moves = Moves::new(Optimizations::TABS | Optimizations::BS);
        for width in [1, 7, 8, 9, 17, 80, 83] {
            let last: u16 = width - 1;
            let stop = |at: u16| ((at / 8 + 1) * 8).min(last);
            for from in 0..width {
                for to in from + 1..width {
                    let step = moves.horizontal(from, to, width).1;
                    // Replay the step one control at a time.
                    let mut at = from;
                    for &b in &to_vec(&step.unwrap()) {
                        match b {
                            b'\t' => at = stop(at),
                            0x08 => at -= 1,
                            _ => {}
                        }
                    }
                    if let Some(Horizontal::Tabs { forward, .. }) = step {
                        assert_eq!(at + forward, to, "{from} -> {to} in {width}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_cheapest_step_wins() {
        let moves = Moves::new(Optimizations::xterm() | Optimizations::BS);
        assert_eq!(
            to_vec(&moves.step(false, (10, 3), (8, 3), 80).1),
            b"\x08\x08"
        );
        assert_eq!(to_vec(&moves.step(false, (10, 3), (0, 4), 80).1), b"\r\n");
        assert_eq!(to_vec(&moves.step(true, (79, 3), (0, 5), 80).1), b"\r\n\n");
        assert_eq!(to_vec(&moves.step(false, (10, 3), (10, 5), 80).1), b"\n\n");
        let cooked = Moves::new(Optimizations::xterm() | Optimizations::ONLCR);
        assert_eq!(
            to_vec(&cooked.step(false, (10, 3), (0, 5), 80).1),
            b"\r\n\n"
        );
        assert_eq!(to_vec(&cooked.step(false, (0, 3), (0, 5), 80).1), b"\n\n");
        assert_eq!(
            to_vec(&cooked.step(false, (10, 3), (10, 5), 80).1),
            b"\x1b[2B"
        );
        let tabs = Moves::new(Optimizations::xterm() | Optimizations::TABS | Optimizations::BS);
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
        // The last stop is the last column.
        assert_eq!(to_vec(&tabs.step(false, (72, 0), (78, 0), 80).1), b"\t\x08");
        assert_eq!(to_vec(&moves.step(false, (4, 7), (0, 6), 80).1), b"\x1bM\r");
        let vpa = Moves::new(Optimizations::modern());
        assert_eq!(to_vec(&vpa.step(false, (4, 40), (4, 5), 80).1), b"\x1b[6d");
    }
}
