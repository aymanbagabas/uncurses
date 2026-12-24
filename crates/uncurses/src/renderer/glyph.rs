//! What one column shows, packed into 32 bits.

use std::fmt;
use std::ops::Deref;

/// What one column of a [`Canvas`](super::Canvas) shows.
///
/// A glyph is four bytes, read little-endian, in one of four shapes:
///
/// ```text
/// byte 0       bytes 1..=3                  meaning
/// 00           00 00 00                     continuation of a wide glyph
/// 20..=7E      00 00 00                     printable ASCII, one column
/// C2..=F4      rest of the UTF-8 scalar     one scalar; bit 30 marks two columns
/// 80..=BF      cluster index (24 bits)      a cluster; byte 0 & 3F is its width
/// ```
///
/// Byte 0 of a scalar is its UTF-8 lead byte, so the glyph *is* its own
/// encoding: writing it out is one four-byte store of the word with the width
/// flag masked off, advanced by the length the lead byte implies. A lead byte
/// can never be a UTF-8 continuation byte (`80..=BF`), which leaves that range
/// free to mark clusters, and the fourth byte of a scalar is either absent
/// or a continuation byte whose bit 6 is always clear, which leaves bit 30
/// free for the width. Equality of two glyphs is equality of what they show.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(transparent)]
pub struct Glyph(pub(crate) u32);

/// Bit 30: an inline scalar takes two columns.
const WIDE: u32 = 1 << 30;

/// UTF-8 sequence lengths by the high nibble of the lead byte, four bits per
/// nibble: `0..=7` are ASCII (1), `8..=B` never lead (0), `C..=D` lead two
/// bytes, `E` three, and `F` four.
const UTF8_LEN: u64 = 0x4322_0000_1111_1111;

impl Glyph {
    /// The column after a wide glyph, which that glyph draws.
    pub const CONTINUATION: Self = Self(0);

    /// A space.
    pub const SPACE: Self = Self(b' ' as u32);

    /// A column whose content is not known, such as every column before the
    /// first frame: a cluster no atlas ever holds. It is no scalar, so it
    /// carries no bytes to write, and nothing a writer stores is equal to
    /// it. It takes one column, so it owns no continuation.
    pub(crate) const UNKNOWN: Self = Self((Self::MAX_CLUSTER + 1) << 8 | 0x81);

    /// The longest cluster index a glyph can hold.
    pub(crate) const MAX_CLUSTER: u32 = (1 << 24) - 2;

    /// The widest cluster a glyph can hold.
    pub const MAX_WIDTH: u8 = 0x3F;

    /// A printable ASCII byte, or `None` for a control byte or a byte that is
    /// not ASCII.
    #[inline(always)]
    pub const fn ascii(b: u8) -> Option<Self> {
        if b.is_ascii_graphic() || b == b' ' {
            Some(Self(b as u32))
        } else {
            None
        }
    }

    /// One scalar that takes `width` columns, 1 or 2.
    ///
    /// Returns `None` for a width outside that range and for a control
    /// character. Measure the width with the same policy the terminal uses,
    /// such as [`WidthMode::grapheme_width`](crate::text::WidthMode::grapheme_width).
    #[inline]
    pub const fn scalar(c: char, width: u8) -> Option<Self> {
        if width == 0 || width > 2 {
            return None;
        }
        if c.is_ascii() {
            return match Self::ascii(c as u8) {
                Some(g) if width == 1 => Some(g),
                _ => None,
            };
        }
        // C1 controls act like their escaped forms on many terminals.
        if matches!(c as u32, 0x80..=0x9F) {
            return None;
        }
        let mut bytes = [0; 4];
        c.encode_utf8(&mut bytes);
        let word = u32::from_le_bytes(bytes);
        Some(Self(if width == 2 { word | WIDE } else { word }))
    }

