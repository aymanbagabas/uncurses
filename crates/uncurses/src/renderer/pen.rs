//! How one column looks, packed into 64 bits.

use std::fmt;
use std::sync::Arc;

use hashbrown::HashTable;
use rustc_hash::FxBuildHasher;
use std::hash::BuildHasher;

use super::Glyph;
use crate::ansi::emit::{Emit, SLACK, Sink, Writer};
use crate::ansi::seq::SmallSeq;
use crate::color::convert::{
    ANSI16_OF_INDEX, ANSI256_OF_INDEX, rgb_to_ansi16_index, rgb_to_ansi256_index,
};
use crate::color::{Color, Profile};
use crate::style::sgr::{Params, RESET, SGR_LEN};
use crate::style::{AttrFlags, Link, Style, UnderlineStyle};

/// How one column of a [`Canvas`](super::Canvas) looks.
///
/// A pen is a word. Most styles fit in it whole:
///
/// ```text
/// bits   0..26  foreground: 2-bit kind, 24-bit value
/// bits  26..52  background: 2-bit kind, 24-bit value
/// bits  52..60  the eight SGR attributes
/// bits  60..63  underline shape
/// bit   63      clear
/// ```
///
/// with the color kinds none, named (`0..=15`), indexed (`0..=255`), and RGB.
/// A style that also has an underline color or a hyperlink sets bit 63 and
/// keeps the style in its canvas's pen table: the low 32 bits are the table
/// index, and bits 32..63 name the table. The table hands out one index per
/// distinct style, so two pens are equal exactly when they look the same,
/// and a canvas compares two columns' looks with one integer comparison.
///
/// A table pen stays valid for the life of its canvas, until
/// [`Canvas::compact`](super::Canvas::compact). A pen from another canvas, or
/// from before a compaction, draws with the default look.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(transparent)]
pub struct Pen(pub(crate) u64);

const FG: u32 = 0;
const BG: u32 = 26;
const ATTRS: u32 = 52;
const UNDERLINE: u32 = 60;
const TABLE: u64 = 1 << 63;

/// The bits of one color field: a 2-bit kind over a 24-bit value.
const COLOR: u64 = (1 << 26) - 1;
const FG_BITS: u64 = COLOR << FG;
const BG_BITS: u64 = COLOR << BG;
const UNDERLINE_BITS: u64 = 7 << UNDERLINE;

const fn attr(flag: AttrFlags) -> u64 {
    (flag.bits() as u64) << ATTRS
}

const REVERSE: u64 = attr(AttrFlags::REVERSE);
const ITALIC: u64 = attr(AttrFlags::ITALIC);
/// What marks a blank besides its background color.
const MARKS_BLANK: u64 = REVERSE | attr(AttrFlags::STRIKETHROUGH) | UNDERLINE_BITS;

const KIND_NAMED: u64 = 1;
const KIND_INDEXED: u64 = 2;
const KIND_RGB: u64 = 3;

impl Pen {
    /// The terminal's default look.
    pub const DEFAULT: Self = Self(0);

    /// The pen for a style with no underline color, or `None` when the style
    /// needs a pen table.
    ///
    /// ```rust
    /// use uncurses::color::Color;
    /// use uncurses::renderer::Pen;
    /// use uncurses::style::Style;
    ///
    /// let pen = Pen::inline(&Style::new().bold().fg(Color::Green)).unwrap();
    /// assert_eq!(pen.style(), Some(Style::new().bold().fg(Color::Green)));
    /// ```
    #[inline]
    pub const fn inline(style: &Style) -> Option<Self> {
        let attrs = style.attrs.bits();
        if style.underline_color.is_some() || attrs > 0xFF {
            return None;
        }
        Some(Self(
            (color_bits(style.fg) << FG)
                | (color_bits(style.bg) << BG)
                | ((attrs as u64) << ATTRS)
                | ((style.underline as u64) << UNDERLINE),
        ))
    }

    /// The style of an inline pen, or `None` for a pen kept in a table.
    #[inline]
    pub const fn style(self) -> Option<Style> {
        if self.0 & TABLE != 0 {
            return None;
        }
        Some(Style {
            fg: color_from_bits(self.0 >> FG),
            bg: color_from_bits(self.0 >> BG),
            underline_color: None,
            attrs: AttrFlags::from_bits_retain((self.0 >> ATTRS) as u16 & 0xFF),
            underline: underline_from_bits((self.0 >> UNDERLINE) as u8 & 7),
        })
    }

    /// The pen as a blank shows it: what a space drawn with this pen looks
    /// like, and so what the canvas keeps for a blank.
    ///
    /// A blank shows its background, an underline, and a strikethrough; the
    /// foreground and the attributes that change only how a glyph is drawn
    /// show nothing. In reverse video the foreground becomes the background,
    /// so only italics are dropped. A pen kept in a table is kept whole.
    ///
    /// ```rust
    /// use uncurses::color::Color;
    /// use uncurses::renderer::Pen;
    /// use uncurses::style::Style;
    ///
    /// let pen = Pen::inline(&Style::new().bold().fg(Color::Red).bg(Color::Blue)).unwrap();
    /// assert_eq!(pen.on_blank(), Pen::inline(&Style::new().bg(Color::Blue)).unwrap());
    /// ```
    #[inline(always)]
    pub const fn on_blank(self) -> Self {
        let keep = if self.0 & TABLE != 0 {
            u64::MAX
        } else if self.0 & REVERSE != 0 {
            !ITALIC
        } else {
            shown_on_blank(self.0)
        };
        Self(self.0 & keep)
    }

