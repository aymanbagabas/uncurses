//! What SGR selects, packed into words, and the one encoder of its changes.
//!
//! [`StyleDiff`](super::StyleDiff), a [`Style`]'s opener and the renderer's
//! pens all become a [`Rendition`], and every `CSI … m` this crate writes is
//! a [`Change`] between two of them.

use std::ops::BitXor;

use super::sgr::{Parameters, Params, Price, SGR_LEN};
use super::{AttrFlags, Style, UnderlineStyle};
use crate::ansi::emit::{Emit, Encoded, Writer};
use crate::ansi::sequence::spell;
use crate::color::Color;

/// A color in 26 bits: a 2-bit kind over a 24-bit value, and zero for none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub(crate) struct Ink(pub u32);

/// What an [`Ink`] says.
enum Shade {
    /// The terminal's default.
    Default,
    /// One of the sixteen colors with parameters of their own.
    Named(u8),
    Indexed(u8),
    Rgb([u8; 3]),
}

impl Ink {
    pub const NONE: Self = Self(0);
    /// The bits a color takes.
    pub const BITS: u32 = 26;
    const NAMED: u32 = 1 << 24;
    const INDEXED: u32 = 2 << 24;
    const RGB: u32 = 3 << 24;

    pub const fn named(n: u8) -> Self {
        Self(Self::NAMED | n as u32)
    }

    pub const fn indexed(n: u8) -> Self {
        Self(Self::INDEXED | n as u32)
    }

    pub const fn of(color: Option<Color>) -> Self {
        match color {
            None => Self::NONE,
            Some(Color::Indexed(n)) => Self::indexed(n),
            Some(Color::Rgb(r, g, b)) => Self(Self::RGB | u32::from_be_bytes([0, r, g, b])),
            Some(named) => match named.named_index() {
                Some(n) => Self::named(n),
                None => Self::NONE,
            },
        }
    }

    #[inline(always)]
    const fn shade(self) -> Shade {
        let [_, r, g, b] = self.0.to_be_bytes();
        match self.0 & Self::RGB {
            Self::NAMED => Shade::Named(b),
            Self::INDEXED => Shade::Indexed(b),
            Self::RGB => Shade::Rgb([r, g, b]),
            _ => Shade::Default,
        }
    }

    #[inline(always)]
    pub const fn color(self) -> Option<Color> {
        match self.shade() {
            Shade::Default => None,
            Shade::Named(n) => Color::from_named(n),
            Shade::Indexed(n) => Some(Color::Indexed(n)),
            Shade::Rgb([r, g, b]) => Some(Color::Rgb(r, g, b)),
        }
    }

    /// The parameters that make this the color of `ground`.
    #[inline(always)]
    fn select(self, ground: Ground, p: &mut impl Parameters) {
        let base = ground as u8;
        // `38` and `48`, before the form of the color.
        let extended = |form: u8| {
            let text = [b'0' + base / 10, b'8', b';', form, b';', 0, 0, 0];
            (u64::from_le_bytes(text), 5)
        };
        match self.shade() {
            Shade::Default => p.code(base + 9),
            // 30..=37 and 90..=97, or 40..=47 and 100..=107.
            Shade::Named(n) => p.code(if n < 8 { base + n } else { base + 52 + n }),
            Shade::Indexed(n) => {
                let (word, len) = extended(b'5');
                p.word(word, len);
                p.code(n);
            }
            Shade::Rgb(rgb) => {
                let (word, len) = extended(b'2');
                p.word(word, len);
                p.channels(rgb, b';');
            }
        }
    }

    /// The parameter that makes this the color of the underline, with colons.
    ///
    /// Terminals that do not know `58` skip the whole `58:...` token. The
    /// semicolon form would let them read `5` or `2` as attributes of their
    /// own (slow blink, faint).
    #[inline(always)]
    fn select_line(self, p: &mut impl Parameters) {
        match self.shade() {
            Shade::Default => p.code(59),
            Shade::Named(n) | Shade::Indexed(n) => {
                p.text(b"58:5:");
                p.code(n);
            }
            Shade::Rgb([r, g, b]) => {
                p.text(b"58:2::");
                p.number(r, b':');
                p.number(g, b':');
                p.code(b);
            }
        }
    }
}

/// Where a color goes, as the first of its parameters.
#[derive(Clone, Copy)]
enum Ground {
    Fore = 30,
    Back = 40,
}

/// The place of each field in [`Rendition::word`]. The top bit stays clear.
pub(crate) const FG: u32 = 0;
pub(crate) const BG: u32 = FG + Ink::BITS;
pub(crate) const ATTRS: u32 = BG + Ink::BITS;
pub(crate) const UNDERLINE: u32 = ATTRS + 8;

