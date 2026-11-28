//! APC (Application Program Command) decoder.
//!
//! ## Purpose
//!
//! APC sequences carry application-defined string payloads. The decoder parses
//! the framing, recognizes Kitty graphics replies, and preserves unrecognized
//! payloads as [`Event::UnknownApc`].
//!
//! ## Wire format
//!
//! APC starts with `ESC _` or the 8-bit C1 byte `0x9F`, then a payload, then ST
//! (`ESC \` or `0x9C`). BEL is not a terminator for APC.
//!
//! ## Gotchas
//!
//! Recognized graphics replies are not base64-decoded here; the options are
//! split into key/value strings and the payload bytes are delivered unchanged.
use super::Decoder;
use super::result::ParseResult;
use super::util::{parse_kitty_options, parse_string};
use crate::event::Event;

impl Decoder {
    pub(super) fn parse_apc(&self, buf: &[u8]) -> ParseResult {
        parse_string(buf, false, recognize)
    }
}

/// Builtin APC recogniser: the Kitty graphics protocol, then
/// [`Event::UnknownApc`].
fn recognize(payload: &[u8], consumed: usize) -> ParseResult {
    // Kitty graphics: APC G <options>;<payload> ST
    let event = match payload.strip_prefix(b"G") {
        Some(rest) => {
            let (opts_bytes, gpayload) = match rest.iter().position(|&b| b == b';') {
                Some(i) => (&rest[..i], &rest[i + 1..]),
                None => (rest, &[][..]),
            };
            Event::KittyGraphics {
                options: parse_kitty_options(opts_bytes),
                payload: gpayload.to_vec(),
            }
        }
        None => Event::UnknownApc(payload.to_vec()),
    };
    ParseResult::Event(event, consumed)
}