    /// Whether the terminal, drawing with this pen, draws `glyph` painted
    /// with `pen`: the same pen, or for a blank, a pen with its look.
    #[inline(always)]
    pub(crate) fn draws(self, glyph: Glyph, pen: Pen) -> bool {
        self == pen || (glyph == Glyph::SPACE && self.on_blank() == pen)
    }

    /// Resolve the next pen identically when emitting a stretch at once
    /// and when scheduling its cells independently.
    #[inline(always)]
    pub(super) fn for_cell(self, glyph: Glyph, pen: Pen) -> Pen {
        if glyph != Glyph::SPACE {
            pen
        } else if self.draws(glyph, pen) {
            self
        } else {
            self.toward_blank(pen)
        }
    }

    /// The pen nearest this one, as the terminal's, that draws a blank
    /// painted with `blank`: this pen's fields that a blank does not show,
    /// with the rest of `blank`.
    #[inline(always)]
    pub(crate) const fn toward_blank(self, blank: Pen) -> Pen {
        let canonical = blank.on_blank().0 == blank.0;
        if !canonical || (self.0 | blank.0) & TABLE != 0 || blank.0 & REVERSE != 0 {
            return blank;
        }
        Self(self.0 & !(shown_on_blank(blank.0) | BG_BITS | MARKS_BLANK) | blank.0)
    }

    /// Whether a blank drawn or erased with this pen holds more than it
    /// shows, such as a foreground: what reverse video would bring out.
    #[inline(always)]
    pub(super) const fn hides(self) -> bool {
        self.0 & TABLE != 0 || self.0 & REVERSE == 0 && self.0 & hidden(self.0) != 0
    }

    /// Whether a cell that shows this pen takes `pen` whole though it keeps
    /// each color `pen` leaves at the default. Under a `blank` the
    /// foreground does not show, and it is only sure to be the pen's when
    /// `known`.
    #[inline(always)]
    pub(super) const fn keeps_under(self, pen: Self, blank: bool, known: bool) -> bool {
        (pen.0 & BG_BITS != 0 || self.0 & BG_BITS == 0)
            && (blank || pen.0 & FG_BITS != 0 || known && self.0 & FG_BITS == 0)
    }

    /// Whether only renditions a VT420 changes in place tell `self` from
    /// `other`.
    #[inline(always)]
    pub(super) const fn differs_as_vt420(self, other: Self) -> bool {
        (self.0 ^ other.0) & !VT420 == 0
    }

    /// Whether every terminal erases to a blank that looks like `self`: a
    /// background color and nothing else, and no color at all without
    /// background color erase.
    #[inline(always)]
    pub(crate) const fn erasable(self, bce: bool) -> bool {
        self.0 & !BG_BITS == 0 && (bce || self.0 == 0)
    }

    /// The pen nearest this one, as the terminal's, with which an erase
    /// leaves blanks that look like `blank`, which must be erasable: its
    /// background, and nothing that would also mark the erased cells.
    #[inline(always)]
    pub(crate) const fn toward_erase(self, blank: Pen) -> Pen {
        if self.0 & TABLE != 0 {
            return blank;
        }
        Self(self.0 & !(BG_BITS | MARKS_BLANK) | blank.0)
    }

    /// Whether an erase, with this pen as the terminal's, leaves blanks that
    /// look like `blank`.
    #[inline(always)]
    pub(crate) const fn erases_to(self, blank: Pen) -> bool {
        self.0 & (TABLE | MARKS_BLANK) == 0 && self.0 & BG_BITS == blank.0
    }

    /// The pen as `profile` draws it. A pen kept in a table is returned as
    /// is; its style is converted when it is written.
    #[inline(always)]
    pub(crate) fn reduced(self, profile: Profile) -> Self {
        if self.0 & TABLE != 0 {
            return self;
        }
        match profile {
            Profile::TrueColor => self,
            Profile::Disabled => Self::DEFAULT,
            Profile::Ascii => Self(self.0 & !(FG_BITS | BG_BITS)),
            Profile::Ansi256 | Profile::Ansi => {
                let reduce = |shift: u32| reduce_color((self.0 >> shift) & COLOR, profile) << shift;
                Self(self.0 & !(FG_BITS | BG_BITS) | reduce(FG) | reduce(BG))
            }
        }
    }

    /// The table index of a pen kept in a table.
    #[inline(always)]
    pub(crate) const fn table_index(self) -> Option<u32> {
        if self.0 & TABLE != 0 {
            Some(self.0 as u32)
        } else {
            None
        }
    }

    /// Whether the pen is kept in a table.
    #[inline(always)]
    pub(crate) const fn in_table(self) -> bool {
        self.0 & TABLE != 0
    }

    /// The pen for entry `index` of the table named `table`.
    #[inline(always)]
    pub(crate) const fn from_table(table: u32, index: u32) -> Self {
        Self(TABLE | ((table as u64 & 0x7FFF_FFFF) << 32) | index as u64)
    }

    /// The name of the table a table pen belongs to.
    #[inline(always)]
    pub(crate) const fn table(self) -> u32 {
        (self.0 >> 32) as u32 & 0x7FFF_FFFF
    }
}

/// A color field as `profile` draws it, by the same conversion as
/// [`Profile::convert`]: a palette color through its palette entry, an RGB
/// color by the nearest palette color.
#[inline(always)]
fn reduce_color(bits: u64, profile: Profile) -> u64 {
    let value = bits as u32 & 0x00FF_FFFF;
    let rgb = || ((value >> 16) as u8, (value >> 8) as u8, value as u8);
    match (bits >> 24, profile) {
        (0, _) => 0,
        (KIND_RGB, Profile::Ansi256) => {
            (KIND_INDEXED << 24) | u64::from(rgb_to_ansi256_index(rgb()))
        }
        (KIND_RGB, _) => (KIND_NAMED << 24) | u64::from(rgb_to_ansi16_index(rgb())),
        (_, Profile::Ansi256) => {
            (KIND_INDEXED << 24) | u64::from(ANSI256_OF_INDEX[value as u8 as usize])
        }
        (_, _) => (KIND_NAMED << 24) | u64::from(ANSI16_OF_INDEX[value as u8 as usize]),
    }
}

