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

use super::{Style, UnderlineStyle};
use crate::ansi::emit::{self, Emit, Writer};
use crate::color::Color;

/// SGR reset sequence (`ESC [ m`).
///
/// This clears SGR attributes and colors. It does not close OSC 8 hyperlinks.
pub(crate) const RESET: &[u8] = b"\x1b[m";

/// The most bytes one SGR sequence for a style or a transition takes.
///
/// The widest transition clears intensity and blink and re-sets both halves
/// (`22;1;2;25;5;6;`, 18), changes four more attributes (12), sets a styled
/// underline (`4:2;`, 4), two true colors (`38;2;255;255;255;`, 17 each), and
/// an underline color (`58:2::255:255:255;`, 18), behind the introducer.
pub(crate) const SGR_LEN: usize = 2 + 18 + 12 + 4 + 17 + 17 + 18;

/// The SGR code that sets each attribute, indexed by its [`AttrFlags`](super::AttrFlags) bit.
const SET_CODES: [u8; 8] = [1, 2, 3, 5, 6, 7, 8, 9];

/// The SGR code that clears each attribute, indexed by its
/// [`AttrFlags`](super::AttrFlags) bit. Bold and faint share `22`, and the two blinks share `25`.
const CLEAR_CODES: [u8; 8] = [22, 22, 23, 25, 25, 27, 28, 29];

/// The attributes `SET_CODES` and `CLEAR_CODES` cover.
pub(crate) const KNOWN: u16 = 0xFF;

/// The underline parameter of each [`UnderlineStyle`], with its `;`, as a
/// little-endian word and its length. `None` is never written this way.
const UNDERLINE: [(u32, usize); 6] = [
    (0, 0),
    (u32::from_le_bytes(*b"4;\0\0"), 2),
    (u32::from_le_bytes(*b"4:2;"), 4),
    (u32::from_le_bytes(*b"4:3;"), 4),
    (u32::from_le_bytes(*b"4:4;"), 4),
    (u32::from_le_bytes(*b"4:5;"), 4),
];

/// A `CSI ... m` sequence under construction.
///
/// Every parameter goes out followed by `;`, so each is one store with no
/// test for whether a separator is due. [`close`](Self::close) turns the last
/// `;` into the final `m`, or removes the introducer when no parameter
/// followed it.
pub(crate) struct Params<'w, 'a> {
    w: &'w mut Writer<'a>,
    start: usize,
}

impl<'w, 'a> Params<'w, 'a> {
    #[inline(always)]
    pub(crate) fn open(w: &'w mut Writer<'a>) -> Self {
        let start = w.written();
        w.array(*b"\x1b[");
        Self { w, start }
    }

    /// One numeric parameter.
    #[inline(always)]
    pub(crate) fn code(&mut self, n: u8) {
        self.w.decimal_u8_then(n, b';');
    }

    /// The parameter that resets every attribute, left empty: its default
    /// is `0`.
    #[inline(always)]
    pub(crate) fn reset(&mut self) {
        self.w.byte(b';');
    }

    /// The parameters that set every attribute in `attrs`, in bit order.
    #[inline(always)]
    pub(crate) fn set_attrs(&mut self, attrs: u16) {
        for_each_bit(attrs, |bit| self.code(SET_CODES[bit]));
    }

    /// The parameters that clear every attribute in `attrs`, in bit order.
    /// Shared codes must be filtered out by the caller.
    #[inline(always)]
    pub(crate) fn clear_attrs(&mut self, attrs: u16) {
        for_each_bit(attrs, |bit| self.code(CLEAR_CODES[bit]));
    }

    /// The parameter that sets an underline shape; nothing for `None`.
    #[inline(always)]
    pub(crate) fn underline(&mut self, ul: UnderlineStyle) {
        let (word, len) = UNDERLINE[ul as usize];
        self.w.word(u64::from(word), len);
    }

    /// The parameters of a foreground (`base` 30) or background (`base` 40)
    /// color.
    #[inline(always)]
    pub(crate) fn color(&mut self, color: Color, base: u8) {
        if let Some(i) = color.named_index() {
            // 30..=37 and 90..=97, or 40..=47 and 100..=107.
            self.code(if i < 8 { base + i } else { base + 52 + i });
            return;
        }
        let tens = b'0' + base / 10;
        match color {
            Color::Indexed(n) => {
                self.w.array([tens, b'8', b';', b'5', b';']);
                self.code(n);
            }
            Color::Rgb(r, g, b) => {
                self.w.array([tens, b'8', b';', b'2', b';']);
                self.w.rgb_then(r, g, b, b';');
            }
            _ => unreachable!("named colors return above"),
        }
    }

