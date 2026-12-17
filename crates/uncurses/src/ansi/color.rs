//! Default foreground, background, cursor, and indexed palette colors.
//!
//! ## Category
//!
//! This module emits OSC color-control sequences: OSC 10/11/12 for the default
//! text and cursor colors, OSC 4 for indexed palette entries, and OSC 104/110
//! through 112 for resets.
//!
//! ## OSC framing
//!
//! All writers and byte constants in this module use the 7-bit OSC introducer
//! and BEL terminator:
//!
//! ```text
//! ESC ]  10 ; rgb:ffff/0000/8080  BEL
//! ──┬──  ┬─   ─────────┬─────────  ─┬─
//!  OSC  code        payload       terminator
//! ```
//!
//! The `color` payload is passed through unchanged. Use [`xparse_rgb`] when a
//! caller needs the `rgb:RRRR/GGGG/BBBB` form accepted by these controls.
//!
//! ## Mode interaction
//!
//! These sequences do not require a DEC or ANSI mode to be enabled. Requests
//! cause compatible terminals to report colors asynchronously as OSC replies.

use std::io::{self, Write};

use super::seq::push_u16;

/// Set the default text foreground color with `ESC ] 10 ; <color> BEL`.
///
/// The `color` string is emitted verbatim. Use values accepted by the terminal, such as `#rrggbb` or [`xparse_rgb`] output. This changes the default color, not the current SGR foreground attribute.
pub fn write_set_foreground_color<W: Write>(w: &mut W, color: &str) -> io::Result<()> {
    write!(w, "\x1b]10;{color}\x07")
}

/// Push the bytes of [`write_set_foreground_color`] onto the end of `buf`.
pub fn push_set_foreground_color(buf: &mut Vec<u8>, color: &str) {
    push_osc_color(buf, b"10", color);
}

/// Set the default text background color with `ESC ] 11 ; <color> BEL`.
///
/// The `color` payload is emitted verbatim and typically uses an XParseColor-compatible color string. This changes the terminal default background rather than emitting SGR.
pub fn write_set_background_color<W: Write>(w: &mut W, color: &str) -> io::Result<()> {
    write!(w, "\x1b]11;{color}\x07")
}

/// Push the bytes of [`write_set_background_color`] onto the end of `buf`.
pub fn push_set_background_color(buf: &mut Vec<u8>, color: &str) {
    push_osc_color(buf, b"11", color);
}

/// Set the cursor color with `ESC ] 12 ; <color> BEL`.
///
/// The `color` payload is emitted verbatim. Use this when the cursor color should differ from the terminal theme default.
pub fn write_set_cursor_color<W: Write>(w: &mut W, color: &str) -> io::Result<()> {
    write!(w, "\x1b]12;{color}\x07")
}

/// Push the bytes of [`write_set_cursor_color`] onto the end of `buf`.
pub fn push_set_cursor_color(buf: &mut Vec<u8>, color: &str) {
    push_osc_color(buf, b"12", color);
}

/// Set one indexed palette entry with `ESC ] 4 ; <index> ; <color> BEL`.
///
/// `index` is written as a decimal palette index and `color` is emitted verbatim. Use [`xparse_rgb`] to build an `rgb:RRRR/GGGG/BBBB` payload from 8-bit channels.
pub fn write_set_palette_color<W: Write>(w: &mut W, index: u8, color: &str) -> io::Result<()> {
    write!(w, "\x1b]4;{index};{color}\x07")
}

/// Push the bytes of [`write_set_palette_color`] onto the end of `buf`.
pub fn push_set_palette_color(buf: &mut Vec<u8>, index: u8, color: &str) {
    buf.extend_from_slice(b"\x1b]4;");
    push_u16(buf, index.into());
    buf.push(b';');
    buf.extend_from_slice(color.as_bytes());
    buf.push(0x07);
}

/// Set several indexed palette entries with one `ESC ] 4 ; <index> ; <color> ; … BEL` sequence.
///
/// Each pair is written in order, so a later entry for the same index wins. An empty slice writes nothing.
/// Each `color` is emitted verbatim; use [`xparse_rgb`] to build an `rgb:RRRR/GGGG/BBBB` payload.
pub fn write_set_palette_colors<W: Write, S: AsRef<str>>(
    w: &mut W,
    colors: &[(u8, S)],
) -> io::Result<()> {
    let mut buf = Vec::new();
    push_set_palette_colors(&mut buf, colors);
    w.write_all(&buf)
}

