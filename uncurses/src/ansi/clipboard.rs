//! Clipboard and selection access through OSC 52.
//!
//! ## Category
//!
//! OSC 52 sets, requests, or clears named clipboards/selections. This module
//! provides the common system clipboard (`c`) and primary selection (`p`) selector
//! bytes plus writers for each operation.
//!
//! ## OSC framing
//!
//! The emitted sequences use 7-bit OSC with BEL termination:
//!
//! ```text
//! ESC ] 52 ; c ; aGk= BEL
//! ──┬── ┬─   ┬   ─┬─  ─┬─
//!  OSC code  Pc  base64 terminator
//! ```
//!
//! Clipboard data is base64-encoded by [`write_set_clipboard`]. Request and
//! clear operations use `?` or an empty payload in the same field.
//!
//! ## Mode interaction
//!
//! OSC 52 is not gated by an ANSI/DEC mode. Terminals may still reject clipboard
//! access by policy; this module only encodes the request bytes.

use std::io::{self, Write};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

/// OSC 52 selector byte `c` for the system clipboard.
pub const SYSTEM_CLIPBOARD: u8 = b'c';

/// OSC 52 selector byte `p` for the primary selection.
pub const PRIMARY_CLIPBOARD: u8 = b'p';

/// Set a clipboard or selection with `ESC ] 52 ; <pc> ; <base64-data> BEL`.
///
/// `pc` is a selector such as [`SYSTEM_CLIPBOARD`] or [`PRIMARY_CLIPBOARD`]. `data` is base64-encoded by this function before it is emitted.
pub fn write_set_clipboard<W: Write>(w: &mut W, pc: u8, data: &[u8]) -> io::Result<()> {
    let encoded = STANDARD.encode(data);
    write!(w, "\x1b]52;{};{}\x07", pc as char, encoded)
}

/// Push the bytes of [`write_set_clipboard`] onto the end of `buf`.
pub fn push_set_clipboard(buf: &mut Vec<u8>, pc: u8, data: &[u8]) {
    buf.extend_from_slice(b"\x1b]52;");
    push_selector(buf, pc);
    buf.push(b';');
    let start = buf.len();
    buf.resize(start + data.len().div_ceil(3) * 4, 0);
    let written = STANDARD
        .encode_slice(data, &mut buf[start..])
        .expect("the buffer holds padded base64");
    buf.truncate(start + written);
    buf.push(0x07);
}

/// Request clipboard contents with `ESC ] 52 ; <pc> ; ? BEL`.
///
/// `pc` is written as a single selector character. Replies, when allowed by terminal policy, arrive asynchronously as OSC 52 data.
pub fn write_request_clipboard<W: Write>(w: &mut W, pc: u8) -> io::Result<()> {
    write!(w, "\x1b]52;{};?\x07", pc as char)
}

/// Push the bytes of [`write_request_clipboard`] onto the end of `buf`.
pub fn push_request_clipboard(buf: &mut Vec<u8>, pc: u8) {
    buf.extend_from_slice(b"\x1b]52;");
    push_selector(buf, pc);
    buf.extend_from_slice(b";?\x07");
}

/// Push `pc` as a UTF-8 character, like the `write_*` functions do.
fn push_selector(buf: &mut Vec<u8>, pc: u8) {
    let mut bytes = [0; 2];
    buf.extend_from_slice(char::from(pc).encode_utf8(&mut bytes).as_bytes());
}

/// Clear a clipboard or selection with `ESC ] 52 ; <pc> ; BEL`.
///
/// The payload field is intentionally empty; `pc` selects which clipboard or selection to clear.
pub fn write_clear_clipboard<W: Write>(w: &mut W, pc: u8) -> io::Result<()> {
    write!(w, "\x1b]52;{};\x07", pc as char)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_set_clipboard() {
        let mut buf = Vec::new();
        write_set_clipboard(&mut buf, SYSTEM_CLIPBOARD, b"hi").unwrap();
        assert_eq!(buf, b"\x1b]52;c;aGk=\x07");
    }

    #[test]
    fn test_request_clipboard() {
        let mut buf = Vec::new();
        write_request_clipboard(&mut buf, PRIMARY_CLIPBOARD).unwrap();
        assert_eq!(buf, b"\x1b]52;p;?\x07");
    }

    #[test]
    fn push_matches_write() {
        for data in [&b""[..], b"h", b"hi", b"hey", b"hello, world"] {
            let (mut want, mut got) = (Vec::new(), Vec::new());
            write_set_clipboard(&mut want, PRIMARY_CLIPBOARD, data).unwrap();
            push_set_clipboard(&mut got, PRIMARY_CLIPBOARD, data);
            assert_eq!(got, want, "{data:?}");
        }
        for pc in [SYSTEM_CLIPBOARD, 0xe9] {
            let (mut want, mut got) = (Vec::new(), Vec::new());
            write_set_clipboard(&mut want, pc, b"hi").unwrap();
            push_set_clipboard(&mut got, pc, b"hi");
            assert_eq!(got, want, "{pc:#x}");
            let (mut want, mut got) = (Vec::new(), Vec::new());
            write_request_clipboard(&mut want, pc).unwrap();
            push_request_clipboard(&mut got, pc);
            assert_eq!(got, want, "{pc:#x}");
        }
    }
}
