//! SS3 (Single Shift 3) decoder.
//!
//! ## Purpose
//!
//! SS3 decodes compact keypad, application-cursor, and function-key sequences
//! into [`Key`](crate::event::Key) events. It also delegates to the legacy-key
//! lookup table for older modifier encodings.
//!
//! ## Wire format
//!
//! SS3 starts with `ESC O` or the 8-bit C1 byte `0x8F`, followed by one final
//! byte. Unknown finals are surfaced as [`Event::Unknown`] with the final byte.
//!
//! ## Gotchas
//!
//! SS3 itself does not carry xterm-style modifier parameters. Modified keys
//! generally arrive through CSI forms unless a legacy table entry matches.
//! Dedicated keypad forms report [`KeyLocation::Keypad`]. Application cursor
//! forms use [`KeyLocation::Standard`] because cursor and keypad keys share them.
use super::Decoder;
use super::DecoderFlags;
use super::result::ParseResult;
use super::util::{intro_prefix_len, lookup_legacy_key, sequence_fallback};
use crate::event::{Event, Key, KeyCode, KeyLocation, KeyModifiers, SequenceKind};

impl Decoder {
    pub(super) fn parse_ss3(&self, buf: &[u8]) -> ParseResult {
        let prefix_len = intro_prefix_len(buf[0]);
        if buf.len() < prefix_len + 1 {
            return ParseResult::Incomplete;
        }

        let consumed = prefix_len + 1;
        let final_byte = buf[prefix_len];
        if final_byte == 0x1b {
            return sequence_fallback(buf, prefix_len);
        }
        recognize(final_byte, &buf[..consumed], self.flags)
    }
}

/// Builtin SS3 recogniser: the keypad / cursor-key final-byte table, the
/// URxvt legacy-key fallback, then [`Event::Unknown`].
fn recognize(final_byte: u8, raw_with_intro: &[u8], flags: DecoderFlags) -> ParseResult {
    let consumed = raw_with_intro.len();
    let key = match final_byte {
        b'A' => Some(KeyCode::Up),
        b'B' => Some(KeyCode::Down),
        b'C' => Some(KeyCode::Right),
        b'D' => Some(KeyCode::Left),
        b'H' => Some(KeyCode::Home),
        b'F' => Some(KeyCode::End),
        b'P' => Some(KeyCode::F(1)),
        b'Q' => Some(KeyCode::F(2)),
        b'R' => Some(KeyCode::F(3)),
        b'S' => Some(KeyCode::F(4)),
        b' ' => Some(KeyCode::Space),
        b'I' => Some(KeyCode::Tab),
        b'M' => Some(KeyCode::Enter),
        b'X' => Some(KeyCode::Char('=')),
        b'j' => Some(KeyCode::Char('*')),
        b'k' => Some(KeyCode::Char('+')),
        b'l' => Some(KeyCode::Char(',')),
        b'm' => Some(KeyCode::Char('-')),
        b'n' => Some(KeyCode::Char('.')),
        b'o' => Some(KeyCode::Char('/')),
        b'p'..=b'y' => Some(KeyCode::Char((b'0' + final_byte - b'p') as char)),
        _ => None,
    };
    let event = match key {
        Some(code) => {
            let location = match final_byte {
                b' ' | b'I' | b'M' | b'X' | b'j'..=b'y' => KeyLocation::Keypad,
                _ => KeyLocation::Standard,
            };
            Event::KeyPress(
                Key {
                    location,
                    ..Key::new(code, KeyModifiers::empty())
                }
                .normalized(),
            )
        }
        None => lookup_legacy_key(raw_with_intro, flags).map_or_else(
            || Event::Unknown {
                kind: SequenceKind::Ss3,
                bytes: raw_with_intro[intro_prefix_len(raw_with_intro[0])..].to_vec(),
            },
            Event::KeyPress,
        ),
    };
    ParseResult::Event(event, consumed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keypad_finals_and_application_cursors_have_distinct_locations() {
        for (final_byte, code, location) in [
            (b' ', KeyCode::Space, KeyLocation::Keypad),
            (b'I', KeyCode::Tab, KeyLocation::Keypad),
            (b'M', KeyCode::Enter, KeyLocation::Keypad),
            (b'X', KeyCode::Char('='), KeyLocation::Keypad),
            (b'j', KeyCode::Char('*'), KeyLocation::Keypad),
            (b'k', KeyCode::Char('+'), KeyLocation::Keypad),
            (b'l', KeyCode::Char(','), KeyLocation::Keypad),
            (b'm', KeyCode::Char('-'), KeyLocation::Keypad),
            (b'n', KeyCode::Char('.'), KeyLocation::Keypad),
            (b'o', KeyCode::Char('/'), KeyLocation::Keypad),
            (b'p', KeyCode::Char('0'), KeyLocation::Keypad),
            (b'q', KeyCode::Char('1'), KeyLocation::Keypad),
            (b'r', KeyCode::Char('2'), KeyLocation::Keypad),
            (b's', KeyCode::Char('3'), KeyLocation::Keypad),
            (b't', KeyCode::Char('4'), KeyLocation::Keypad),
            (b'u', KeyCode::Char('5'), KeyLocation::Keypad),
            (b'v', KeyCode::Char('6'), KeyLocation::Keypad),
            (b'w', KeyCode::Char('7'), KeyLocation::Keypad),
            (b'x', KeyCode::Char('8'), KeyLocation::Keypad),
            (b'y', KeyCode::Char('9'), KeyLocation::Keypad),
            (b'A', KeyCode::Up, KeyLocation::Standard),
            (b'B', KeyCode::Down, KeyLocation::Standard),
            (b'C', KeyCode::Right, KeyLocation::Standard),
            (b'D', KeyCode::Left, KeyLocation::Standard),
            (b'H', KeyCode::Home, KeyLocation::Standard),
            (b'F', KeyCode::End, KeyLocation::Standard),
            (b'P', KeyCode::F(1), KeyLocation::Standard),
        ] {
            let raw = [0x1b, b'O', final_byte];
            let ParseResult::Event(Event::KeyPress(key), consumed) =
                recognize(final_byte, &raw, DecoderFlags::empty())
            else {
                panic!("expected SS3 key for {final_byte}");
            };
            assert_eq!(consumed, raw.len());
            assert_eq!(key.code, code);
            assert_eq!(key.location, location);
            if let KeyCode::Char(c) = code {
                assert_eq!(key.text.as_deref(), Some(c.to_string().as_str()));
            }
        }
    }
}
