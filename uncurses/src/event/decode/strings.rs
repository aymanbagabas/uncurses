//! Streamed control string bodies.
//!
//! ## Purpose
//!
//! OSC 52 clipboard replies and unknown control strings longer than the
//! unknown string limit stream their bodies instead of waiting for the
//! terminator. The start event consumes only the header, and this module then
//! emits body chunks until the terminator or an interrupting Escape sequence.
//!
//! ```text
//! ClipboardStart ──▶ ClipboardChunk* ──▶ ClipboardEnd
//! StringStart ─────▶ StringChunk* ────▶ StringEnd
//! ```
//!
//! ## Gotchas
//!
//! Only [`Decoder::parse_one`] and the test-only `parse` loop enter a stream.
//! `try_parse` also runs during paste scanning and Escape lookahead, so it must
//! report a start event without changing decoder state.
use super::Decoder;
use super::util::{StringEnd, scan_string};
use crate::event::{Event, SequenceKind};

/// The body that the decoder streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stream {
    /// An OSC 52 clipboard reply.
    Clipboard,
    /// An unknown control string of this family.
    String(SequenceKind),
}

impl Decoder {
    /// Enter the stream that a start event opens.
    pub(super) fn begin_stream(&mut self, event: &Event) {
        self.stream = match event {
            Event::ClipboardStart { .. } => Some(Stream::Clipboard),
            Event::StringStart { kind } => Some(Stream::String(*kind)),
            _ => return,
        };
    }

    /// Emit the next chunk or the end of the active stream.
    pub(super) fn parse_stream_chunk(
        &mut self,
        data: &[u8],
        stream: Stream,
    ) -> (usize, Option<Event>) {
        let clipboard = stream == Stream::Clipboard;
        let allow_bel = matches!(
            stream,
            Stream::Clipboard | Stream::String(SequenceKind::Osc)
        );
        let (len, end) = scan_string(data, allow_bel);
        if len > 0 {
            let chunk = data[..len].to_vec();
            let event = if clipboard {
                Event::ClipboardChunk(chunk)
            } else {
                Event::StringChunk(chunk)
            };
            return (len, Some(event));
        }
        match end {
            StringEnd::Terminator(n) => {
                self.stream = None;
                let event = if clipboard {
                    Event::ClipboardEnd { complete: true }
                } else {
                    Event::StringEnd { complete: true }
                };
                (n, Some(event))
            }
            StringEnd::Escape => (0, self.end_stream()),
            StringEnd::Incomplete => (0, None),
        }
    }

    /// Force-exit the active stream and return its incomplete end event.
    fn end_stream(&mut self) -> Option<Event> {
        match self.stream.take()? {
            Stream::Clipboard => Some(Event::ClipboardEnd { complete: false }),
            Stream::String(_) => Some(Event::StringEnd { complete: false }),
        }
    }

    /// Whether an OSC 52 reply is active.
    pub fn in_clipboard(&self) -> bool {
        self.stream == Some(Stream::Clipboard)
    }

    /// Force-exit an OSC 52 reply and return an incomplete end event.
    ///
    /// Returns `None` outside a reply. The caller must handle any unconsumed
    /// payload bytes before it delivers this event.
    pub fn end_clipboard(&mut self) -> Option<Event> {
        if self.in_clipboard() {
            self.end_stream()
        } else {
            None
        }
    }

    /// Whether a streamed control string is active.
    pub(crate) fn in_string(&self) -> bool {
        matches!(self.stream, Some(Stream::String(_)))
    }