#[inline(always)]
/// The fields of an inline pen, not in reverse video, that a blank shows:
/// its background and its lines, which are drawn in the foreground.
const fn shown_on_blank(bits: u64) -> u64 {
    let lines = MARKS_BLANK & !REVERSE;
    if bits & lines != 0 {
        BG_BITS | lines | FG_BITS
    } else {
        BG_BITS | lines
    }
}

const fn color_bits(color: Option<Color>) -> u64 {
    let (kind, value) = match color {
        None => return 0,
        Some(Color::Indexed(n)) => (KIND_INDEXED, n as u64),
        Some(Color::Rgb(r, g, b)) => (KIND_RGB, (r as u64) << 16 | (g as u64) << 8 | b as u64),
        Some(named) => match named.named_index() {
            Some(n) => (KIND_NAMED, n as u64),
            None => return 0,
        },
    };
    (kind << 24) | value
}

#[inline(always)]
const fn color_from_bits(bits: u64) -> Option<Color> {
    let value = bits as u32 & 0x00FF_FFFF;
    match (bits >> 24) & 3 {
        KIND_NAMED => Color::from_named(value as u8),
        KIND_INDEXED => Some(Color::Indexed(value as u8)),
        KIND_RGB => Some(Color::Rgb(
            (value >> 16) as u8,
            (value >> 8) as u8,
            value as u8,
        )),
        _ => None,
    }
}

const fn underline_from_bits(bits: u8) -> UnderlineStyle {
    match bits {
        1 => UnderlineStyle::Single,
        2 => UnderlineStyle::Double,
        3 => UnderlineStyle::Curly,
        4 => UnderlineStyle::Dotted,
        5 => UnderlineStyle::Dashed,
        _ => UnderlineStyle::None,
    }
}

impl fmt::Debug for Pen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.style(), self.table_index()) {
            (Some(style), _) => write!(f, "Pen({style:?})"),
            (_, Some(index)) => write!(f, "Pen(table {index})"),
            _ => unreachable!(),
        }
    }
}

/// The SGR sequence that changes the terminal's pen to `to`, written from
/// the packed bits of two inline pens as the profile draws them.
///
/// From a known pen it is the shortest of the delta and a reset followed by
/// the whole target; from an unknown one, the reset and the target in one
/// sequence. Attributes SGR clears in pairs are handled as
/// [`StyleDiff`](crate::style::StyleDiff) handles them.
#[derive(Clone, Copy)]
pub(crate) struct PenSgr {
    /// The terminal's pen, or `None` when it is not known.
    pub from: Option<Pen>,
    pub to: Pen,
}

impl PenSgr {
    #[inline]
    pub(super) fn between(from: Pen, to: Pen) -> Option<Self> {
        debug_assert!(!from.in_table() && !to.in_table());
        (from != to).then_some(Self {
            from: Some(from),
            to,
        })
    }

    /// Price the exact spelling chosen by the encoder, including a reset
    /// when it beats removing attributes individually.
    pub(super) fn encoded_len(self) -> usize {
        if let Some(from) = self.from {
            let diff = from.0 ^ self.to.0;
            let fg = self.to.0 & FG_BITS;
            let bg = self.to.0 & BG_BITS;
            // Assigning colors only sets a subset of the full pen.
            // There is nothing to remove, so a reset cannot be shorter.
            if diff >> ATTRS == 0
                && diff != 0
                && (diff & FG_BITS == 0 || fg != 0)
                && (diff & BG_BITS == 0 || bg != 0)
            {
                let colors = if diff & FG_BITS == 0 {
                    bg
                } else if diff & BG_BITS == 0 {
                    fg
                } else {
                    fg | bg
                };
                return 2 + params_len(colors);
            }
        }
        let mut bytes = SmallSeq::<{ SGR_LEN + SLACK }>::new();
        bytes.emit(self);
        bytes.len()
    }
}

const INTENSITY: u16 = AttrFlags::BOLD.bits() | AttrFlags::FAINT.bits();
const BLINK: u16 = AttrFlags::SLOW_BLINK.bits() | AttrFlags::RAPID_BLINK.bits();

// SAFETY: one SGR sequence of at most a reset, eight attributes, an
// underline shape, and two colors, all within `SGR_LEN`.
unsafe impl Emit for PenSgr {
    #[inline(always)]
    fn max_len(&self) -> usize {
        SGR_LEN
    }

    #[inline]
    fn emit(&self, w: &mut Writer<'_>) {
        let to = self.to.0;
        let Some(Pen(from)) = self.from else {
            reset_to(w, to);
            return;
        };
        if from == to {
            return;
        }
        if to == 0 {
            w.bytes(RESET);
            return;
        }
        if from == 0 {
            let mut p = Params::open(w);
            params(&mut p, to);
            p.close();
            return;
        }

        let start = w.written();
        let (from_attrs, to_attrs) = ((from >> ATTRS) as u16 & 0xFF, (to >> ATTRS) as u16 & 0xFF);
        let removed = from_attrs & !to_attrs;
        let diff = from ^ to;
        let mut p = Params::open(w);
        change_params(&mut p, diff, removed, to_attrs & !from_attrs, to);
        p.close();
        // Starting over can be shorter, but only when the delta clears
        // something: one that clears nothing sets a subset of the target.
        let cleared = |field: u64| diff & field != 0 && to & field == 0;
        let clears =
            removed != 0 || cleared(UNDERLINE_BITS) || cleared(FG_BITS) || cleared(BG_BITS);
        if clears && w.written() - start > 3 + params_len(to) {
            w.rewind(start);
            reset_to(w, to);
        }
    }
}