/// Push the bytes of [`write_set_palette_colors`] onto the end of `buf`.
pub fn push_set_palette_colors<S: AsRef<str>>(buf: &mut Vec<u8>, colors: &[(u8, S)]) {
    push_palette_pairs(
        buf,
        colors.iter().map(|(index, color)| (*index, color.as_ref())),
    );
}

fn push_palette_pairs<'a>(buf: &mut Vec<u8>, pairs: impl ExactSizeIterator<Item = (u8, &'a str)>) {
    if pairs.len() == 0 {
        return;
    }
    buf.extend_from_slice(b"\x1b]4");
    for (index, color) in pairs {
        buf.push(b';');
        push_u16(buf, index.into());
        buf.push(b';');
        buf.extend_from_slice(color.as_bytes());
    }
    buf.push(0x07);
}

/// Request the default foreground color: exact bytes `ESC ] 10 ; ? BEL` (`b"\x1b]10;?\x07"`).
///
/// A compatible terminal replies asynchronously with an OSC 10 color report.
pub const REQUEST_FOREGROUND_COLOR: &[u8] = b"\x1b]10;?\x07";

/// Request the default background color: exact bytes `ESC ] 11 ; ? BEL` (`b"\x1b]11;?\x07"`).
///
/// A compatible terminal replies asynchronously with an OSC 11 color report.
pub const REQUEST_BACKGROUND_COLOR: &[u8] = b"\x1b]11;?\x07";

/// Request the cursor color: exact bytes `ESC ] 12 ; ? BEL` (`b"\x1b]12;?\x07"`).
///
/// A compatible terminal replies asynchronously with an OSC 12 color report.
pub const REQUEST_CURSOR_COLOR: &[u8] = b"\x1b]12;?\x07";

/// Request one indexed palette entry with `ESC ] 4 ; <index> ; ? BEL`.
///
/// The terminal reply, when supported, uses OSC 4 with the same index and a color payload such as `rgb:RRRR/GGGG/BBBB`.
pub fn write_request_palette_color<W: Write>(w: &mut W, index: u8) -> io::Result<()> {
    write!(w, "\x1b]4;{index};?\x07")
}

/// Push the bytes of [`write_request_palette_color`] onto the end of `buf`.
pub fn push_request_palette_color(buf: &mut Vec<u8>, index: u8) {
    push_set_palette_color(buf, index, "?");
}

pub(crate) fn write_request_palette_colors<W: Write>(w: &mut W, indices: &[u8]) -> io::Result<()> {
    let mut buf = Vec::new();
    for batch in indices.chunks(8) {
        buf.clear();
        push_palette_pairs(&mut buf, batch.iter().map(|&index| (index, "?")));
        w.write_all(&buf)?;
    }
    Ok(())
}

/// Reset one indexed palette entry with `ESC ] 104 ; <index> BEL`.
///
/// `index` is written as a decimal palette index and the terminal restores that entry to its configured default.
pub fn write_reset_palette_color<W: Write>(w: &mut W, index: u8) -> io::Result<()> {
    write!(w, "\x1b]104;{index}\x07")
}

/// Push the bytes of [`write_reset_palette_color`] onto the end of `buf`.
pub fn push_reset_palette_color(buf: &mut Vec<u8>, index: u8) {
    buf.extend_from_slice(b"\x1b]104;");
    push_u16(buf, index.into());
    buf.push(0x07);
}

fn push_osc_color(buf: &mut Vec<u8>, code: &[u8], color: &str) {
    buf.extend_from_slice(b"\x1b]");
    buf.extend_from_slice(code);
    buf.push(b';');
    buf.extend_from_slice(color.as_bytes());
    buf.push(0x07);
}

/// Reset all indexed palette colors: exact bytes `ESC ] 104 BEL` (`b"\x1b]104\x07"`).
pub const RESET_PALETTE_COLORS: &[u8] = b"\x1b]104\x07";