    /// The glyph for `text` when it is one scalar, which is its own
    /// encoding: `Some` of the glyph, or of `None` for a control character
    /// or a width the scalar cannot take; `None` when `text` holds more or
    /// less than one scalar.
    #[inline(always)]
    pub(crate) const fn encoding(text: &str, width: u8) -> Option<Option<Self>> {
        let (word, len) = match *text.as_bytes() {
            [a] => (a as u32, 1),
            [a, b] => (a as u32 | (b as u32) << 8, 2),
            [a, b, c] => (a as u32 | (b as u32) << 8 | (c as u32) << 16, 3),
            [a, b, c, d] => (u32::from_le_bytes([a, b, c, d]), 4),
            _ => return None,
        };
        // Its lead byte says how long the first scalar is.
        if (UTF8_LEN >> ((word as u8 >> 4) * 4)) & 0xF != len {
            return None;
        }
        Some(match (len, width) {
            (1, 1) => Self::ascii(word as u8),
            (1, _) | (_, 0) | (_, 3..) => None,
            // C1 controls, `C2 80` to `C2 9F`, act like their escaped forms
            // on many terminals.
            _ if word & 0xE0FF == 0x80C2 => None,
            (_, 1) => Some(Self(word)),
            _ => Some(Self(word | WIDE)),
        })
    }

    /// A cluster stored at `index` that takes `width` columns.
    #[inline(always)]
    pub(crate) const fn cluster(index: u32, width: u8) -> Self {
        debug_assert!(index <= Self::MAX_CLUSTER && width >= 1 && width <= Self::MAX_WIDTH);
        Self(index << 8 | 0x80 | width as u32)
    }

    /// The number of columns the glyph takes: `0` for a continuation.
    #[inline(always)]
    pub const fn width(self) -> u8 {
        let lead = self.0 as u8;
        if lead < 0x80 {
            (self.0 != 0) as u8
        } else if lead < 0xC0 {
            lead & 0x3F
        } else {
            1 + (self.0 & WIDE != 0) as u8
        }
    }

    /// Whether this is the continuation of a wide glyph.
    #[inline(always)]
    pub const fn is_continuation(self) -> bool {
        self.0 == 0
    }

    /// Whether the glyph is one printable ASCII byte.
    #[inline(always)]
    pub const fn is_ascii(self) -> bool {
        self.0.wrapping_sub(1) < 0x7F
    }

    /// The cluster index, for a cluster.
    #[inline(always)]
    pub(crate) const fn cluster_index(self) -> Option<u32> {
        if self.0 as u8 & 0xC0 == 0x80 {
            Some(self.0 >> 8)
        } else {
            None
        }
    }

    /// The UTF-8 bytes of a scalar glyph as a little-endian word, and their
    /// count. A cluster or a continuation counts zero bytes.
    #[inline(always)]
    pub(crate) const fn utf8(self) -> (u32, usize) {
        let len = (UTF8_LEN >> ((self.0 as u8 >> 4) * 4)) & 0xF;
        // A continuation's lead nibble claims one byte; it draws none.
        let len = if self.0 == 0 { 0 } else { len as usize };
        (self.0 & !WIDE, len)
    }

    /// The scalar of a scalar glyph.
    #[inline]
    pub(crate) fn scalar_value(self) -> Option<char> {
        if self.is_ascii() {
            return Some(char::from(self.0 as u8));
        }
        let (word, len) = self.utf8();
        let bytes = word.to_le_bytes();
        std::str::from_utf8(bytes.get(..len)?).ok()?.chars().next()
    }
}

/// The text of a [`Glyph`], from [`Canvas::text`](super::Canvas::text).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlyphText<'a> {
    /// A scalar, held by value.
    Scalar {
        /// The UTF-8 bytes, padded with zeros.
        bytes: [u8; 4],
        /// How many of the bytes are the scalar's.
        len: u8,
    },
    /// A cluster, borrowed from the canvas.
    Cluster(&'a str),
}

impl Deref for GlyphText<'_> {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            // Scalar glyphs are built from `char`s, so the bytes are UTF-8.
            Self::Scalar { bytes, len } => {
                std::str::from_utf8(&bytes[..usize::from(*len)]).unwrap_or("")
            }
            Self::Cluster(text) => text,
        }
    }
}

impl fmt::Display for GlyphText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self)
    }
}

impl fmt::Debug for Glyph {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_continuation() {
            return f.write_str("Glyph::CONTINUATION");
        }
        if *self == Self::UNKNOWN {
            return f.write_str("Glyph::UNKNOWN");
        }
        if let Some(index) = self.cluster_index() {
            return write!(f, "Glyph(cluster {index}, width {})", self.width());
        }
        let (word, len) = self.utf8();
        let bytes = word.to_le_bytes();
        let text = std::str::from_utf8(&bytes[..len]).unwrap_or("\u{fffd}");
        write!(f, "Glyph({text:?}, width {})", self.width())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scalar_glyph_is_its_own_utf8_encoding() {
        for (c, width) in [
            ('a', 1),
            ('~', 1),
            ('\u{e9}', 1),
            ('\u{4e2d}', 2),
            ('\u{1f600}', 2),
            ('\u{10ffff}', 1),
        ] {
            let glyph = Glyph::scalar(c, width).unwrap();
            let (word, len) = glyph.utf8();
            assert_eq!(
                &word.to_le_bytes()[..len],
                c.to_string().as_bytes(),
                "{c:?}"
            );
            assert_eq!(glyph.width(), width, "{c:?}");
            assert!(glyph.cluster_index().is_none());
            assert_eq!(glyph.is_ascii(), c.is_ascii());
        }
    }

