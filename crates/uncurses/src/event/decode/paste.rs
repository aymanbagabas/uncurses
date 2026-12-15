//! Bracketed-paste body handling.
//!
//! ## Purpose
//!
//! After [`Event::PasteStart`] has been emitted, normal escape decoding is
//! suspended and this module streams paste bytes as [`Event::PasteChunk`] until
//! the 7-bit bracketed-paste terminator is recognized.
//!
//! ```text
//! PasteStart ──▶ raw bytes ──▶ PasteChunk* ──▶ ESC [ 201 ~ ──▶ PasteEnd
//!                 │
//!                 └─ non-terminating ESC sequences remain literal bytes
//! ```
//!
//! ## Gotchas
//!
//! The 8-bit CSI byte `0x9B` is deliberately not treated as a paste terminator
//! introducer inside paste content because it can be a valid UTF-8 continuation
//! byte. Chunk boundaries reflect input availability and terminator holdback,
//! not character or line boundaries.
use super::Decoder;
use super::result::ParseResult;
use crate::event::Event;

impl Decoder {
    /// Stream-friendly paste handler. Emits a `PasteChunk` over the
    /// safe-to-flush prefix of `data` (or a `PasteEnd` once the
    /// terminator is parsed). Bytes that look like the start of an
    /// escape sequence are held back until they can be classified.
    pub(super) fn parse_paste_chunk(&mut self, data: &[u8]) -> (usize, Option<Event>) {
        // Scan for the next ESC (0x1B) introducer. Bytes before it are
        // literal paste content; at the introducer we let `try_parse`
        // decide whether it's the PasteEnd terminator or some other
        // sequence that should be treated as part of the paste body.
        //
        // We deliberately do NOT scan for the 8-bit CSI introducer
        // (0x9B) inside paste content: 0x9B is a valid UTF-8
        // continuation byte (range 0x80..=0xBF), so a paste body
        // containing e.g. `ћ` (U+045B, encoded as `D1 9B`) followed by
        // `201~` would otherwise be misparsed as a paste terminator and
        // the rest of the paste would escape paste mode, surfacing as
        // keypresses. The 8-bit form for paste termination is not used
        // by terminal emulators in practice; every emulator emits the
        // 7-bit `\x1b[201~` form.
        let mut scan = 0;
        while scan < data.len() {
            if data[scan] != 0x1B {
                let Some(offset) = memchr::memchr(0x1B, &data[scan..]) else {
                    break;
                };
                scan += offset;
            }
            match self.try_parse(&data[scan..]) {
                ParseResult::Event(Event::PasteEnd { complete: true }, consumed) => {
                    self.in_paste = false;
                    if scan == 0 {
                        return (consumed, Some(Event::PasteEnd { complete: true }));
                    }
                    self.pending.push_back(Event::PasteEnd { complete: true });
                    return (
                        scan + consumed,
                        Some(Event::PasteChunk(data[..scan].to_vec())),
                    );
                }
                ParseResult::Incomplete | ParseResult::IncompleteString => {
                    if scan == 0 {
                        return (0, None);
                    }
                    return (scan, Some(Event::PasteChunk(data[..scan].to_vec())));
                }
                ParseResult::Event(_, consumed)
                | ParseResult::Pair(_, _, consumed)
                | ParseResult::Win32(_, consumed) => {
                    // Some other complete sequence inside the paste body
                    // — keep it as literal bytes in the chunk.
                    scan += consumed.max(1);
                }
                ParseResult::None(consumed) => {
                    scan += consumed.max(1);
                }
            }
        }

        // No escape sequence anywhere — flush everything as raw bytes.
        if data.is_empty() {
            return (0, None);
        }
        (data.len(), Some(Event::PasteChunk(data.to_vec())))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Decoder, DecoderFlags};
    use crate::event::Event;

    #[test]
    fn paste_scan_preserves_literal_escapes_across_input_splits() {
        let mut payload = b"before".to_vec();
        for _ in 0..64 {
            payload.extend_from_slice(b"\x1b[A");
        }
        payload.extend_from_slice("ћ✅".as_bytes());
        payload.extend_from_slice(&[0xff, 0xc2, 0x9c, b'a']);
        payload.extend_from_slice(b"after");
        let wire = [b"\x1b[200~".as_slice(), &payload, b"\x1b[201~"].concat();

        for split in 0..=wire.len() {
            let mut decoder = Decoder::new(DecoderFlags::empty());
            let mut events = decoder.parse(&wire[..split]);
            events.extend(decoder.parse(&wire[split..]));

            assert_eq!(events.first(), Some(&Event::PasteStart), "split {split}");
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, Event::PasteEnd { complete: true }))
                    .count(),
                1,
                "split {split}"
            );
            let actual: Vec<u8> = events
                .iter()
                .filter_map(|event| match event {
                    Event::PasteChunk(bytes) => Some(bytes.as_slice()),
                    _ => None,
                })
                .flatten()
                .copied()
                .collect();
            assert_eq!(actual, payload, "split {split}");
        }
    }
}
