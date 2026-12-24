//! The notation the sequences of this crate are declared in.
//!
//! A sequence is declared once, spelled the way ECMA-48 and the DEC manuals
//! print it, and everything else follows from the spelling: the bytes, the
//! bound a [`Sink`](super::emit::Sink) reserves, the exact length a planner
//! prices, and the `Display` form.
//!
//! ```text
//! controls! {
//!     /// Reverse index: up a row, scrolling down at the top margin.
//!     pub(crate) Ri = [ESC M];
//! }
//!
//! sequences! {
//!     /// Move the cursor up.
//!     pub Cuu(n: NonZeroU16) = [CSI (count(n)) A];
//!     /// Move the cursor to a cell.
//!     pub Cup { pub row: u16, pub col: u16 } = [CSI (first(row); first(col)) H];
//! }
//! ```
//!
//! [`controls!`] declares sequences whose bytes never change,
//! [`sequences!`] the ones with parameters, and [`wire!`] choices and groups
//! of both. [`csi!`] is a parameterized sequence as a value, for one written
//! in a single place.

use std::num::NonZeroU16;

use super::emit::{Emit, Encoded, MAX_DIGITS, Writer, decimal_len, digits};

/// A control function without parameters: its bytes never change.
pub(crate) trait Control: Copy + Encoded {
    /// The control's bytes.
    const BYTES: &'static [u8];

    /// `n` copies of the control.
    #[inline(always)]
    fn times(self, n: u16) -> Times<Self> {
        Times(self, n)
    }
}

/// `n` copies of a [`Control`], such as line feeds or reverse indexes.
/// One-byte controls go out eight to a store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Times<C>(C, u16);

// SAFETY: writes the control's bytes `n` times; one-byte controls in word
// stores that advance by at most what is left.
unsafe impl<C: Control> Emit for Times<C> {
    #[inline(always)]
    fn max_len(&self) -> usize {
        self.encoded_len()
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        if let [byte] = C::BYTES {
            let word = u64::from(*byte) * 0x0101_0101_0101_0101;
            let mut left = usize::from(self.1);
            while left > 8 {
                w.word(word, 8);
                left -= 8;
            }
            w.word(word, left);
        } else {
            for _ in 0..self.1 {
                self.0.emit(w);
            }
        }
    }
}

impl<C: Control> Encoded for Times<C> {
    #[inline(always)]
    fn encoded_len(&self) -> usize {
        C::BYTES.len() * usize::from(self.1)
    }
}

/// `CSI`, parameters, and the final byte with any intermediate before it.
///
/// A parameter is `None` where the terminal takes its default, and the
/// parameters go out as far as the last one given: one left off the end is
/// the default as well.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Csi<const PARAMS: usize, const END: usize> {
    pub params: [Option<u32>; PARAMS],
    pub end: [u8; END],
}

impl<const PARAMS: usize, const END: usize> Csi<PARAMS, END> {
    /// How many parameters go out.
    #[inline(always)]
    const fn given(&self) -> usize {
        let mut given = PARAMS;
        while given > 0 && self.params[given - 1].is_none() {
            given -= 1;
        }
        given
    }

    /// The number of bytes the sequence takes.
    #[inline(always)]
    pub const fn encoded_len(&self) -> usize {
        let given = self.given();
        let (mut len, mut i) = (2 + given.saturating_sub(1) + END, 0);
        while i < given {
            if let Some(n) = self.params[i] {
                len += decimal_len(n);
            }
            i += 1;
        }
        len
    }
}

// SAFETY: writes `CSI`, up to five digits and a separator for each
// parameter, and the end; the last parameter's separator is the end's first
// byte.
unsafe impl<const PARAMS: usize, const END: usize> Emit for Csi<PARAMS, END> {
    #[inline(always)]
    fn max_len(&self) -> usize {
        2 + PARAMS * (MAX_DIGITS + 1) + END
    }