    /// Force-exit a streamed control string and return an incomplete end
    /// event.
    ///
    /// Returns `None` outside a string. The caller must handle any
    /// unconsumed body bytes before it delivers this event.
    pub(crate) fn end_string(&mut self) -> Option<Event> {
        if self.in_string() {
            self.end_stream()
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::util::UNKNOWN_STRING_LEN;
    use super::*;
    use crate::event::decode_safety_tests::normalize;
    use crate::event::{GlyphReply, GlyphSupport, Key, KeyCode, KeyModifiers};

    /// Decode `wire` whole, byte by byte, and split at sampled offsets, and
    /// require the same merged events from each feed.
    fn decode_all_ways(wire: &[u8]) -> Vec<Event> {
        let whole = normalize(Decoder::default().parse(wire));
        let mut decoder = Decoder::default();
        let mut bytes = Vec::new();
        for byte in wire {
            bytes.extend(decoder.parse(std::slice::from_ref(byte)));
        }
        assert_eq!(normalize(bytes), whole, "byte by byte");
        let edges = [0, 1, 2, 3, 4097, 4098, 4099, 4100, 8188, 8189, 8190, 8191];
        let tail = (1..=4).map(|n| wire.len().saturating_sub(n));
        for split in edges.into_iter().chain(tail).filter(|&i| i <= wire.len()) {
            let mut decoder = Decoder::default();
            let mut events = decoder.parse(&wire[..split]);
            events.extend(decoder.parse(&wire[split..]));
            assert_eq!(normalize(events), whole, "split at {split}");
        }
        whole
    }

    fn streamed(kind: SequenceKind, body: &[u8], complete: bool) -> Vec<Event> {
        vec![
            Event::StringStart { kind },
            Event::StringChunk(body.to_vec()),
            Event::StringEnd { complete },
        ]
    }

    #[test]
    fn unknown_strings_stream_only_past_the_limit() {
        for (intro, c1, kind) in [
            (b']', 0x9d, SequenceKind::Osc),
            (b'P', 0x90, SequenceKind::Dcs),
            (b'_', 0x9f, SequenceKind::Apc),
            (b'X', 0x98, SequenceKind::Sos),
            (b'^', 0x9e, SequenceKind::Pm),
        ] {
            for prefix in [vec![0x1b, intro], vec![c1]] {
                for len in [UNKNOWN_STRING_LEN, UNKNOWN_STRING_LEN + 1] {
                    let body = vec![b'q'; len];
                    let wire = [prefix.as_slice(), &body, b"\x1b\\"].concat();
                    let expected = if len > UNKNOWN_STRING_LEN {
                        streamed(kind, &body, true)
                    } else {
                        vec![Event::Unknown { kind, bytes: body }]
                    };
                    assert_eq!(decode_all_ways(&wire), expected, "{kind:?} {len}");
                }
            }
        }
    }

    #[test]
    fn streamed_strings_end_at_bel_c1_st_or_an_escape_sequence() {
        let body = vec![b'q'; UNKNOWN_STRING_LEN + 1];
        let up = Event::KeyPress(Key::new(KeyCode::Up, KeyModifiers::empty()));
        for (ending, complete, after) in [
            (b"\x07".as_slice(), true, None),
            (b"\x9c", true, None),
            (b"\x1b[A", false, Some(up)),
        ] {
            let wire = [b"\x1b]".as_slice(), &body, ending].concat();
            let mut expected = streamed(SequenceKind::Osc, &body, complete);
            expected.extend(after);
            assert_eq!(decode_all_ways(&wire), expected, "{ending:?}");
        }
        // BEL belongs to the body of every string except OSC.
        let wire = [b"\x1bP".as_slice(), &body, b"\x07\x1b\\"].concat();
        let body = [body.as_slice(), b"\x07"].concat();
        assert_eq!(
            decode_all_ways(&wire),
            streamed(SequenceKind::Dcs, &body, true)
        );
    }

    #[test]
    fn known_replies_wait_past_the_unknown_limit() {
        let payload = vec![b'A'; 4096];
        for command in [b"72;".as_slice(), b"072;", b"+72;"] {
            let wire = [
                b"\x1b]".as_slice(),
                command,
                b"t=r:x=1;",
                &payload,
                b"\x1b\\",
            ]
            .concat();
            assert_eq!(
                decode_all_ways(&wire),
                [Event::DragDrop {
                    options: vec![("t".into(), "r".into()), ("x".into(), "1".into())],
                    payload: payload.clone(),
                }],
                "{command:?}"
            );
        }

        let wire = [b"\x1b_Gi=1;".as_slice(), &payload, b"\x1b\\"].concat();
        assert_eq!(
            decode_all_ways(&wire),
            [Event::KittyGraphics {
                options: vec![("i".into(), "1".into())],
                payload,
            }]
        );

        let wire = [
            b"\x1b_25a1;s;fmt=vg;future=".as_slice(),
            &[b'A'; 4096],
            b"\x1b\\",
        ]
        .concat();
        assert_eq!(
            decode_all_ways(&wire),
            [Event::Glyph(GlyphReply::Support(GlyphSupport {
                formats: vec!["vg".into()],
                capabilities: vec![],
            }))]
        );

        let entry = b"6b66313d1b4f50;";
        let entries = entry.repeat(8000 / entry.len());
        let wire = [b"\x1bP1+r".as_slice(), &entries, b"\x1b\\"].concat();
        let events = decode_all_ways(&wire);
        let [
            Event::Termcap {
                recognized,
                entries,
            },
        ] = events.as_slice()
        else {
            panic!("expected one termcap reply: {:?}", events.len());
        };
        assert!(recognized);
        assert_eq!(entries.len(), 8000 / entry.len());
    }

    #[test]
    fn known_replies_stream_when_unrecognized_or_too_long_to_buffer() {
        let body = [b"72;t".as_slice(), &[b'A'; 4096]].concat();
        let wire = [b"\x1b]".as_slice(), &body, b"\x1b\\"].concat();
        assert_eq!(
            decode_all_ways(&wire),
            streamed(SequenceKind::Osc, &body, true)
        );

        // An interrupted long reply streams like an unknown one.
        let body = [b"72;t=r;".as_slice(), &[b'A'; 4096]].concat();
        let wire = [b"\x1b]".as_slice(), &body, b"\x1ba"].concat();
        let mut expected = streamed(SequenceKind::Osc, &body, false);
        expected.push(Event::KeyPress(
            Key::new(KeyCode::Char('a'), KeyModifiers::ALT).normalized(),
        ));
        assert_eq!(decode_all_ways(&wire), expected);

        // A full source buffer must hold at most the waiting string.
        for len in [8186, 8187] {
            let body = [b"1+r".as_slice(), &vec![b'0'; len - 3]].concat();
            let wire = [b"\x1bP".as_slice(), &body, b"\x1b\\"].concat();
            let events = decode_all_ways(&wire);
            if len == 8186 {
                assert!(matches!(events[..], [Event::Termcap { .. }]), "{len}");
            } else {
                assert_eq!(events, streamed(SequenceKind::Dcs, &body, true), "{len}");
            }
        }
    }

    #[test]
    fn numeric_osc_command_waits_only_if_complete_at_the_stream_limit() {
        for zeros in [UNKNOWN_STRING_LEN - 2, UNKNOWN_STRING_LEN - 1] {
            let body = [vec![b'0'; zeros], b"72;t=r;".to_vec()].concat();
            let wire = [b"\x1b]".as_slice(), &body, b"\x1b\\"].concat();
            let events = decode_all_ways(&wire);
            if zeros == UNKNOWN_STRING_LEN - 2 {
                assert_eq!(
                    events,
                    [Event::DragDrop {
                        options: vec![("t".into(), "r".into())],
                        payload: vec![],
                    }]
                );
            } else {
                assert_eq!(events, streamed(SequenceKind::Osc, &body, true));
            }
        }
    }

    #[test]
    fn clipboard_headers_past_the_unknown_limit_stream_in_every_split() {
        for len in [UNKNOWN_STRING_LEN - 4, UNKNOWN_STRING_LEN - 3] {
            let selection = vec![b'c'; len];
            let wire = [b"\x1b]52;".as_slice(), &selection, b";QQ==\x07"].concat();
            let events = decode_all_ways(&wire);
            if len == UNKNOWN_STRING_LEN - 4 {
                assert!(matches!(events[0], Event::ClipboardStart { .. }), "{len}");
            } else {
                let body = [b"52;".as_slice(), &selection, b";QQ=="].concat();
                assert_eq!(events, streamed(SequenceKind::Osc, &body, true), "{len}");
            }
        }
    }

    #[test]
    fn stream_state_starts_only_after_the_start_event() {
        let body = vec![b'q'; UNKNOWN_STRING_LEN + 1];
        let wire = [b"\x1b\x1b]".as_slice(), &body, b"\x1b\\"].concat();
        let mut expected = vec![Event::KeyPress(
            Key::new(KeyCode::Escape, KeyModifiers::empty()).normalized(),
        )];
        expected.extend(streamed(SequenceKind::Osc, &body, true));
        assert_eq!(decode_all_ways(&wire), expected);

        // Inside a paste, a long string is literal paste content.
        let wire = [b"\x1b[200~\x1b]".as_slice(), &body, b"\x1b\\\x1b[201~"].concat();
        assert_eq!(
            decode_all_ways(&wire),
            [
                Event::PasteStart,
                Event::PasteChunk(wire[6..wire.len() - 6].to_vec()),
                Event::PasteEnd { complete: true },
            ]
        );
    }
}