const INK: u64 = (1 << Ink::BITS) - 1;
pub(crate) const FG_BITS: u64 = INK << FG;
pub(crate) const BG_BITS: u64 = INK << BG;
pub(crate) const ATTR_BITS: u64 = 0xFF << ATTRS;
pub(crate) const UNDERLINE_BITS: u64 = 7 << UNDERLINE;

/// The bits of attributes that SGR names.
pub(crate) const fn attr(flags: AttrFlags) -> u64 {
    (flags.bits() as u64) << ATTRS & ATTR_BITS
}

/// The attributes that clear as one: bold and faint with `22`, and both
/// blinks with `25`.
pub(crate) const PAIRS: [u64; 2] = [
    attr(AttrFlags::BOLD.union(AttrFlags::FAINT)),
    attr(AttrFlags::SLOW_BLINK.union(AttrFlags::RAPID_BLINK)),
];

/// Everything SGR selects: a style without its link.
///
/// ```text
/// bits   0..26  foreground: 2-bit kind, 24-bit value
/// bits  26..52  background: 2-bit kind, 24-bit value
/// bits  52..60  the eight SGR attributes
/// bits  60..63  underline shape
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rendition {
    pub word: u64,
    /// The underline's color.
    pub line: Ink,
}

/// Both words' bits that differ: which fields a [`Change`] sets.
impl BitXor for Rendition {
    type Output = Self;

    #[inline(always)]
    fn bitxor(self, other: Self) -> Self {
        Self {
            word: self.word ^ other.word,
            line: Ink(self.line.0 ^ other.line.0),
        }
    }
}

impl Rendition {
    pub const DEFAULT: Self = Self::inline(0);

    /// A rendition without an underline color.
    #[inline(always)]
    pub const fn inline(word: u64) -> Self {
        Self {
            word,
            line: Ink::NONE,
        }
    }

    /// What SGR selects for `style`. Attribute bits it has no name for are
    /// left out.
    #[inline(always)]
    pub const fn of(style: &Style) -> Self {
        Self {
            word: (Ink::of(style.fg).0 as u64) << FG
                | (Ink::of(style.bg).0 as u64) << BG
                | attr(style.attrs)
                | (style.underline as u64) << UNDERLINE,
            line: Ink::of(style.underline_color),
        }
    }

    #[inline(always)]
    pub const fn style(self) -> Style {
        Style {
            fg: Ink((self.word >> FG & INK) as u32).color(),
            bg: Ink((self.word >> BG & INK) as u32).color(),
            underline_color: self.line.color(),
            attrs: AttrFlags::from_bits_retain((self.word >> ATTRS) as u16 & 0xFF),
            underline: match self.word >> UNDERLINE & 7 {
                1 => UnderlineStyle::Single,
                2 => UnderlineStyle::Double,
                3 => UnderlineStyle::Curly,
                4 => UnderlineStyle::Dotted,
                5 => UnderlineStyle::Dashed,
                _ => UnderlineStyle::None,
            },
        }
    }

    /// The same look in the fewest bytes: the first sixteen colors of the
    /// palette have parameters of their own. A foreground of the first eight
    /// keeps its index under bold, which some terminals would brighten.
    ///
    /// Both ends of a change take this view, so a change of bold sends such
    /// a foreground again.
    #[inline(always)]
    pub const fn terse(self) -> Self {
        const fn first_sixteen(word: u64, shift: u32) -> bool {
            word >> shift & (INK ^ 0xF) == Ink::INDEXED as u64
        }
        const NAMED: u64 = (Ink::INDEXED ^ Ink::NAMED) as u64;
        let (mut word, bold) = (self.word, self.word & attr(AttrFlags::BOLD) != 0);
        if first_sixteen(word, BG) {
            word ^= NAMED << BG;
        }
        if first_sixteen(word, FG) && !(bold && word & 8 << FG == 0) {
            word ^= NAMED << FG;
        }
        Self { word, ..self }
    }

