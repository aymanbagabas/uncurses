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
            onlcr: optimizations.contains(Optimizations::ONLCR),
        }
    }

    /// The cheapest step from `(cx, cy)` to `(x, y)`. With `cr`, the
    /// cursor waits to wrap and a carriage return must come first, unless
    /// the step returns the carriage itself.
    #[inline]
    pub fn step(self, cr: bool, (cx, cy): (u16, u16), (x, y): (u16, u16)) -> (usize, Step) {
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
        let (h_len, h) = self.horizontal(cx, x);
        let cost = usize::from(cr) + v_len + h_len;
        if cost < best.0 {
            best = (cost, Step::Relative(cr, v, h));
        }
        best
    }

    /// The cheapest move within a row, from column `from` to column `to`.
    #[inline]
    pub fn horizontal(self, from: u16, to: u16) -> (usize, Option<Horizontal>) {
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
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Vertical {
    Down(u16),
    Up(u16),
    LineFeed(u16),
    Row(u16),
}

/// `n` copies of a control byte, up to [`MAX_CONTROLS`], as one store.
#[inline(always)]
fn controls(w: &mut Writer<'_>, byte: u8, n: u16) {
    debug_assert!(n <= MAX_CONTROLS);
    w.word(u64::from(byte) * 0x0101_0101_0101_0101, usize::from(n));
}

// SAFETY: at most a carriage return and two sequences of `CSI_LEN`, or a
// carriage return and `MAX_CONTROLS` line feeds.
unsafe impl Emit for Step {
    #[inline(always)]
    fn max_len(&self) -> usize {
        1 + 2 * CSI_LEN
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

// SAFETY: each arm writes one sequence within `CSI_LEN`.
unsafe impl Emit for Horizontal {
    #[inline(always)]
    fn max_len(&self) -> usize {
        CSI_LEN
    }

    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        match *self {
            Self::Forward(n) => Cuf::new(n).emit(w),
            Self::Back(n) => Cub::new(n).emit(w),
            Self::Column(x) => Cha(x).emit(w),
            Self::Return => w.byte(b'\r'),
            Self::Backspace(n) => controls(w, 0x08, n),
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
        ] {
            let moves = Moves::new(optimizations);
            for cr in [false, true] {
                for from in [(0, 0), (3, 2), (79, 23), (12, 9)] {
                    for to in [
                        (0, 0),
                        (0, 3),
                        (5, 2),
                        (1, 2),
                        (79, 23),
                        (0, 10),
                        (12, 9),
                        (11, 8),
                    ] {
                        let (cost, step) = moves.step(cr, from, to);
                        assert_eq!(cost, to_vec(&step).len(), "{from:?} -> {to:?} {step:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_cheapest_step_wins() {
        let moves = Moves::new(Optimizations::xterm() | Optimizations::BS);
        assert_eq!(to_vec(&moves.step(false, (10, 3), (8, 3)).1), b"\x08\x08");
        assert_eq!(to_vec(&moves.step(false, (10, 3), (0, 4)).1), b"\r\n");
        assert_eq!(to_vec(&moves.step(true, (79, 3), (0, 5)).1), b"\r\n\n");
        assert_eq!(to_vec(&moves.step(false, (10, 3), (10, 5)).1), b"\n\n");
        let cooked = Moves::new(Optimizations::xterm() | Optimizations::ONLCR);
        assert_eq!(to_vec(&cooked.step(false, (10, 3), (0, 5)).1), b"\r\n\n");
        assert_eq!(to_vec(&cooked.step(false, (0, 3), (0, 5)).1), b"\n\n");
        assert_eq!(to_vec(&cooked.step(false, (10, 3), (10, 5)).1), b"\x1b[2B");
        let vpa = Moves::new(Optimizations::modern());
        assert_eq!(to_vec(&vpa.step(false, (4, 40), (4, 5)).1), b"\x1b[6d");
    }
}
