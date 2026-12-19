//! Cursor moves and their exact costs.
//!
//! Every candidate is priced by the bytes it writes, from the encoded
//! lengths of the typed sequences, and the cheapest wins.

use crate::ansi::cursor::{Cha, Cub, Cud, Cuf, Cup, Cuu, Vpa};
use crate::ansi::emit::{CSI_LEN, Emit, Writer, csi_len};
use crate::renderer::Optimizations;

/// The longest run of control bytes a move writes in one store.
const MAX_CONTROLS: u16 = 7;

/// The columns between default tab stops.
pub(crate) const TAB_STOP: u16 = 8;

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
            vpa: optimizations.contains(Optimizations::VPA) && !relative,
            bs: optimizations.contains(Optimizations::BS),
            onlcr: optimizations.contains(Optimizations::ONLCR),
            relative,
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
        let mut best = if self.relative {
            (usize::MAX, Step::Relative(false, None, None))
        } else {
            (absolute.encoded_len(), Step::Absolute(absolute, None))
        };
        // There are two possible origins for a relative move. Keeping
        // the column requires a settled cursor. Returning to column zero
        // cancels wrap and makes LF safe even with ONLCR.
        let from_left = cr || cx == 0 || x == 0 && y > cy;
        if !from_left {
            let (v, vertical) = self.vertical(cy, y);
            let (h, horizontal) = self.horizontal(cx, x, width);
            if v + h < best.0 {
                best = (v + h, Step::Relative(false, vertical, horizontal));
            }
        }
        if from_left || self.relative {
            let (h, horizontal) = self.horizontal(0, x, width);
            let home = Cup::new(y, 0);
            if !self.relative && home.encoded_len() + h < best.0 {
                best = (home.encoded_len() + h, Step::Absolute(home, horizontal));
            }
            let reset = cr || cx != 0;
            let (v, vertical) = Self {
                onlcr: false,
                ..self
            }
            .vertical(cy, y);
            let cost = usize::from(reset) + v + h;
            if cost < best.0 {
                best = (cost, Step::Relative(reset, vertical, horizontal));
            }
        }
        best
    }

    /// The cheapest move within a row `width` columns wide, from column
    /// `from` to column `to`.
    #[inline]
    pub fn horizontal(self, from: u16, to: u16, _width: u16) -> (usize, Option<Horizontal>) {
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
    Absolute(Cup, Option<Horizontal>),
    /// An optional carriage return, then a vertical and a horizontal step.
    Relative(bool, Option<Vertical>, Option<Horizontal>),
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Horizontal {
    Forward(u16),
    Back(u16),
    Backspace(u16),
    /// `CHA`.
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

// SAFETY: CUP or a carriage return and a vertical step, followed by
// at most one horizontal step. Both origins fit within CSI2_LEN.
unsafe impl Emit for Step {
    #[inline(always)]
    fn max_len(&self) -> usize {
        crate::ansi::emit::CSI2_LEN + HORIZONTAL_LEN
    }

    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        match *self {
            Self::Absolute(cup, h) => {
                cup.emit(w);
                h.emit(w);
            }
            Self::Relative(cr, v, h) => {
                if cr {
                    w.byte(b'\r');
                }
                v.emit(w);
                h.emit(w);
            }
        }
    }
}

/// The longest horizontal step: one sequence, or backspaces.
const HORIZONTAL_LEN: usize = CSI_LEN;

// SAFETY: each arm writes one sequence within `CSI_LEN`, or backspaces.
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

    /// Where a terminal with a stop every eight columns leaves the cursor
    /// after `bytes`, from column `at` of a row `width` wide.
    fn replay(bytes: &[u8], mut at: u16, width: u16) -> u16 {
        let last = width - 1;
        let next_stop = |x: u16| ((x / 8 + 1) * 8).min(last);
        let prev_stop = |x: u16| x.saturating_sub(1) / 8 * 8;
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
            let moves = Moves::new(optimizations, false);
            for width in [1, 7, 8, 9, 17, 80, 83, 300] {
                let step = if width > 100 { 7 } else { 1 };
                for from in (0..width).step_by(step) {
                    for to in (0..width).step_by(step) {
                        let (cost, horizontal) = moves.horizontal(from, to, width);
                        let bytes = horizontal.map(|h| to_vec(&h)).unwrap_or_default();
                        assert_eq!(
                            cost,
                            bytes.len(),
                            "{optimizations:?} {from} -> {to} in {width}"
                        );
                        assert_eq!(
                            replay(&bytes, from, width),
                            to,
                            "{optimizations:?} {from} -> {to} in {width}: {:?}",
                            String::from_utf8_lossy(&bytes)
                        );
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
            b"\x1b[2B"
        );
        let vpa = Moves::new(Optimizations::modern(), false);
        assert_eq!(to_vec(&vpa.step(false, (4, 40), (4, 5), 80).1), b"\x1b[6d");
    }
}
