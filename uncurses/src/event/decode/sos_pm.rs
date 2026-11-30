//! SOS (Start of String) and PM (Privacy Message) decoders.
//!
//! ## Purpose
//!
//! SOS and PM use the same string framing as other C1 string controls but have
//! no recognized public payload shapes in this library. The decoder therefore
//! preserves their payload bytes as [`Event::Unknown`].
//!
//! ## Wire format
//!
//! SOS starts with `ESC X` or `0x98`; PM starts with `ESC ^` or `0x9E`. Both
//! terminate with ST (`ESC \` or `0x9C`). BEL is not a terminator here.
//!
//! ## Gotchas
//!
//! The shared parser entry point receives the 7-bit kind byte (`b'X'` or
//! `b'^'`) even for 8-bit C1 forms so the emitted sequence kind is stable.
use super::Decoder;
use super::result::ParseResult;
use super::util::parse_string;
use crate::event::SequenceKind;

impl Decoder {
    pub(super) fn parse_sos_pm_apc(&self, buf: &[u8], kind: u8) -> ParseResult {
        let kind = match kind {
            b'X' => SequenceKind::Sos,
            _ => SequenceKind::Pm,
        };
        parse_string(buf, kind, |_| false, |_| None)
    }
}