    #[test]
    fn controls_and_impossible_widths_are_not_glyphs() {
        assert_eq!(Glyph::ascii(b'\n'), None);
        assert_eq!(Glyph::ascii(0x7F), None);
        assert_eq!(Glyph::ascii(0x80), None);
        assert_eq!(Glyph::scalar('\t', 1), None);
        assert_eq!(Glyph::scalar('\u{9b}', 1), None);
        assert_eq!(Glyph::scalar('a', 2), None);
        assert_eq!(Glyph::scalar('\u{4e2d}', 0), None);
        assert_eq!(Glyph::scalar('\u{4e2d}', 3), None);
    }

    #[test]
    fn every_scalar_round_trips_with_either_width() {
        for c in (0..=0x10FFFFu32)
            .filter_map(char::from_u32)
            .filter(|c| !c.is_ascii() && !c.is_control())
        {
            for width in [1, 2] {
                let glyph = Glyph::scalar(c, width).unwrap();
                let (word, len) = glyph.utf8();
                assert_eq!(
                    &word.to_le_bytes()[..len],
                    c.encode_utf8(&mut [0; 4]).as_bytes()
                );
                assert_eq!(glyph.width(), width);
                assert!(!glyph.is_continuation() && glyph != Glyph::UNKNOWN);
                assert!(glyph.cluster_index().is_none());
            }
        }
    }

    #[test]
    fn clusters_and_continuations_carry_no_inline_bytes() {
        let cluster = Glyph::cluster(Glyph::MAX_CLUSTER, Glyph::MAX_WIDTH);
        assert_eq!(cluster.cluster_index(), Some(Glyph::MAX_CLUSTER));
        assert_eq!(cluster.width(), Glyph::MAX_WIDTH);
        assert_eq!(cluster.utf8().1, 0);
        assert_eq!(Glyph::cluster(0, 2).width(), 2);
        assert_eq!(Glyph::CONTINUATION.width(), 0);
        assert_eq!(Glyph::CONTINUATION.utf8().1, 0);
        assert!(!Glyph::CONTINUATION.is_ascii());
        assert_eq!(Glyph::UNKNOWN.utf8().1, 0);
        // It owns no continuation that a resize or a paint could rebuild.
        assert_eq!(Glyph::UNKNOWN.width(), 1);
    }
}

/// The glyphs of scalars measured lately, direct-mapped by a hash of the
/// scalar. A terminal UI paints a few scalars beyond ASCII, such as box
/// drawing, braille, and block elements, over and over, and measuring one
/// is a walk through several Unicode property tables; a hit is a load and
/// a compare.
///
/// Only scalars from U+0080 up are kept or looked up, so the empty entry,
/// keyed by NUL, never matches.
#[derive(Debug, Clone, Default)]
pub(crate) struct ScalarMemo(Option<Box<[(char, Glyph); 256]>>);

impl ScalarMemo {
    #[inline(always)]
    fn slot(c: char) -> usize {
        ((c as u32).wrapping_mul(0x9E37_79B9) >> 24) as usize
    }

    /// The glyph kept for `c`.
    #[inline(always)]
    pub fn get(&self, c: char) -> Option<Glyph> {
        debug_assert!(!c.is_ascii());
        let (key, glyph) = self.0.as_ref()?[Self::slot(c)];
        (key == c).then_some(glyph)
    }

    /// Keep `glyph` for `c`, in place of whatever shared its slot.
    #[inline(always)]
    pub fn put(&mut self, c: char, glyph: Glyph) {
        debug_assert!(!c.is_ascii());
        self.0
            .get_or_insert_with(|| Box::new([('\0', Glyph::UNKNOWN); 256]))[Self::slot(c)] =
            (c, glyph);
    }

    /// Forget every glyph, as when the width policy changes.
    pub fn clear(&mut self) {
        self.0 = None;
    }
}