    /// One store for each parameter: its digits between the introducer or
    /// nothing before them, and the separator or the end after. A sequence
    /// of one parameter is one store.
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        const CSI: u64 = 0x5B1B;
        let last = self.given().max(1) - 1;
        let (mut word, mut at) = (CSI, 2);
        for (i, param) in self.params.iter().enumerate().take(last + 1) {
            let (digits, len) = param.map_or((0, 0), digits);
            let then = if i == last { self.end[0] } else { b';' };
            word |= (digits | u64::from(then) << (8 * len)) << (8 * at);
            w.word(word, at + len + 1);
            (word, at) = (0, 0);
        }
        for &byte in &self.end[1..] {
            w.byte(byte);
        }
    }
}

impl<const PARAMS: usize, const END: usize> Encoded for Csi<PARAMS, END> {
    #[inline(always)]
    fn encoded_len(&self) -> usize {
        Self::encoded_len(self)
    }
}

/// A number in decimal, for a parameter that is always written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Decimal(pub u16);

// SAFETY: writes at most five digits.
unsafe impl Emit for Decimal {
    #[inline(always)]
    fn max_len(&self) -> usize {
        MAX_DIGITS
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        w.decimal(u32::from(self.0));
    }
}

impl Encoded for Decimal {
    #[inline(always)]
    fn encoded_len(&self) -> usize {
        decimal_len(u32::from(self.0))
    }
}

/// How each kind of parameter reads on the wire: `None` for a value that is
/// the terminal's default, which is left out.
pub(crate) mod param {
    use super::NonZeroU16;

    /// A count, whose default is one.
    #[inline(always)]
    pub const fn count(n: NonZeroU16) -> Option<u32> {
        match n.get() {
            1 => None,
            n => Some(n as u32),
        }
    }

    /// A zero-based first row or column, sent one-based and left out at the
    /// screen's.
    #[inline(always)]
    pub const fn first(at: u16) -> Option<u32> {
        match at {
            0 => None,
            at => Some(at as u32 + 1),
        }
    }

    /// A zero-based last row or column, sent one-based; `None` is the
    /// screen's.
    #[inline(always)]
    pub const fn last(at: Option<u16>) -> Option<u32> {
        match at {
            Some(at) => Some(at as u32 + 1),
            None => None,
        }
    }

    /// The first column of the margins, which is left out at the screen's
    /// only when a last one follows: a bare `CSI s` saves the cursor.
    #[inline(always)]
    pub const fn margin(left: u16, right: Option<u16>) -> Option<u32> {
        match right {
            Some(_) => first(left),
            None => last(Some(left)),
        }
    }

    /// A choice, whose default is zero.
    #[inline(always)]
    pub const fn choice(n: u16) -> Option<u32> {
        match n {
            0 => None,
            n => Some(n as u32),
        }
    }

    /// A number the terminal has no default for.
    #[inline(always)]
    pub const fn number(n: u16) -> Option<u32> {
        Some(n as u32)
    }

    /// A parameter left to its default.
    #[inline(always)]
    pub const fn default() -> Option<u32> {
        None
    }
}

/// One part of a control's spelling, as text: an introducer or C0 name,
/// a literal, or any other token as written.
macro_rules! spelled {
    (ESC) => {
        "\x1b"
    };
    (CSI) => {
        "\x1b["
    };
    (DCS) => {
        "\x1bP"
    };
    (OSC) => {
        "\x1b]"
    };
    (APC) => {
        "\x1b_"
    };
    (ST) => {
        "\x1b\\"
    };
    (BS) => {
        "\x08"
    };
    (HT) => {
        "\t"
    };
    (LF) => {
        "\n"
    };
    (CR) => {
        "\r"
    };
    (SO) => {
        "\x0e"
    };
    (SI) => {
        "\x0f"
    };
    (SP) => {
        " "
    };
    ($literal:literal) => {
        $literal
    };
    ($token:tt) => {
        stringify!($token)
    };
}
pub(crate) use spelled;

/// The bytes of a control in the notation of ECMA-48 and the DEC manuals:
/// `ESC M`, `CSI ? 69 h`, `DCS = 1 s ST`. Introducers and C0 controls go by
/// name; numbers and other tokens stand for themselves, and a token the
/// macro grammar cannot take alone, such as `)`, is quoted.
macro_rules! spell {
    ($($part:tt)+) => {
        concat!($($crate::ansi::sequence::spelled!($part)),+).as_bytes()
    };
}
pub(crate) use spell;

