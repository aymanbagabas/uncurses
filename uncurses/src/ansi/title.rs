//! Window title and icon-name OSC sequences.
//!
//! ## Category
//!
//! OSC 0, OSC 1, and OSC 2 update the terminal window title and/or icon name.
//!
//! ## OSC framing
//!
//! Writers use the 7-bit OSC introducer and `ST` terminator (`ESC \\`):
//! `ESC ] <code> ; <text> ESC \\`.
//!
//! ## Mode interaction
//!
//! Title controls are not gated by an ANSI/DEC mode. The payload is emitted
//! verbatim, so callers should avoid embedding string terminators in the text.

use std::io::{self, Write};

/// Set the window title and icon name with `ESC ] 0 ; <title> ESC \`.
///
/// OSC 0 sets both the icon name and the window title. `title` is emitted
/// verbatim and the sequence uses `ST` (`ESC \`) termination.
pub fn write_window_title_and_icon<W: Write>(w: &mut W, title: &str) -> io::Result<()> {
    write!(w, "\x1b]0;{title}\x1b\\")
}

/// Push the bytes of [`write_window_title_and_icon`] onto the end of `buf`.
pub fn push_window_title_and_icon(buf: &mut Vec<u8>, title: &str) {
    push_title(buf, b'0', title);
}

/// Set the icon name with `ESC ] 1 ; <name> ESC \`.
///
/// `name` is emitted verbatim and the sequence uses `ST` (`ESC \`) termination.
pub fn write_icon_name<W: Write>(w: &mut W, name: &str) -> io::Result<()> {
    write!(w, "\x1b]1;{name}\x1b\\")
}

/// Push the bytes of [`write_icon_name`] onto the end of `buf`.
pub fn push_icon_name(buf: &mut Vec<u8>, title: &str) {
    push_title(buf, b'1', title);
}

/// Set window title (OSC 2).
pub fn write_window_title<W: Write>(w: &mut W, title: &str) -> io::Result<()> {
    write!(w, "\x1b]2;{title}\x1b\\")
}

/// Push the bytes of [`write_window_title`] onto the end of `buf`.
pub fn push_window_title(buf: &mut Vec<u8>, title: &str) {
    push_title(buf, b'2', title);
}

fn push_title(buf: &mut Vec<u8>, code: u8, title: &str) {
    buf.extend_from_slice(b"\x1b]");
    buf.push(code);
    buf.push(b';');
    buf.extend_from_slice(title.as_bytes());
    buf.extend_from_slice(b"\x1b\\");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_matches_write() {
        type Write1 = fn(&mut Vec<u8>, &str) -> io::Result<()>;
        type Push1 = fn(&mut Vec<u8>, &str);
        let pairs: [(Write1, Push1); 3] = [
            (write_window_title_and_icon, push_window_title_and_icon),
            (write_icon_name, push_icon_name),
            (write_window_title, push_window_title),
        ];
        for (write, push) in pairs {
            let (mut want, mut got) = (Vec::new(), Vec::new());
            write(&mut want, "uncurses").unwrap();
            push(&mut got, "uncurses");
            assert_eq!(got, want);
        }
    }
}
