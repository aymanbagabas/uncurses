//! A codepoint map for Glyph Protocol registrations.
//!
//! [`GlyphMap`] keys each registration by its codepoint in
//! [`GLYPH_BLOCK`], `U+100000` through `U+1003FF`. Both insert methods
//! return that codepoint. Draw it into cells as ordinary text.
//!
//! Share one map between applications and widgets that use the same terminal
//! session. Each new map allocates from the start of the same registration block.
//!
//! The map keeps local data only. It writes requests through
//! [`uncurses::ansi::glyph`], and the terminal reports results as
//! [`Event::Glyph`](uncurses::event::Event::Glyph). Send registrations only
//! after [`Capabilities::glyph_protocol`](uncurses::program::Capabilities::glyph_protocol)
//! reports support, and only in a format that the reply lists.
//!
//! A terminal can bind a glyph to text when the text is printed. After you
//! replace a registration or reuse a removed codepoint, register it again,
//! wait for success, then call [`Screen::invalidate`](uncurses::screen::Screen::invalidate)
//! before rendering. This forces unchanged cells to print again.
//! Register every glyph again after [`Program::resume`](uncurses::program::Program::resume)
//! or a terminal reset. The application tracks accepted registrations and
//! resets that state with the terminal session.
//!
//! ```
//! use uncurses::ansi::glyph::GlyphPayload;
//! use uncurses_glyph::GlyphMap;
//!
//! let mut glyphs = GlyphMap::new();
//! let check = glyphs.insert(GlyphPayload::Vg {
//!     view_box: [0.0, 0.0, 24.0, 24.0],
//!     layers: "stroke=2.5,fg:M5 12.5L10 17.5L19 6.5",
//! })?;
//! assert_eq!(check, '\u{100000}');
//!
//! let mut out = Vec::new();
//! glyphs.register_all(&mut out)?;
//! assert!(out.starts_with(b"\x1b_25a1;r;cp=100000;fmt=vg;"));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::collections::BTreeMap;
use std::collections::btree_map;
use std::fmt;
use std::io::{self, Write};

use uncurses::ansi::glyph::{GLYPH_BLOCK, GlyphPayload, GlyphRegistration, write_glyph_register};

pub mod vg;

#[cfg(feature = "svg")]
pub mod svg;

/// An insert that the map cannot complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlyphMapError {
    /// The codepoint is outside [`GLYPH_BLOCK`].
    OutOfRange(char),
    /// Every codepoint in [`GLYPH_BLOCK`] has a registration.
    Full,
}

impl fmt::Display for GlyphMapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfRange(cp) => write!(
                f,
                "U+{:04X} is outside the glyph registration block",
                u32::from(*cp)
            ),
            Self::Full => f.write_str("the glyph registration block is full"),
        }
    }
}

impl std::error::Error for GlyphMapError {}

/// Glyph registrations keyed by codepoint, in ascending order.
///
/// Payload data is borrowed, so keep it alive while the map holds it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GlyphMap<'a> {
    glyphs: BTreeMap<char, GlyphRegistration<'a>>,
}

impl<'a> GlyphMap<'a> {
    /// Create an empty map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert `payload` at the lowest free codepoint, and return that
    /// codepoint.
    pub fn insert(&mut self, payload: GlyphPayload<'a>) -> Result<char, GlyphMapError> {
        let codepoint = GLYPH_BLOCK
            .clone()
            .find(|cp| !self.glyphs.contains_key(cp))
            .ok_or(GlyphMapError::Full)?;
        self.glyphs
            .insert(codepoint, GlyphRegistration::new(codepoint, payload));
        Ok(codepoint)
    }

    /// Insert `registration` at its codepoint, replace any registration
    /// there, and return the codepoint.
    ///
    /// Read [`get`](Self::get) before insertion to inspect the previous
    /// registration. After the terminal accepts a replacement, invalidate
    /// the screen so unchanged cells print again.
    pub fn insert_at(
        &mut self,
        registration: GlyphRegistration<'a>,
    ) -> Result<char, GlyphMapError> {
        let codepoint = registration.codepoint;
        if !GLYPH_BLOCK.contains(&codepoint) {
            return Err(GlyphMapError::OutOfRange(codepoint));
        }
        self.glyphs.insert(codepoint, registration);
        Ok(codepoint)
    }

