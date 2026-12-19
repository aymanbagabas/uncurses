//! How one column looks, packed into 64 bits.

use std::fmt;
use std::sync::Arc;

use hashbrown::HashTable;
use rustc_hash::FxBuildHasher;
use std::hash::BuildHasher;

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
/// A table pen stays valid for the life of its canvas. A pen from another
/// canvas draws with the default look.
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
            BG_BITS | MARKS_BLANK & !REVERSE
        };
        Self(self.0 & keep)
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
}

#[inline(always)]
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

/// The styles of pens that do not fit in a word, one entry per distinct
/// style and link.
#[derive(Debug, Clone)]
pub(crate) struct PenTable {
    /// The name this table's pens carry; another table has another.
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
        let marked = inline(Style::new().fg(Color::Red).underline().strikethrough());
        assert_eq!(
            marked.on_blank(),
            inline(Style::new().underline().strikethrough())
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
        }
    }
}