/// Reset the default foreground color: exact bytes `ESC ] 110 BEL` (`b"\x1b]110\x07"`).
pub const RESET_FOREGROUND_COLOR: &[u8] = b"\x1b]110\x07";

/// Reset the default background color: exact bytes `ESC ] 111 BEL` (`b"\x1b]111\x07"`).
pub const RESET_BACKGROUND_COLOR: &[u8] = b"\x1b]111\x07";

/// Reset the cursor color: exact bytes `ESC ] 112 BEL` (`b"\x1b]112\x07"`).
pub const RESET_CURSOR_COLOR: &[u8] = b"\x1b]112\x07";

/// Format 8-bit RGB channels as an XParseColor `rgb:RRRR/GGGG/BBBB` string.
///
/// Each channel is duplicated into 16-bit form (`0x80` becomes `8080`). The returned string is suitable for the color payloads accepted by this module.
pub fn xparse_rgb(r: u8, g: u8, b: u8) -> String {
    // Match the 16-bit channel convention (low byte == high byte).
    let r = (r as u16) << 8 | r as u16;
    let g = (g as u16) << 8 | g as u16;
    let b = (b as u16) << 8 | b as u16;
    format!("rgb:{r:04x}/{g:04x}/{b:04x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_set_fg() {
        let mut buf = Vec::new();
        write_set_foreground_color(&mut buf, "#ffffff").unwrap();
        assert_eq!(buf, b"\x1b]10;#ffffff\x07");
    }

    #[test]
    fn test_xparse_rgb() {
        assert_eq!(xparse_rgb(0xff, 0x00, 0x80), "rgb:ffff/0000/8080");
    }

    #[test]
    fn test_set_palette_color() {
        let mut buf = Vec::new();
        write_set_palette_color(&mut buf, 1, "rgb:ffff/0000/8080").unwrap();
        assert_eq!(buf, b"\x1b]4;1;rgb:ffff/0000/8080\x07");
    }

    #[test]
    fn test_set_palette_colors_uses_one_sequence() {
        let mut buf = Vec::new();
        write_set_palette_colors(&mut buf, &[(1, "#102030"), (255, "rgb:ff/00/80")]).unwrap();
        assert_eq!(buf, b"\x1b]4;1;#102030;255;rgb:ff/00/80\x07");

        buf.clear();
        write_set_palette_colors::<_, &str>(&mut buf, &[]).unwrap();
        assert!(buf.is_empty());
    }

    #[test]
    fn test_request_palette_color() {
        let mut buf = Vec::new();
        write_request_palette_color(&mut buf, 5).unwrap();
        assert_eq!(buf, b"\x1b]4;5;?\x07");
    }

    #[test]
    fn test_reset_palette_color_one() {
        let mut buf = Vec::new();
        write_reset_palette_color(&mut buf, 5).unwrap();
        assert_eq!(buf, b"\x1b]104;5\x07");
    }

    #[test]
    fn test_reset_palette_color_all() {
        assert_eq!(RESET_PALETTE_COLORS, b"\x1b]104\x07");
    }

    #[test]
    fn push_matches_write() {
        type Write1 = fn(&mut Vec<u8>, &str) -> io::Result<()>;
        type Push1 = fn(&mut Vec<u8>, &str);
        let defaults: [(Write1, Push1); 3] = [
            (write_set_foreground_color, push_set_foreground_color),
            (write_set_background_color, push_set_background_color),
            (write_set_cursor_color, push_set_cursor_color),
        ];
        for (write, push) in defaults {
            let (mut want, mut got) = (Vec::new(), Vec::new());
            write(&mut want, "rgb:ffff/0000/8080").unwrap();
            push(&mut got, "rgb:ffff/0000/8080");
            assert_eq!(got, want);
        }
        for index in [0, 9, 10, 255] {
            let (mut want, mut got) = (Vec::new(), Vec::new());
            write_set_palette_color(&mut want, index, "#102030").unwrap();
            write_request_palette_color(&mut want, index).unwrap();
            write_reset_palette_color(&mut want, index).unwrap();
            push_set_palette_color(&mut got, index, "#102030");
            push_request_palette_color(&mut got, index);
            push_reset_palette_color(&mut got, index);
            assert_eq!(got, want, "index {index}");
        }
    }
}
