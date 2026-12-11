//! Kitty drag and drop messages through OSC 72.
//!
//! [`write_drag_drop`] frames one message. Callers supply metadata and a
//! wire-ready payload, manage registration, and complete or cancel transfers.
//! Unregister before a shell handoff or exit.
//!
//! Binary payloads use standard base64. Callers split encoded payloads to meet
//! the protocol's 4096-byte limit. For a chunked message, use `m=1` until the
//! last chunk (`m=0`).
//! Only the first chunk must contain the full metadata. An empty data response
//! with `m=0` ends a transfer; a nonempty response with `m=0` only ends a message.
//!
//! Replies arrive as [`Event::DragDrop`](crate::event::Event::DragDrop).
//! See the [protocol specification](https://sw.kovidgoyal.net/kitty/dnd-protocol/).

use std::io::{self, Write};

/// Query OSC 72 support without a routing ID.
///
/// Pass this as `extra` to [`Probe::query_capabilities`](crate::probe::Probe::query_capabilities)
/// to follow it with the usual primary device attributes query.
pub const REQUEST_DRAG_DROP: &[u8] = b"\x1b]72;t=q\x1b\\";

/// Write one OSC 72 message without flushing.
///
/// Options are joined with `:`. The payload separator is omitted when the
/// payload is empty. Options and payload are written verbatim: callers must
/// supply escape-safe metadata, encode binary data as base64, and split payloads
/// to meet the protocol's 4096-byte limit.
///
/// This function frames the supplied bytes and propagates output errors.
///
/// ```
/// use uncurses::ansi::drag_drop::write_drag_drop;
///
/// let mut bytes = Vec::new();
/// write_drag_drop(&mut bytes, &["t=m", "o=1"], b"text/plain")?;
/// assert_eq!(bytes, b"\x1b]72;t=m:o=1;text/plain\x1b\\");
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn write_drag_drop<W: Write>(w: &mut W, options: &[&str], payload: &[u8]) -> io::Result<()> {
    w.write_all(b"\x1b]72;")?;
    for (index, option) in options.iter().enumerate() {
        if index != 0 {
            w.write_all(b":")?;
        }
        w.write_all(option.as_bytes())?;
    }
    if !payload.is_empty() {
        w.write_all(b";")?;
        w.write_all(payload)?;
    }
    w.write_all(b"\x1b\\")
}

/// Append the bytes written by [`write_drag_drop`] to `buf`.
#[inline]
pub fn push_drag_drop(buf: &mut Vec<u8>, options: &[&str], payload: &[u8]) {
    write_drag_drop(buf, options, payload).expect("writing to a Vec cannot fail");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_and_raw_chunks() {
        let mut bytes = Vec::new();
        write_drag_drop(&mut bytes, &["t=q"], b"").unwrap();
        assert_eq!(bytes, REQUEST_DRAG_DROP);
        bytes.clear();
        write_drag_drop(&mut bytes, &["t=r", "x=1", "m=1"], b"YW").unwrap();
        write_drag_drop(&mut bytes, &["m=0"], b"Jj").unwrap();
        write_drag_drop(&mut bytes, &["t=r", "x=1"], b"").unwrap();
        assert_eq!(
            bytes,
            b"\x1b]72;t=r:x=1:m=1;YW\x1b\\\x1b]72;m=0;Jj\x1b\\\x1b]72;t=r:x=1\x1b\\"
        );
    }

    #[test]
    fn verbatim_payload_and_output_errors() {
        let mut bytes = Vec::new();
        let payload = [b'A'; 4097];
        write_drag_drop(&mut bytes, &["t=p", "x=0"], &payload).unwrap();
        assert_eq!(
            bytes,
            [b"\x1b]72;t=p:x=0;".as_slice(), &payload, b"\x1b\\"].concat()
        );
        assert_eq!(
            write_drag_drop(&mut [].as_mut_slice(), &["t=q"], b"")
                .unwrap_err()
                .kind(),
            io::ErrorKind::WriteZero
        );
    }
}