/// The parameters that take the attributes `removed` away, set those `added`,
/// and give the underline and the colors with a bit in `fields` the values
/// they have in `to`, clearing what `to` leaves unset.
#[inline(always)]
fn change_params(p: &mut Params<'_, '_>, fields: u64, removed: u16, mut added: u16, to: u64) {
    let to_attrs = (to >> ATTRS) as u16 & 0xFF;
    for (pair, clear) in [(INTENSITY, 22), (BLINK, 25)] {
        if removed & pair != 0 {
            p.code(clear);
            p.set_attrs(to_attrs & pair);
            added &= !pair;
        }
    }
    p.clear_attrs(removed & !(INTENSITY | BLINK));
    p.set_attrs(added);
    if fields & UNDERLINE_BITS != 0 {
        match to & UNDERLINE_BITS {
            0 => p.code(24),
            ul => p.underline(underline_from_bits((ul >> UNDERLINE) as u8)),
        }
    }
    for (shift, base) in [(FG, 30), (BG, 40)] {
        if fields >> shift & COLOR != 0 {
            match to >> shift & COLOR {
                0 => p.code(base + 9),
                color => color_params(p.writer(), color, base),
            }
        }
    }
}

/// `CSI ; <to> m`, whose empty parameter resets, or `CSI m` for the default
/// pen.
#[inline]
fn reset_to(w: &mut Writer<'_>, to: u64) {
    if to == 0 {
        w.bytes(RESET);
        return;
    }
    let mut p = Params::open(w);
    p.reset();
    params(&mut p, to);
    p.close();
}

/// The parameters that set an inline pen from the default.
#[inline(always)]
fn params(p: &mut Params<'_, '_>, pen: u64) {
    p.set_attrs((pen >> ATTRS) as u16 & 0xFF);
    p.underline(underline_from_bits((pen >> UNDERLINE) as u8 & 7));
    for (shift, base) in [(FG, 30), (BG, 40)] {
        let bits = (pen >> shift) & COLOR;
        if bits != 0 {
            color_params(p.writer(), bits, base);
        }
    }
}

/// The length of [`params`], separators included.
#[inline(always)]
fn params_len(pen: u64) -> usize {
    let attrs = 2 * ((pen >> ATTRS) & 0xFF).count_ones() as usize;
    let underline = match (pen >> UNDERLINE) & 7 {
        0 => 0,
        1 => 2,
        _ => 4,
    };
    let color = |shift: u32| {
        let bits = (pen >> shift) & COLOR;
        let value = bits as u32 & 0x00FF_FFFF;
        let byte = |v: u32| 2 + usize::from(v >= 10) + usize::from(v >= 100);
        match bits >> 24 {
            0 => 0,
            // `3n` and `4n`, or `9n` and `10n` for the bright half.
            KIND_NAMED => 3 + usize::from(shift == BG && value >= 8),
            KIND_INDEXED => 5 + byte(value),
            _ => 5 + byte(value >> 16) + byte((value >> 8) & 0xFF) + byte(value & 0xFF),
        }
    };
    attrs + underline + color(FG) + color(BG)
}

/// Write the parameters of a set color field, each followed by `;`.
#[inline(always)]
fn color_params(w: &mut Writer<'_>, bits: u64, base: u8) {
    let value = bits as u32 & 0x00FF_FFFF;
    let extended = [b'0' + base / 10, b'8', b';'];
    match bits >> 24 {
        KIND_NAMED => {
            let n = value as u8;
            w.decimal_u8_then(if n < 8 { base + n } else { base + 52 + n }, b';');
        }
        KIND_INDEXED => {
            w.array(extended);
            w.array(*b"5;");
            w.decimal_u8_then(value as u8, b';');
        }
        _ => {
            w.array(extended);
            w.array(*b"2;");
            w.rgb_then((value >> 16) as u8, (value >> 8) as u8, value as u8, b';');
        }
    }
}

/// The attributes of a pen, as its bits.
const ATTR_BITS: u64 = 0xFF << ATTRS;

/// Every field of an inline pen a bit of `bits` lies in, whole; each
/// attribute is a field.
#[inline(always)]
const fn fields(bits: u64) -> u64 {
    let mut whole = bits & ATTR_BITS;
    let groups = [FG_BITS, BG_BITS, UNDERLINE_BITS];
    let mut i = 0;
    while i < groups.len() {
        if bits & groups[i] != 0 {
            whole |= groups[i];
        }
        i += 1;
    }
    whole
}

/// What takes a set of cells from the pens they show to the pens painted
/// over the same glyphs, as one change of rendition for them all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Restyle {
    /// The fields that change in some cell.
    changed: u64,
    /// The fields some cell shows, and the values painted.
    wanted: u64,
    value: u64,
    /// The fields for which two cells want different values.
    torn: u64,
    /// The attributes some cell loses.
    removed: u64,
    /// Whether the change resets each cell first.
    resets: bool,
    /// Whether the terminal takes only the renditions of a VT420.
    vt420: bool,
}

/// The fields a VT420 changes in place: bold, underline, blink and reverse
/// video, each set and cleared on its own.
const VT420: u64 = attr(AttrFlags::BOLD.union(AttrFlags::SLOW_BLINK)) | REVERSE | UNDERLINE_BITS;
const SINGLE: u64 = (UnderlineStyle::Single as u64) << UNDERLINE;