    /// The registration at `codepoint`.
    pub fn get(&self, codepoint: char) -> Option<&GlyphRegistration<'a>> {
        self.glyphs.get(&codepoint)
    }

    /// Remove and return the registration at `codepoint`.
    ///
    /// Use [`write_glyph_clear`](uncurses::ansi::glyph::write_glyph_clear)
    /// to clear it in the terminal as well.
    pub fn remove(&mut self, codepoint: char) -> Option<GlyphRegistration<'a>> {
        self.glyphs.remove(&codepoint)
    }

    /// The registrations, in ascending codepoint order.
    pub fn iter(&self) -> Iter<'_, 'a> {
        Iter(self.glyphs.values())
    }

    /// The number of registrations.
    pub fn len(&self) -> usize {
        self.glyphs.len()
    }

    /// Whether the map holds no registrations.
    pub fn is_empty(&self) -> bool {
        self.glyphs.is_empty()
    }

    /// Write every registration with [`write_glyph_register`], in ascending
    /// codepoint order.
    ///
    /// Check each payload's format against the support reply before this call.
    /// The application reads registration replies and draws only accepted
    /// codepoints. A successful write means the requests reached the writer.
    pub fn register_all<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        self.iter()
            .try_for_each(|registration| write_glyph_register(writer, registration))
    }
}

impl<'m, 'a> IntoIterator for &'m GlyphMap<'a> {
    type Item = &'m GlyphRegistration<'a>;
    type IntoIter = Iter<'m, 'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// An iterator over the registrations of a [`GlyphMap`].
#[derive(Debug, Clone)]
pub struct Iter<'m, 'a>(btree_map::Values<'m, char, GlyphRegistration<'a>>);

impl<'m, 'a> Iterator for Iter<'m, 'a> {
    type Item = &'m GlyphRegistration<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VG: GlyphPayload<'static> = GlyphPayload::Vg {
        view_box: [0.0, 0.0, 1.0, 1.0],
        layers: "fill=nonzero,fg:M0 0H1V1Z",
    };

    #[test]
    fn insert_returns_the_lowest_free_codepoint() {
        let mut glyphs = GlyphMap::new();
        assert_eq!(glyphs.insert(VG), Ok('\u{100000}'));
        assert_eq!(glyphs.insert(VG), Ok('\u{100001}'));
        assert_eq!(glyphs.insert(VG), Ok('\u{100002}'));
        glyphs.remove('\u{100001}');
        assert_eq!(glyphs.insert(VG), Ok('\u{100001}'));
        assert_eq!(glyphs.get('\u{100001}').unwrap().codepoint, '\u{100001}');

        for _ in glyphs.len()..1024 {
            glyphs.insert(VG).unwrap();
        }
        assert_eq!(glyphs.insert(VG), Err(GlyphMapError::Full));
    }

    #[test]
    fn insert_at_replaces_inside_the_block_and_rejects_outside() {
        let mut glyphs = GlyphMap::new();
        let first = GlyphRegistration::new('\u{1003ff}', VG);
        let second = GlyphRegistration::new('\u{1003ff}', GlyphPayload::Glyf(&[1]));
        assert_eq!(glyphs.insert_at(first), Ok('\u{1003ff}'));
        assert_eq!(glyphs.insert_at(second), Ok('\u{1003ff}'));
        assert_eq!(glyphs.get('\u{1003ff}'), Some(&second));
        assert_eq!(glyphs.len(), 1);

        for cp in ['\u{e0a0}', '\u{fffff}', '\u{100400}'] {
            let outside = GlyphRegistration::new(cp, VG);
            assert_eq!(
                glyphs.insert_at(outside),
                Err(GlyphMapError::OutOfRange(cp))
            );
        }
        assert_eq!(glyphs.len(), 1);
    }

    #[test]
    fn register_all_writes_core_requests_in_codepoint_order() {
        let mut glyphs = GlyphMap::new();
        let wide = GlyphRegistration {
            options: &[("width", "2")],
            ..GlyphRegistration::new('\u{100005}', GlyphPayload::Glyf(&[0xff]))
        };
        glyphs.insert_at(wide).unwrap();
        glyphs.insert(VG).unwrap();

        let mut out = Vec::new();
        glyphs.register_all(&mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\x1b_25a1;r;cp=100000;fmt=vg;vb=0,0,1,1;fill=nonzero,fg:M0 0H1V1Z\x1b\\\
             \x1b_25a1;r;cp=100005;fmt=glyf;width=2;/w==\x1b\\"
        );
    }
}
