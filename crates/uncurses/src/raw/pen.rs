//! How one column looks, packed into 64 bits.

use std::fmt;
use std::sync::Arc;

use rustc_hash::FxHashMap;

use crate::color::Color;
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

const KIND_NAMED: u32 = 1;
const KIND_INDEXED: u32 = 2;
const KIND_RGB: u32 = 3;

impl Pen {
    /// The terminal's default look.
    pub const DEFAULT: Self = Self(0);

    /// The pen for a style with no underline color, or `None` when the style
    /// needs a pen table.
    ///
    /// ```rust
    /// use uncurses::color::Color;
    /// use uncurses::raw::Pen;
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

    /// The table index of a pen kept in a table.
    #[inline(always)]
    pub(crate) const fn table_index(self) -> Option<u32> {
        if self.0 & TABLE != 0 {
            Some(self.0 as u32)
        } else {
            None
        }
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

    /// A table pen no table names, which marks an empty cache slot.
    pub(crate) const UNNAMED: Self = Self(TABLE | (0x7FFF_FFFF << 32) | u32::MAX as u64);

    /// Whether the pen paints a space the way the terminal's background
    /// color erase does: no attribute, underline, or link that shows on a
    /// blank, whatever the colors.
    #[inline(always)]
    pub(crate) const fn erases_like_blank(self) -> bool {
        const SHOWS_ON_BLANK: u64 =
            ((AttrFlags::REVERSE.bits() as u64 | AttrFlags::STRIKETHROUGH.bits() as u64) << ATTRS)
                | (7 << UNDERLINE);
        self.0 & (TABLE | SHOWS_ON_BLANK) == 0
    }

    /// The pen with only the background kept, which is what an erase leaves.
    #[inline(always)]
    pub(crate) const fn background_only(self) -> Self {
        Self(self.0 & (((1 << 26) - 1) << BG))
    }
}

const fn color_bits(color: Option<Color>) -> u64 {
    let (kind, value) = match color {
        None => return 0,
        Some(Color::Indexed(n)) => (KIND_INDEXED, n as u32),
        Some(Color::Rgb(r, g, b)) => (KIND_RGB, (r as u32) << 16 | (g as u32) << 8 | b as u32),
        Some(named) => match named.named_index() {
            Some(n) => (KIND_NAMED, n as u32),
            None => return 0,
        },
    };
    ((kind << 24) | value) as u64
}

const fn color_from_bits(bits: u64) -> Option<Color> {
    let value = bits as u32 & 0x00FF_FFFF;
    match (bits >> 24) as u32 & 3 {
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

/// The SGR change between two inline pens that differ only in colors the
/// target sets: one sequence with the changed colors' parameters, written
/// straight from the packed bits.
///
/// Any other change between inline pens is a [`StyleDiff`] of their styles.
///
/// [`StyleDiff`]: crate::style::StyleDiff
#[derive(Clone, Copy)]
pub(crate) struct ColorChange {
    from: Pen,
    to: Pen,
}

impl ColorChange {
    /// The change from `from` to `to`, when it is only colors the target
    /// sets.
    #[inline(always)]
    pub fn new(from: Pen, to: Pen) -> Option<Self> {
        let changed = from.0 ^ to.0;
        let fg_set = (to.0 >> FG) & COLOR >= 1 << 24;
        let bg_set = (to.0 >> BG) & COLOR >= 1 << 24;
        let only_colors = (from.0 | to.0) & TABLE == 0
            && changed & !((COLOR << FG) | (COLOR << BG)) == 0
            && (changed & (COLOR << FG) == 0 || fg_set)
            && (changed & (COLOR << BG) == 0 || bg_set);
        (only_colors && changed != 0).then_some(Self { from, to })
    }
}

// SAFETY: the introducer and at most two colors of `38;2;255;255;255;`.
unsafe impl crate::ansi::emit::Emit for ColorChange {
    #[inline(always)]
    fn max_len(&self) -> usize {
        2 + 2 * 17
    }

    #[inline(always)]
    fn emit(&self, w: &mut crate::ansi::emit::Writer<'_>) {
        let changed = self.from.0 ^ self.to.0;
        w.array(*b"\x1b[");
        for (shift, base) in [(FG, 30), (BG, 40)] {
            if changed & (COLOR << shift) != 0 {
                color_params(w, (self.to.0 >> shift) & COLOR, base);
            }
        }
        // The last parameter's `;` becomes the final byte.
        w.rewind(w.written() - 1);
        w.byte(b'm');
    }
}

/// Write the parameters of a set color field, each followed by `;`.
#[inline(always)]
fn color_params(w: &mut crate::ansi::emit::Writer<'_>, bits: u64, base: u8) {
    let value = bits as u32 & 0x00FF_FFFF;
    let extended = [b'0' + base / 10, b'8', b';'];
    match (bits >> 24) as u32 {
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

/// The styles of pens that do not fit in a word, one entry per distinct
/// style and link.
#[derive(Debug, Clone)]
pub(crate) struct PenTable {
    /// The name this table's pens carry; another table, or this one after a
    /// compaction, has another.
    name: u32,
    entries: Vec<Entry>,
    index: FxHashMap<Entry, u32>,
}

impl Default for PenTable {
    fn default() -> Self {
        Self {
            name: fresh_name(),
            entries: Vec::new(),
            index: FxHashMap::default(),
        }
    }
}

/// A table name not handed out before in this process, short of wrapping
/// 2^31 tables.
fn fresh_name() -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed) % 0x7FFF_FFFF
}

/// A style and link kept in a [`PenTable`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Entry {
    pub style: Style,
    pub link: Option<Arc<Link>>,
}

impl PenTable {
    /// The pen for `style` and `link`, adding a table entry when it needs one.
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
        if link.is_none()
            && let Some(pen) = Pen::inline(style)
        {
            return pen;
        }
        let entry = Entry {
            style: *style,
            link: link.cloned(),
        };
        if let Some(&index) = self.index.get(&entry) {
            return Pen::from_table(self.name, index);
        }
        let index = u32::try_from(self.entries.len()).expect("pen table overflow");
        self.entries.push(entry.clone());
        self.index.insert(entry, index);
        Pen::from_table(self.name, index)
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

    /// Keep only the entries `live` reports, renumbered in order, and return
    /// the map from old index to new. The table takes a new name, so pens
    /// from before belong to no table.
    pub fn retain(&mut self, live: &[bool]) -> Vec<u32> {
        self.name = fresh_name();
        let mut remap = vec![u32::MAX; self.entries.len()];
        let mut kept = Vec::new();
        self.index.clear();
        for (old, entry) in std::mem::take(&mut self.entries).into_iter().enumerate() {
            if live[old] {
                remap[old] = kept.len() as u32;
                self.index.insert(entry.clone(), kept.len() as u32);
                kept.push(entry);
            }
        }
        self.entries = kept;
        remap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every_color() -> impl Iterator<Item = Option<Color>> {
        [None]
            .into_iter()
            .chain((0..16).map(Color::from_named))
            .chain((0..=255).step_by(7).map(|n| Some(Color::Indexed(n))))
            .chain([Some(Color::Rgb(0, 0, 0)), Some(Color::Rgb(255, 128, 1))])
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
        let named = Pen::inline(&Style::new().fg(Color::Red)).unwrap();
        let indexed = Pen::inline(&Style::new().fg(Color::Indexed(1))).unwrap();
        assert_ne!(named, indexed);
        assert_eq!(Pen::inline(&Style::new()), Some(Pen::DEFAULT));
    }

    #[test]
    fn the_table_hands_out_one_pen_per_distinct_look() {
        let mut table = PenTable::default();
        let underlined = Style::new().underline_color(Color::Red);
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
    }

    #[test]
    fn erasing_keeps_the_background_and_shows_nothing_else() {
        let pen = Pen::inline(&Style::new().fg(Color::Red).bg(Color::Blue).bold()).unwrap();
        assert!(pen.erases_like_blank());
        assert_eq!(
            pen.background_only().style(),
            Some(Style::new().bg(Color::Blue))
        );
        for style in [
            Style::new().reverse(),
            Style::new().strikethrough(),
            Style::new().underline(),
        ] {
            assert!(!Pen::inline(&style).unwrap().erases_like_blank());
        }
        assert!(!Pen::from_table(0, 0).erases_like_blank());
    }
}