/// The fields a blank drawn with the pen of `bits` has and does not show,
/// which come out when it goes into reverse video, or its foreground when
/// it takes a line.
const fn hidden(bits: u64) -> u64 {
    !(TABLE | ITALIC | REVERSE | shown_on_blank(bits))
}

impl Restyle {
    /// The change of one cell that shows `glyph` with `shown` and is painted
    /// with `next`, neither kept in a table, on a terminal that takes only
    /// the renditions of a VT420 if `vt420`. A blank is `bare` when it is
    /// known to hold nothing it does not show.
    #[inline]
    pub(super) fn of(glyph: Glyph, shown: Pen, next: Pen, bare: bool, vt420: bool) -> Self {
        let visible = |pen: Pen| shown_on_blank(pen.0) | REVERSE;
        let blank = glyph == Glyph::SPACE && next.on_blank() == next;
        let wanted = match (blank, next.0 & REVERSE != 0) {
            (false, _) => !TABLE,
            (true, true) => !(TABLE | ITALIC),
            (true, false) => visible(next),
        };
        // A blank out of reverse video, and without a line, keeps no record
        // of the fields it does not show, so they may hold anything when
        // reverse or a line shows them.
        let hidden = if blank && !bare && shown.0 & REVERSE == 0 {
            wanted & !visible(shown)
        } else {
            0
        };
        Self {
            changed: fields((shown.0 ^ next.0) & wanted) | hidden,
            wanted,
            value: next.0 & wanted,
            torn: 0,
            removed: (shown.0 | hidden) & !next.0 & wanted & ATTR_BITS,
            resets: false,
            vt420,
        }
    }

    /// Whether both set the same fields, to the same values.
    #[inline]
    pub(super) fn alike(self, other: Self) -> bool {
        self.set() == other.set()
            && (self.value ^ other.value) & self.set() == 0
            && self.removed == other.removed
    }

    /// The change of the cells of both.
    #[inline]
    pub(super) fn and(self, other: Self) -> Self {
        let shared = self.wanted & other.wanted;
        Self {
            changed: self.changed | other.changed,
            wanted: self.wanted | other.wanted,
            value: self.value | other.value & !self.wanted,
            torn: self.torn | other.torn | fields((self.value ^ other.value) & shared),
            removed: self.removed | other.removed,
            resets: false,
            vt420: self.vt420 || other.vt420,
        }
    }

    /// The fields the change sets: those that change in some cell, and the
    /// other attribute of a pair that clears as one.
    #[inline(always)]
    fn set(self) -> u64 {
        [INTENSITY, BLINK].iter().fold(self.changed, |set, &pair| {
            let pair = u64::from(pair) << ATTRS;
            if self.removed & pair != 0 {
                set | pair
            } else {
                set
            }
        })
    }

    /// Whether one change takes every cell to its own pen: no field it sets
    /// is wanted at two values, and the terminal takes each.
    #[inline(always)]
    pub(super) fn fits(self) -> bool {
        self.set() & self.torn == 0 && (!self.vt420 || self.is_vt420())
    }

    /// Whether the change is made of a VT420's renditions: no other field
    /// changes, or is set again beside one that does.
    #[inline(always)]
    fn is_vt420(self) -> bool {
        let underline = self.value & self.changed & UNDERLINE_BITS;
        self.changed & !VT420 == 0
            && self.value & self.set() & !VT420 == 0
            && (underline == 0 || underline == SINGLE)
    }

    /// Whether terminals agree what a cell with `pen` shows after a change
    /// made of a VT420's renditions: some clear bold and leave faint, and
    /// some know one shape of underline.
    #[inline(always)]
    fn is_settled(self, pen: Pen) -> bool {
        let underline = pen.0 & UNDERLINE_BITS;
        (self.set() & pen.0 & !VT420) == 0
            && (self.changed & UNDERLINE_BITS == 0 || underline == 0 || underline == SINGLE)
    }

    /// Whether any cell changes.
    #[inline(always)]
    pub(super) fn changes(self) -> bool {
        self.changed != 0
    }

    /// The same change by way of a reset, where every cell wants the same
    /// value of each field it shows.
    #[inline]
    pub(super) fn resetting(self) -> Option<Self> {
        (self.torn == 0 && !self.vt420).then_some(Self {
            changed: !TABLE,
            resets: true,
            ..self
        })
    }

    /// The change as `profile` draws it.
    #[inline]
    pub(super) fn reduced(self, profile: Profile) -> Self {
        Self {
            value: Pen(self.value).reduced(profile).0,
            ..self
        }
    }

    /// What a cell that shows `glyph` with `pen` shows once restyled, or
    /// `None` where that is not known; a blank is `bare` as in
    /// [`of`](Self::of). Holds for any cell the change reaches, whether it
    /// was one of those it was made from or not.
    #[inline]
    pub(super) fn apply(self, glyph: Glyph, pen: Pen, bare: bool) -> Option<Pen> {
        let pen = self.held(glyph, pen, bare)?;
        Some(if glyph == Glyph::SPACE {
            pen.on_blank()
        } else {
            pen
        })
    }

    /// The pen such a cell holds, with what a blank does not show.
    #[inline]
    pub(super) fn held(self, glyph: Glyph, pen: Pen, bare: bool) -> Option<Pen> {
        if pen.in_table() || self.vt420 && !self.is_settled(pen) {
            return None;
        }
        let known = self.set();
        let set = Pen(pen.0 & !known | self.value & known);
        let uncovers = glyph == Glyph::SPACE && !bare && {
            // Reverse video brings out every field a blank hides, and a
            // line its foreground, which a blank keeps only while it
            // shows it, in reverse video or in a line.
            let (adds, lines) = (set.0 & !pen.0, MARKS_BLANK & !REVERSE);
            adds & REVERSE != 0 && hidden(pen.0) & !known != 0
                || adds & lines != 0 && pen.0 & (REVERSE | lines) == 0 && FG_BITS & !known != 0
        };
        (!uncovers).then_some(set)
    }

