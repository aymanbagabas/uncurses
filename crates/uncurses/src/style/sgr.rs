//! SGR (Select Graphic Rendition) sequence generation for styles.
//!
//! A style is rendered as a single `CSI … m` sequence with all parameters
//! joined by `;`. Foreground and background extended colors use the common
//! semicolon forms (`38;5;n`, `48;2;r;g;b`). Underline style and underline
//! color use colon subparameters (`4:2`, `58:2::r:g:b`) where required.
//!
//! ```text
//! ESC [ attr ; underline ; fg ; bg ; underline-color   m
//! └─┬─┘ └──────────────── parameters ───────────────┘ └┬┘
//!  CSI                                                 final
//! ```

use std::io::{self, Write};

use super::Style;
use super::rendition::{Change, Rendition};
use crate::ansi::emit::{self, Emit, Writer, byte_digits, decimal_len};
use crate::ansi::sequence::{array, spell};

/// SGR reset sequence (`ESC [ m`).
///
/// This clears SGR attributes and colors. It does not close OSC 8 hyperlinks.
pub(crate) const RESET: &[u8] = spell!(CSI m);

/// The most bytes one SGR sequence for a style or a transition takes.
///
/// The widest transition clears intensity and blink and re-sets both halves
/// (`22;1;2;25;5;6;`, 18), changes four more attributes (12), sets a styled
/// underline (`4:2;`, 4), two true colors (`38;2;255;255;255;`, 17 each), and
/// an underline color (`58:2::255:255:255;`, 18), behind the introducer.
pub(crate) const SGR_LEN: usize = 2 + 18 + 12 + 4 + 17 + 17 + 18;

/// The parameters of a selecting sequence, each followed by its separator:
/// [`Params`] writes them, and [`Price`] counts their bytes. A sequence says
/// once what its parameters are, so what it is priced at and what it writes
/// cannot part.
pub(crate) trait Parameters {
    /// Text of at most eight bytes, separator included, as a little-endian
    /// word and its length.
    fn word(&mut self, word: u64, len: usize);

    /// A number below 256 and the byte after it.
    fn number(&mut self, n: u8, then: u8);

    /// The three channels of a color.
    fn channels(&mut self, rgb: [u8; 3], then: u8);

    /// A parameter a sequence may leave to its default.
    fn param(&mut self, n: Option<u32>);

    /// Text known in advance.
    #[inline(always)]
    fn text<const N: usize>(&mut self, text: &[u8; N]) {
        const { assert!(N <= 8) };
        self.word(u64::from_le_bytes(array(text)), N);
    }

    /// One numeric parameter.
    #[inline(always)]
    fn code(&mut self, n: u8) {
        self.number(n, b';');
    }
}

/// Parameters going out: `CSI`, the parameters, and the end.
///
/// Every parameter goes out followed by its separator, so each is one store
/// with no test for whether one is due. [`close`](Self::close) puts the end
/// over the last one.
pub(crate) struct Params<'w, 'a>(&'w mut Writer<'a>);

impl<'w, 'a> Params<'w, 'a> {
    /// Write the sequence that `params` gives the parameters of. Without
    /// any, nothing is written.
    #[inline(always)]
    pub(crate) fn write<const END: usize>(
        w: &'w mut Writer<'a>,
        end: [u8; END],
        params: impl FnOnce(&mut Self),
    ) {
        const CSI: &[u8; 2] = &array(spell!(CSI));
        let start = w.written();
        w.array(*CSI);
        let mut out = Self(w);
        params(&mut out);
        let last = out.0.written();
        if last == start + CSI.len() {
            out.0.rewind(start);
        } else {
            out.0.rewind(last - 1);
            out.0.array(end);
        }
    }
}

impl Parameters for Params<'_, '_> {
    #[inline(always)]
    fn word(&mut self, word: u64, len: usize) {
        self.0.word(word, len);
    }
    #[inline(always)]
    fn number(&mut self, n: u8, then: u8) {
        self.0.decimal_u8_then(n, then);
    }
    #[inline(always)]
    fn channels(&mut self, [r, g, b]: [u8; 3], then: u8) {
        self.0.rgb_then(r, g, b, then);
    }
    #[inline(always)]
    fn param(&mut self, n: Option<u32>) {
        match n {
            Some(n) => self.0.decimal_then(n, b';'),
            None => self.0.byte(b';'),
        }
    }
}

/// The bytes parameters take, separators included.
pub(crate) struct Price(usize);

impl Price {
    /// The bytes of the parameters `params` gives.
    #[inline(always)]
    pub(crate) fn of(params: impl FnOnce(&mut Self)) -> usize {
        let mut price = Self(0);
        params(&mut price);
        price.0
    }
}

impl Parameters for Price {
    #[inline(always)]
    fn word(&mut self, _word: u64, len: usize) {
        self.0 += len;
    }
    #[inline(always)]
    fn number(&mut self, n: u8, _then: u8) {
        self.0 += byte_digits(n).1 + 1;
    }
    #[inline(always)]
    fn channels(&mut self, rgb: [u8; 3], then: u8) {
        for channel in rgb {
            self.number(channel, then);
        }
    }
    #[inline(always)]
    fn param(&mut self, n: Option<u32>) {
        self.0 += n.map_or(0, decimal_len) + 1;
    }
}

/// A style writes its SGR opener: one `CSI ... m` with every attribute, the
/// underline shape, and the colors it sets, or nothing when it sets none.
///
/// ```rust
/// use uncurses::ansi::emit::to_vec;
/// use uncurses::color::Color;
/// use uncurses::style::Style;
///
/// let style = Style::default().bold().fg(Color::Rgb(10, 20, 30));
/// assert_eq!(to_vec(&style), b"\x1b[1;38;2;10;20;30m");
/// ```
// SAFETY: a change of rendition, within its own bound.
unsafe impl Emit for Style {
    #[inline(always)]
    fn max_len(&self) -> usize {
        SGR_LEN
    }

    #[inline]
    fn emit(&self, w: &mut Writer<'_>) {
        let to = Rendition::of(self);
        Change::between(Rendition::DEFAULT, to).emit(w);
    }
}

/// Write a style as one SGR `CSI … m` sequence.
///
/// All present attributes, underline shape, foreground color, background color,
/// and underline color are joined into a single parameter list. If the style
/// has no SGR-relevant state, this writes nothing at all. Hyperlinks are not
/// emitted here; the [`Display`](std::fmt::Display) implementation for
/// [`Style`](super::Style) handles OSC 8 wrapping around this sequence.
///
/// Returns any I/O error from `w` and does not panic.
pub(crate) fn write_style<W: Write>(w: &mut W, style: &Style) -> io::Result<()> {
    emit::write_to(w, style)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::Color;
    use crate::style::UnderlineStyle;

    #[test]
    fn a_style_opens_with_one_sequence() {
        let new = Style::default;
        for (style, opener) in [
            (new(), ""),
            (new().bold(), "\x1b[1m"),
            (
                new().bold().italic().fg(Color::Red).bg(Color::Indexed(42)),
                "\x1b[1;3;31;48;5;42m",
            ),
            (
                new()
                    .underline_style(UnderlineStyle::Curly)
                    .fg(Color::Rgb(10, 20, 30)),
                "\x1b[4:3;38;2;10;20;30m",
            ),
        ] {
            assert_eq!(style.to_string(), opener);
        }
    }
}