    /// The parameters that give the fields with a bit in `changed` what they
    /// hold here. An attribute that goes takes its pair along, so what the
    /// pair keeps is set again.
    #[inline(always)]
    pub fn select(self, changed: Self, p: &mut impl Parameters) {
        /// The parameter that sets each attribute, and the one that clears it.
        const SET: [u8; 8] = [1, 2, 3, 5, 6, 7, 8, 9];
        const CLEAR: [u8; 8] = [22, 22, 23, 25, 25, 27, 28, 29];
        /// Each underline shape with its separator, and its length.
        const SHAPE: [(&[u8; 8], usize); 6] = [
            (b"24;\0\0\0\0\0", 3),
            (b"4;\0\0\0\0\0\0", 2),
            (b"4:2;\0\0\0\0", 4),
            (b"4:3;\0\0\0\0", 4),
            (b"4:4;\0\0\0\0", 4),
            (b"4:5;\0\0\0\0", 4),
        ];

        let mut set = self.word & changed.word & ATTR_BITS;
        let mut clear = changed.word & !self.word & ATTR_BITS;
        if set | clear != 0 {
            for pair in PAIRS {
                if clear & pair != 0 {
                    // One of the pair clears both, before either is set.
                    clear &= !pair | 1 << (clear & pair).trailing_zeros();
                    set = set & !pair | self.word & pair;
                }
            }
            for_each_attr(clear, |i| p.code(CLEAR[i]));
            for_each_attr(set, |i| p.code(SET[i]));
        }
        if changed.word & UNDERLINE_BITS != 0 {
            let (text, len) = SHAPE[(self.word >> UNDERLINE & 7) as usize % SHAPE.len()];
            p.word(u64::from_le_bytes(*text), len);
        }
        for (shift, ground) in [(FG, Ground::Fore), (BG, Ground::Back)] {
            if changed.word >> shift & INK != 0 {
                Ink((self.word >> shift & INK) as u32).select(ground, p);
            }
        }
        if changed.line != Ink::NONE {
            self.line.select_line(p);
        }
    }

    /// Whether a field with a bit in `changed` holds nothing here, or an
    /// attribute there goes.
    #[inline(always)]
    fn clears(self, changed: Self) -> bool {
        let gone = |field: u64| changed.word & field != 0 && self.word & field == 0;
        changed.word & !self.word & ATTR_BITS != 0
            || gone(UNDERLINE_BITS)
            || gone(FG_BITS)
            || gone(BG_BITS)
            || changed.line != Ink::NONE && self.line == Ink::NONE
    }
}

/// Call `f` with the index of every attribute in `bits`, lowest first.
#[inline(always)]
fn for_each_attr(mut bits: u64, mut f: impl FnMut(usize)) {
    while bits != 0 {
        f((bits.trailing_zeros() - ATTRS) as usize);
        bits &= bits - 1;
    }
}

/// The SGR sequence that takes the terminal from one rendition to another.
///
/// From a known one it is the shorter of the fields that change and a reset
/// followed by the whole target, and nothing when they are the same. From
/// an unknown one it is the latter.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Change {
    from: Option<Rendition>,
    to: Rendition,
}

impl Change {
    #[inline(always)]
    pub fn between(from: Rendition, to: Rendition) -> Self {
        Self {
            from: Some(from),
            to,
        }
    }

    /// The change from whatever the terminal has.
    #[inline(always)]
    pub fn reset_to(to: Rendition) -> Self {
        Self { from: None, to }
    }

    /// The change, and whether it starts with a reset.
    ///
    /// Only a change that clears something can be longer than a reset and
    /// the target: any other sets a subset of the target's fields.
    #[inline(always)]
    fn plan(self) -> (bool, Rendition) {
        let Self { from, to } = self;
        let Some(from) = from else {
            return (true, to);
        };
        let changed = from ^ to;
        if to.clears(changed) {
            let price = |fields| Price::of(|p| to.select(fields, p));
            // The reset is an empty parameter.
            if 1 + price(to) < price(changed) {
                return (true, to);
            }
        }
        (false, changed)
    }

    #[inline(always)]
    fn is_empty(self) -> bool {
        self.from == Some(self.to)
    }

    #[inline(always)]
    fn params(self, p: &mut impl Parameters) {
        let (reset, fields) = self.plan();
        if reset {
            p.text(b";");
        }
        self.to.select(fields, p);
    }
}

// SAFETY: one sequence; see `SGR_LEN` for the widest transition. A reset
// with every field of a target set is shorter.
unsafe impl Emit for Change {
    #[inline(always)]
    fn max_len(&self) -> usize {
        SGR_LEN
    }

    #[inline]
    fn emit(&self, w: &mut Writer<'_>) {
        if !self.is_empty() {
            Params::write(w, *b"m", |p| self.params(p));
        }
    }
}

impl Encoded for Change {
    #[inline]
    fn encoded_len(&self) -> usize {
        if self.is_empty() {
            return 0;
        }
        // The end stands where the last separator does.
        spell!(CSI).len() + Price::of(|p| self.params(p))
    }
}