    /// Write the parameters of the change, each followed by `;`.
    fn params(self, p: &mut Params<'_, '_>) {
        if self.resets {
            if self.value == 0 {
                p.code(0);
            } else {
                p.reset();
                params(p, self.value);
            }
            return;
        }
        change_params(
            p,
            self.changed,
            (self.removed >> ATTRS) as u16,
            ((self.value & self.changed) >> ATTRS) as u16 & 0xFF,
            self.value,
        );
    }
}

/// A [`Restyle`] of a rectangle of cells with `DECCARA`, zero-based and
/// inclusive, `None` for the screen's last row or column.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RestyleRect {
    pub top: u16,
    pub left: u16,
    pub bottom: Option<u16>,
    pub right: Option<u16>,
    pub change: Restyle,
}

impl RestyleRect {
    /// The number of bytes the sequence takes.
    pub(super) fn encoded_len(self) -> usize {
        let mut bytes = SmallSeq::<{ RESTYLE_LEN + SLACK }>::new();
        bytes.emit(self);
        bytes.len()
    }
}

/// `CSI`, four numbers of at most five digits with their separators, the
/// parameters of one SGR, and `$r` for its final byte.
const RESTYLE_LEN: usize = 4 * 6 + SGR_LEN + 1;

// SAFETY: at most `RESTYLE_LEN` bytes, as counted there: the change writes
// at most the parameters one SGR transition does.
unsafe impl Emit for RestyleRect {
    #[inline(always)]
    fn max_len(&self) -> usize {
        RESTYLE_LEN
    }

    #[inline]
    fn emit(&self, w: &mut Writer<'_>) {
        let mut p = Params::open(w);
        for first in [self.top, self.left] {
            p.writer().param_then(u32::from(first) + 1, b';');
        }
        for last in [self.bottom, self.right] {
            match last {
                Some(n) => p.writer().decimal_then(u32::from(n) + 1, b';'),
                None => p.writer().byte(b';'),
            }
        }
        self.change.params(&mut p);
        p.close();
        let end = w.written();
        w.rewind(end - 1);
        w.array(*b"$r");
    }
}

/// The styles of pens that do not fit in a word, one entry per distinct
/// style and link.
#[derive(Debug, Clone)]
pub(crate) struct PenTable {
    /// The name this table's pens carry; another table, or this one after a
    /// compaction, has another.
    name: u32,
    entries: Vec<Entry>,
    index: HashTable<u32>,
}

/// A style and link kept in a [`PenTable`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Entry {
    pub style: Style,
    pub link: Option<Arc<Link>>,
}

impl PenTable {
    /// An empty table whose pens carry `name`, which is 31 bits.
    pub fn named(name: u32) -> Self {
        Self {
            name: name & 0x7fff_ffff,
            entries: Vec::new(),
            index: HashTable::new(),
        }
    }

    /// The pen for `style` and `link`, adding a table entry when it needs one.
    ///
    /// An underline color without an underline shows nothing, so it is
    /// dropped and the style can fit in a word.
    pub fn pen(&mut self, style: &Style, link: Option<&Arc<Link>>) -> Pen {
        // A control character in a link would end OSC 8 early and send the
        // rest to the terminal as its own sequence.
        let link = link.filter(|link| {
            !link.url.is_empty()
                && !link
                    .url
                    .chars()
                    .chain(link.params.chars())
                    .any(char::is_control)
        });
        let mut style = *style;
        if style.underline == UnderlineStyle::None {
            style.underline_color = None;
        }
        if link.is_none()
            && let Some(pen) = Pen::inline(&style)
        {
            return pen;
        }
        // Hash and compare borrowed links. Only a miss acquires a
        // reference, and the directory owns exactly one copy per entry.
        let hash = FxBuildHasher.hash_one((style, link));
        if let Some(&index) = self.index.find(hash, |&i| {
            let entry = &self.entries[i as usize];
            (entry.style, entry.link.as_ref()) == (style, link)
        }) {
            return Pen::from_table(self.name, index);
        }
        let index = self.append(
            hash,
            Entry {
                style,
                link: link.cloned(),
            },
        );
        Pen::from_table(self.name, index)
    }

    fn append(&mut self, hash: u64, entry: Entry) -> u32 {
        let index = u32::try_from(self.entries.len()).expect("pen table overflow");
        self.entries.push(entry);
        self.index.insert_unique(hash, index, |&i| {
            let entry = &self.entries[i as usize];
            FxBuildHasher.hash_one((entry.style, entry.link.as_ref()))
        });
        index
    }

    /// The style and link a pen stands for.
    ///
    /// A pen from another table draws with the default look.
    #[inline]
    pub fn resolve(&self, pen: Pen) -> (Style, Option<&Arc<Link>>) {
        let Some(index) = pen.table_index() else {
            return (pen.style().unwrap_or_default(), None);
        };
        match self.entries.get(index as usize) {
            Some(entry) if pen.table() == self.name => (entry.style, entry.link.as_ref()),
            _ => (Style::default(), None),
        }
    }

    /// Whether a table pen is one of this table's.
    #[inline]
    pub fn owns(&self, pen: Pen) -> bool {
        pen.table() == self.name
            && pen
                .table_index()
                .is_some_and(|i| (i as usize) < self.entries.len())
    }

    /// The entry a pen of this table names.
    #[inline]
    pub fn index_of(&self, pen: Pen) -> Option<u32> {
        pen.table_index().filter(|_| self.owns(pen))
    }