    /// The colon-form parameter of an underline color.
    ///
    /// Terminals that do not know `58` skip the whole `58:...` token. The
    /// semicolon form would let them read `5` or `2` as attributes of their
    /// own (slow blink, faint).
    #[inline(always)]
    pub(crate) fn underline_color(&mut self, color: Color) {
        match color {
            Color::Rgb(r, g, b) => {
                self.w.array(*b"58:2::");
                self.w.decimal_u8_then(r, b':');
                self.w.decimal_u8_then(g, b':');
                self.code(b);
            }
            Color::Indexed(n) => {
                self.w.array(*b"58:5:");
                self.code(n);
            }
            named => {
                self.w.array(*b"58:5:");
                self.code(named.named_index().unwrap_or(0));
            }
        }
    }

    /// The writer, for parameters written straight into it, each followed
    /// by `;`.
    #[inline(always)]
    pub(crate) fn writer(&mut self) -> &mut Writer<'a> {
        self.w
    }

    /// Finish the sequence.
    #[inline(always)]
    pub(crate) fn close(self) {
        let end = self.w.written();
        if end == self.start + 2 {
            self.w.rewind(self.start);
        } else {
            self.w.rewind(end - 1);
            self.w.byte(b'm');
        }
    }
}

/// Call `f` with the index of every set bit of `bits`, lowest first.
#[inline(always)]
fn for_each_bit(mut bits: u16, mut f: impl FnMut(usize)) {
    while bits != 0 {
        f(bits.trailing_zeros() as usize);
        bits &= bits - 1;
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
// SAFETY: `Params` writes at most `SGR_LEN` bytes for one style.
unsafe impl Emit for Style {
    #[inline(always)]
    fn max_len(&self) -> usize {
        SGR_LEN
    }

    #[inline]
    fn emit(&self, w: &mut Writer<'_>) {
        let mut p = Params::open(w);
        style_params(&mut p, self);
        p.close();
    }
}

/// The parameters that set every field of `style`.
#[inline(always)]
fn style_params(p: &mut Params<'_, '_>, style: &Style) {
    p.set_attrs(style.attrs.bits() & KNOWN);
    p.underline(style.underline);
    if let Some(fg) = style.fg {
        p.color(fg, 30);
    }
    if let Some(bg) = style.bg {
        p.color(bg, 40);
    }
    if let Some(ul) = style.underline_color {
        p.underline_color(ul);
    }
}

/// A reset of every attribute and then `style`, in one SGR: `CSI ; … m`,
/// or `CSI m` for a style with nothing to set.
pub(crate) struct ResetTo<'a>(pub &'a Style);

// SAFETY: the reset's separator and one style's parameters: at most one
// byte more than `SGR_LEN`.
unsafe impl Emit for ResetTo<'_> {
    #[inline(always)]
    fn max_len(&self) -> usize {
        SGR_LEN + 1
    }

    #[inline]
    fn emit(&self, w: &mut Writer<'_>) {
        let mut p = Params::open(w);
        p.reset();
        style_params(&mut p, self.0);
        p.close();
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

    #[test]
    fn a_reset_and_a_style_go_out_as_one_sequence() {
        use crate::ansi::emit::to_vec;
        assert_eq!(
            to_vec(&ResetTo(&Style::default().fg(Color::Red))),
            b"\x1b[;31m"
        );
        assert_eq!(to_vec(&ResetTo(&Style::default())), b"\x1b[m");
    }

    #[test]
    fn test_write_empty_style_emits_nothing() {
        let mut buf = Vec::new();
        write_style(&mut buf, &Style::default()).unwrap();
        assert!(buf.is_empty());
    }

    #[test]
    fn test_write_bold() {
        let mut buf = Vec::new();
        write_style(&mut buf, &Style::default().bold()).unwrap();
        assert_eq!(buf, b"\x1b[1m");
    }

    #[test]
    fn test_write_combined_single_csi() {
        let mut buf = Vec::new();
        let s = Style::default()
            .bold()
            .italic()
            .fg(Color::Red)
            .bg(Color::Indexed(42));
        write_style(&mut buf, &s).unwrap();
        // single CSI ... m with all params joined by ;
        assert_eq!(buf, b"\x1b[1;3;31;48;5;42m");
    }

    #[test]
    fn test_write_with_curly_underline_and_rgb_fg() {
        let mut buf = Vec::new();
        let s = Style::default()
            .underline_style(UnderlineStyle::Curly)
            .fg(Color::Rgb(10, 20, 30));
        write_style(&mut buf, &s).unwrap();
        assert_eq!(buf, b"\x1b[4:3;38;2;10;20;30m");
    }
}