/// `bytes` as an array, for one store: of their own length, or padded with
/// zeros.
pub(crate) const fn array<const N: usize>(bytes: &[u8]) -> [u8; N] {
    let mut out = [0; N];
    let mut i = 0;
    while i < bytes.len() {
        out[i] = bytes[i];
        i += 1;
    }
    out
}

/// A [`Csi`] as a value: `csi![(count(n)) X]`. The parameters stand in
/// parentheses between the introducer, which is implied, and the end; each
/// names the [`param`] kind it is.
macro_rules! csi {
    (($($kind:ident($($arg:expr),*));+) $($end:tt)+) => {{
        const END: &[u8] = $crate::ansi::sequence::spell!($($end)+);
        $crate::ansi::sequence::Csi {
            params: [$($crate::ansi::sequence::param::$kind($($arg),*)),+],
            end: $crate::ansi::sequence::array::<{ END.len() }>(END),
        }
    }};
}
pub(crate) use csi;

/// Implement the wire traits of a value by those of the value `$parts`
/// makes of it.
macro_rules! encodes_as {
    ($ty:ty, $value:ident => $parts:expr) => {
        // SAFETY: writes the parts, each within its own bound.
        unsafe impl $crate::ansi::emit::Emit for $ty {
            #[inline(always)]
            fn max_len(&self) -> usize {
                let $value = *self;
                $crate::ansi::emit::Emit::max_len(&$parts)
            }
            #[inline(always)]
            fn emit(&self, w: &mut $crate::ansi::emit::Writer<'_>) {
                let $value = *self;
                $crate::ansi::emit::Emit::emit(&$parts, w);
            }
        }

        impl $crate::ansi::emit::Encoded for $ty {
            #[inline(always)]
            fn encoded_len(&self) -> usize {
                let $value = *self;
                $crate::ansi::emit::Encoded::encoded_len(&$parts)
            }
        }

        $crate::ansi::emit::display_via_emit!($ty);
    };
}
pub(crate) use encodes_as;