    /// The name this table's pens carry.
    pub fn name(&self) -> u32 {
        self.name
    }

    /// The pen for entry `index`.
    #[inline]
    pub fn pen_at(&self, index: u32) -> Pen {
        Pen::from_table(self.name, index)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Keep only the entries `live` reports, renumbered in order, under the
    /// new `name`, and return the map from old index to new. Pens from
    /// before belong to no table.
    pub fn retain(&mut self, live: &[bool], name: u32) -> Vec<u32> {
        self.name = name;
        let mut remap = vec![u32::MAX; self.entries.len()];
        let survivors = live.iter().filter(|&&keep| keep).count();
        self.index = HashTable::with_capacity(survivors);
        let old = std::mem::replace(&mut self.entries, Vec::with_capacity(survivors));
        for (i, entry) in old.into_iter().enumerate() {
            if live[i] {
                let hash = FxBuildHasher.hash_one((entry.style, entry.link.as_ref()));
                remap[i] = self.append(hash, entry);
            }
        }
        remap
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ansi::emit::to_vec;
    use crate::style::StyleDiff;

    fn every_color() -> impl Iterator<Item = Option<Color>> {
        [None]
            .into_iter()
            .chain((0..16).map(Color::from_named))
            .chain((0..=255).step_by(7).map(|n| Some(Color::Indexed(n))))
            .chain([Some(Color::Rgb(0, 0, 0)), Some(Color::Rgb(255, 128, 1))])
    }

    fn inline(style: Style) -> Pen {
        Pen::inline(&style).unwrap()
    }

    #[test]
    fn inline_pens_round_trip_every_field() {
        for fg in every_color() {
            for bg in every_color() {
                for attrs in [0, 1, 0x55, 0xFF] {
                    let style = Style {
                        fg,
                        bg,
                        underline_color: None,
                        underline: UnderlineStyle::Dashed,
                        attrs: AttrFlags::from_bits_retain(attrs),
                    };
                    assert_eq!(Pen::inline(&style).unwrap().style(), Some(style));
                }
            }
        }
    }

    #[test]
    fn named_and_indexed_colors_stay_distinct() {
        let named = inline(Style::new().fg(Color::Red));
        let indexed = inline(Style::new().fg(Color::Indexed(1)));
        assert_ne!(named, indexed);
        assert_eq!(Pen::inline(&Style::new()), Some(Pen::DEFAULT));
    }

    #[test]
    fn a_restyle_takes_each_cell_to_the_pen_painted() {
        let pens: Vec<Pen> = [None, Some(Color::Red), Some(Color::Rgb(1, 2, 3))]
            .into_iter()
            .flat_map(|color| (0..=255).step_by(3).map(move |attrs| (color, attrs)))
            .map(|(color, attrs)| {
                inline(Style {
                    fg: color.filter(|_| attrs & 1 == 0),
                    bg: color,
                    underline: [UnderlineStyle::None, UnderlineStyle::Curly]
                        [usize::from(attrs % 5 == 0)],
                    attrs: AttrFlags::from_bits_retain(attrs),
                    ..Style::default()
                })
            })
            .collect();
        for glyph in [Glyph::SPACE, Glyph::ascii(b'a').unwrap()] {
            let pen = |i: usize| match glyph {
                Glyph::SPACE => pens[i % pens.len()].on_blank(),
                _ => pens[i % pens.len()],
            };
            for i in 0..pens.len() {
                for j in 0..pens.len() {
                    let (shown, next) = (pen(i), pen(j));
                    let one = Restyle::of(glyph, shown, next, false, false);
                    assert!(one.fits());
                    assert_eq!(one.changes(), shown != next);
                    for change in [Some(one), one.resetting()].into_iter().flatten() {
                        assert_eq!(change.apply(glyph, shown, false), Some(next));
                    }
                    let (shown2, next2) = (pen(i + 7), pen(j + 1));
                    let both = one.and(Restyle::of(glyph, shown2, next2, false, false));
                    if both.fits() {
                        assert_eq!(both.apply(glyph, shown, false), Some(next));
                        assert_eq!(both.apply(glyph, shown2, false), Some(next2));
                    }
                }
            }
        }
    }

    #[test]
    fn a_restyle_is_priced_as_it_is_written() {
        let written = |shown: Style, next: Style, right: Option<u16>| {
            let rect = RestyleRect {
                top: 0,
                left: 4,
                bottom: Some(9),
                right,
                change: Restyle::of(
                    Glyph::ascii(b'a').unwrap(),
                    inline(shown),
                    inline(next),
                    false,
                    false,
                ),
            };
            let bytes = to_vec(&rect);
            assert_eq!(rect.encoded_len(), bytes.len());
            bytes.escape_ascii().to_string()
        };
        let plain = Style::new;
        assert_eq!(written(plain(), plain().faint(), None), r"\x1b[;5;10;;2$r");
        // Bold and faint clear as one, so the one that stays is set again.
        assert_eq!(
            written(plain().bold().faint(), plain().bold(), Some(19)),
            r"\x1b[;5;10;20;22;1$r"
        );
        assert_eq!(
            written(
                plain().bg(Color::Blue).underline(),
                plain().fg(Color::Red),
                None
            ),
            r"\x1b[;5;10;;24;31;49$r"
        );
    }

    #[test]
    fn the_table_hands_out_one_pen_per_distinct_look() {
        let mut table = PenTable::named(1);
        let underlined = Style::new().underline().underline_color(Color::Red);
        let link = Arc::new(Link {
            url: "https://example.test".into(),
            params: String::new(),
        });
        let same_link = Arc::new((*link).clone());
        let a = table.pen(&underlined, None);
        assert_eq!(table.pen(&underlined, None), a);
        let b = table.pen(&Style::new(), Some(&link));
        assert_eq!(table.pen(&Style::new(), Some(&same_link)), b);
        assert_ne!(a, b);
        assert_eq!(table.len(), 2);
        assert_eq!(table.resolve(a).0, underlined);
        assert_eq!(table.resolve(b).1, Some(&link));
        // An empty URL is no link, so the style fits inline.
        let empty = Arc::new(Link {
            url: String::new(),
            params: "id=x".into(),
        });
        assert_eq!(table.pen(&Style::new(), Some(&empty)), Pen::DEFAULT);
        // An underline color without an underline shows nothing.
        assert_eq!(
            table.pen(&Style::new().bold().underline_color(Color::Red), None),
            inline(Style::new().bold())
        );
    }

    #[test]
    fn a_blank_keeps_only_what_shows_on_it() {
        let red_on_blue = inline(Style::new().fg(Color::Red).bg(Color::Blue).bold().italic());
        assert_eq!(red_on_blue.on_blank(), inline(Style::new().bg(Color::Blue)));
        // Its lines are drawn in the foreground.
        let marked = inline(
            Style::new()
                .fg(Color::Red)
                .underline()
                .strikethrough()
                .bold(),
        );
        assert_eq!(
            marked.on_blank(),
            inline(Style::new().fg(Color::Red).underline().strikethrough())
        );
        // In reverse video the foreground is the background.
        let reversed = inline(Style::new().fg(Color::Red).reverse().bold().italic());
        assert_eq!(
            reversed.on_blank(),
            inline(Style::new().fg(Color::Red).reverse().bold())
        );
        assert_eq!(Pen::from_table(0, 0).on_blank(), Pen::from_table(0, 0));
        for pen in [red_on_blue, marked, reversed] {
            assert_eq!(pen.on_blank().on_blank(), pen.on_blank());
            assert!(pen.draws(Glyph::SPACE, pen.on_blank()));
            assert!(
                !pen.draws(Glyph::ascii(b'x').unwrap(), pen.on_blank()) || pen == pen.on_blank()
            );
        }
    }

    #[test]
    fn moving_toward_a_blank_or_an_erase_changes_only_what_it_must() {
        let wire = inline(
            Style::new()
                .fg(Color::Red)
                .bold()
                .bg(Color::Green)
                .underline(),
        );
        let blank = inline(Style::new().bg(Color::Blue));
        let toward = wire.toward_blank(blank);
        assert_eq!(
            toward,
            inline(Style::new().fg(Color::Red).bold().bg(Color::Blue))
        );
        assert!(toward.draws(Glyph::SPACE, blank));
        assert!(blank.erasable(true) && !blank.erasable(false));
        let erasing = wire.toward_erase(blank);
        assert!(erasing.erases_to(blank));
        assert_eq!(erasing, toward);
        assert!(!wire.erases_to(wire.on_blank()));
        assert!(Pen::DEFAULT.erasable(false));
        let reversed = inline(Style::new().reverse());
        assert_eq!(wire.toward_blank(reversed), reversed);
    }

    /// Every inline pen change matches the style diff of the two styles,
    /// whether written as a delta or as a reset.
    #[test]
    fn pen_sgr_matches_the_style_diff() {
        let colors: Vec<_> = every_color().step_by(5).collect();
        let mut pens = Vec::new();
        for (i, &fg) in colors.iter().enumerate() {
            for &bg in colors.iter().skip(i % 3).step_by(3) {
                for attrs in [0u16, 1, 2, 3, 0x18, 0x24, 0xFF] {
                    for underline in [
                        UnderlineStyle::None,
                        UnderlineStyle::Single,
                        UnderlineStyle::Curly,
                    ] {
                        pens.push(inline(Style {
                            fg,
                            bg,
                            underline_color: None,
                            underline,
                            attrs: AttrFlags::from_bits_retain(attrs),
                        }));
                    }
                }
            }
        }
        for (i, &from) in pens.iter().enumerate() {
            for &to in pens.iter().skip(i % 11).step_by(11) {
                let diff = StyleDiff {
                    from: from.style().unwrap(),
                    to: to.style().unwrap(),
                };
                let sgr = PenSgr {
                    from: Some(from),
                    to,
                };
                let bytes = to_vec(&sgr);
                assert_eq!(bytes, to_vec(&diff), "{from:?} -> {to:?}");
                assert_eq!(sgr.encoded_len(), bytes.len(), "{from:?} -> {to:?}");
            }
            let mut reset = b"\x1b[;".to_vec();
            let opener = to_vec(&from.style().unwrap());
            if opener.is_empty() {
                reset = b"\x1b[m".to_vec();
            } else {
                reset.extend_from_slice(&opener[2..]);
            }
            assert_eq!(
                to_vec(&PenSgr {
                    from: None,
                    to: from
                }),
                reset
            );
            assert_eq!(params_len(from.0), opener.len().saturating_sub(2));
        }
    }

    #[test]
    fn reducing_a_pen_matches_converting_its_style() {
        for profile in [
            Profile::TrueColor,
            Profile::Ansi256,
            Profile::Ansi,
            Profile::Ascii,
            Profile::Disabled,
        ] {
            for fg in every_color() {
                for bg in every_color().step_by(3) {
                    let style = Style::new().bold();
                    let style = Style { fg, bg, ..style };
                    let reduced = inline(style).reduced(profile);
                    let converted = crate::style::diff::convert_style(style, profile);
                    assert_eq!(reduced.style(), Some(converted), "{profile:?} {style:?}");
                }
            }
        }
    }
}