/// Declare the sequences that take parameters.
///
/// ```text
/// sequences! {
///     pub Ech(n: NonZeroU16) = [CSI (count(n)) X];
///     pub Cha(col: u16) = [CSI (first(col)) G];
///     pub Cup { pub row: u16, pub col: u16 } = [CSI (first(row); first(col)) H];
///     pub enum El(part) { Right = 0, Left = 1, All = 2 } = [CSI (choice(part)) K];
/// }
/// ```
///
/// The parameters are the fields, each wrapped in the [`param`] kind that
/// says how it reads on the wire. A sequence of one [`NonZeroU16`] also has
/// `ONE`, `new` and `get`: no sequence expresses a count of zero, since the
/// terminal reads `CSI 0 A` and `CSI A` alike, as one. `new` returns `None`
/// for zero and an `Option` writes nothing when it is `None`, so
/// `frame.emit(Cuu::new(n))` moves `n` rows or none.
macro_rules! sequences {
    () => {};
    (
        $(#[$doc:meta])* $vis:vis $name:ident(n: NonZeroU16) = [CSI (count(n)) $($end:tt)+];
        $($rest:tt)*
    ) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        $vis struct $name(::core::num::NonZeroU16);

        impl $name {
            /// A count of one, sent as the bare sequence.
            pub const ONE: Self = Self(::core::num::NonZeroU16::MIN);

            /// A count of `n`, or `None` for zero.
            #[inline(always)]
            pub const fn new(n: u16) -> Option<Self> {
                match ::core::num::NonZeroU16::new(n) {
                    Some(n) => Some(Self(n)),
                    None => None,
                }
            }

            /// The count.
            #[inline(always)]
            pub const fn get(self) -> u16 {
                self.0.get()
            }
        }

        impl From<::core::num::NonZeroU16> for $name {
            #[inline(always)]
            fn from(n: ::core::num::NonZeroU16) -> Self {
                Self(n)
            }
        }

        $crate::ansi::sequence::sequences!(@wire $name [Self(n)] [] (count(n)) $($end)+);
        $crate::ansi::sequence::sequences!($($rest)*);
    };
    (
        $(#[$doc:meta])* $vis:vis $name:ident($field:ident: $ty:ty) =
            [CSI ($($params:tt)+) $($end:tt)+];
        $($rest:tt)*
    ) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        $vis struct $name(pub $ty);

        $crate::ansi::sequence::sequences!(@wire $name [Self($field)] [] ($($params)+) $($end)+);
        $crate::ansi::sequence::sequences!($($rest)*);
    };
    (
        $(#[$doc:meta])* $vis:vis $name:ident {
            $($(#[$fdoc:meta])* $fvis:vis $field:ident: $ty:ty),+ $(,)?
        } = [CSI ($($params:tt)+) $($end:tt)+];
        $($rest:tt)*
    ) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        $vis struct $name {
            $($(#[$fdoc])* $fvis $field: $ty),+
        }

        $crate::ansi::sequence::sequences!(
            @wire $name [Self { $($field),+ }] [] ($($params)+) $($end)+
        );
        $crate::ansi::sequence::sequences!($($rest)*);
    };
    (
        $(#[$doc:meta])* $vis:vis enum $name:ident($number:ident) {
            $($(#[$vdoc:meta])* $variant:ident = $value:literal),+ $(,)?
        } = [CSI ($($params:tt)+) $($end:tt)+];
        $($rest:tt)*
    ) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
        #[repr(u8)]
        $vis enum $name {
            $($(#[$vdoc])* $variant = $value),+
        }

        $crate::ansi::sequence::sequences!(@wire $name [$number] [as u16] ($($params)+) $($end)+);
        $crate::ansi::sequence::sequences!($($rest)*);
    };
    (
        @wire $name:ident [$($fields:tt)+] [$($cast:tt)*]
        ($($kind:ident($($arg:ident),*));+) $($end:tt)+
    ) => {
        impl $name {
            /// The sequence with its parameters in wire form.
            #[inline(always)]
            const fn csi(self) -> $crate::ansi::sequence::Csi<
                { [$(stringify!($kind)),+].len() },
                { $crate::ansi::sequence::spell!($($end)+).len() },
            > {
                let $($fields)+ = self $($cast)*;
                $crate::ansi::sequence::csi![($($kind($($arg),*));+) $($end)+]
            }

            /// The number of bytes the sequence takes.
            #[inline(always)]
            pub const fn encoded_len(self) -> usize {
                self.csi().encoded_len()
            }
        }

        $crate::ansi::sequence::encodes_as!($name, value => value.csi());
    };
}
pub(crate) use sequences;

/// Declare controls without parameters, each spelled as its standard
/// writes it:
///
/// ```text
/// controls! {
///     /// Reverse index: up a row, scrolling down at the top margin.
///     pub(crate) Ri = [ESC M];
///     /// How DECCARA reads its corners.
///     pub(crate) enum Decsace {
///         Stream = [CSI * x],
///         Rectangle = [CSI 2 * x],
///     }
/// }
/// ```
///
/// A struct is a [`Control`]; an enum is a choice of controls. Each writes
/// its bytes with one store.
macro_rules! controls {
    () => {};
    ($(#[$doc:meta])* $vis:vis $name:ident = [$($part:tt)+]; $($rest:tt)*) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
        $vis struct $name;

        impl $crate::ansi::sequence::Control for $name {
            const BYTES: &'static [u8] = $crate::ansi::sequence::spell!($($part)+);
        }

        $crate::ansi::sequence::encodes_as!($name, _control => {
            const BYTES: &[u8] = $crate::ansi::sequence::spell!($($part)+);
            $crate::ansi::sequence::array::<{ BYTES.len() }>(BYTES)
        });
        $crate::ansi::sequence::controls!($($rest)*);
    };
    (
        $(#[$doc:meta])* $vis:vis enum $name:ident {
            $($(#[$vdoc:meta])* $variant:ident = [$($part:tt)+]),+ $(,)?
        }
        $($rest:tt)*
    ) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        $vis enum $name {
            $($(#[$vdoc])* $variant),+
        }

        $crate::ansi::sequence::wire! {
            $name {
                $($name::$variant => {
                    const BYTES: &[u8] = $crate::ansi::sequence::spell!($($part)+);
                    $crate::ansi::sequence::array::<{ BYTES.len() }>(BYTES)
                }),+
            }
        }
        $crate::ansi::sequence::controls!($($rest)*);
    };
}
pub(crate) use controls;

/// Give a type a wire form made of typed sequences: each case names its
/// parts once, and the bound, the bytes and the exact length all follow from
/// them.
///
/// ```text
/// wire! {
///     Vertical {
///         Vertical::Down(n) => n,
///         Vertical::LineFeed(n) => Lf.times(n),
///         Vertical::ReverseIndex => Ri,
///     }
/// }
/// ```
macro_rules! wire {
    ($ty:ty { $($pattern:pat => $parts:expr),+ $(,)? }) => {
        // SAFETY: each case writes its parts, each within its own bound.
        unsafe impl $crate::ansi::emit::Emit for $ty {
            #[inline(always)]
            fn max_len(&self) -> usize {
                #[allow(unused_imports)]
                use $crate::ansi::sequence::Control as _;
                match *self { $($pattern => $crate::ansi::emit::Emit::max_len(&$parts)),+ }
            }
            #[inline(always)]
            fn emit(&self, w: &mut $crate::ansi::emit::Writer<'_>) {
                #[allow(unused_imports)]
                use $crate::ansi::sequence::Control as _;
                match *self { $($pattern => $crate::ansi::emit::Emit::emit(&$parts, w)),+ }
            }
        }

        impl $crate::ansi::emit::Encoded for $ty {
            #[inline(always)]
            fn encoded_len(&self) -> usize {
                #[allow(unused_imports)]
                use $crate::ansi::sequence::Control as _;
                match *self { $($pattern => $crate::ansi::emit::Encoded::encoded_len(&$parts)),+ }
            }
        }

        $crate::ansi::emit::display_via_emit!($ty);
    };
}
pub(crate) use wire;

#[cfg(test)]
mod tests {
    use crate::ansi::c0::Lf;
    use crate::ansi::cursor::{Cha, Cuf, Cup, Ri};
    use crate::ansi::emit::{Encoded, to_vec};
    use crate::ansi::mode::{Mode, SetMode};
    use crate::ansi::screen::{Decsace, Ed, ScrollRegion};
    use crate::ansi::sequence::Control;

    /// Every kind of declaration is priced at what it writes, within its
    /// bound, whatever its numbers, and leaves out what the terminal takes
    /// by default.
    #[test]
    fn a_sequence_is_priced_as_it_is_written() {
        fn spelled(value: impl Encoded) -> String {
            let bytes = to_vec(&value);
            assert_eq!(value.encoded_len(), bytes.len());
            assert!(bytes.len() <= value.max_len());
            String::from_utf8(bytes).unwrap()
        }
        for n in [0, 1, 8, 9, 98, 99, 998, 999, 9_998, 9_999, u16::MAX] {
            let (first, count) = (u32::from(n) + 1, n.saturating_add(1));
            let or = |n: u32, default: u32| match n == default {
                true => String::new(),
                false => n.to_string(),
            };
            let row = or(first, 1);
            assert_eq!(spelled(Cha(n)), format!("\x1b[{row}G"));
            assert_eq!(
                spelled(Cuf::new(count)),
                format!("\x1b[{}C", or(count.into(), 1))
            );
            assert_eq!(spelled(Cup::new(n, 0)), format!("\x1b[{row}H"));
            assert_eq!(
                spelled(Cup::new(0, n)),
                match n {
                    0 => "\x1b[H".to_owned(),
                    _ => format!("\x1b[;{first}H"),
                }
            );
            assert_eq!(spelled(SetMode(Mode::Dec(n))), format!("\x1b[?{n}h"));
            let few = n.min(99);
            assert_eq!(spelled(Lf.times(few)), "\n".repeat(few.into()));
            assert_eq!(spelled(Ri.times(few)), "\x1bM".repeat(few.into()));
        }
        assert_eq!(spelled(Cuf::new(0)), "");
        assert_eq!(spelled(ScrollRegion::SCREEN), "\x1b[r");
        assert_eq!(spelled((Ed::Below, Ed::All)), "\x1b[J\x1b[2J");
        assert_eq!(spelled(Decsace::Rectangle), "\x1b[2*x");
    }
}
