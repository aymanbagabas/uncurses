//! ESC dispatch and Alt-key disambiguation.
//!
//! ## Purpose
//!
//! `ESC` can be a standalone Escape key, an Alt-prefix for a key, or the 7-bit
//! introduction to CSI, SS3, OSC, DCS, APC, SOS, or PM. This module routes the
//! byte after `ESC` to the right parser and implements the local Alt-key
//! fallback for printable and control bytes.
//!
//! ```text
//! ESC ─┬─ [ / O / ] / P / _ / X / ^ ─▶ sequence decoder
//!      ├─ printable byte ─────────────▶ Alt+key
//!      ├─ C0 byte or DEL ─────────────▶ Alt+<the key that byte is>
//!      ├─ UTF-8 lead byte ────────────▶ Alt+<the character>
//!      └─ no byte yet ────────────────▶ Incomplete until timeout
//! ```
//!
//! The C0 leg asks the bare mapping what the byte is and adds Alt, rather
//! than naming a key again. One mapping means `ESC CR` and a bare `CR`
//! cannot disagree about which key they are, and that every byte the bare
//! mapping names has an Alt spelling for free. `ESC CR` is the legacy
//! spelling of `alt+enter`.
//!
//! ## Gotchas
//!
//! Runs of multiple `ESC` bytes apply the C0 prefix rule from the inside out,
//! in a loop rather than one recursion per byte. If the inner sequence
//! resolves to a non-Alt key, the outer `ESC` promotes it to Alt; otherwise
//! the outer `ESC` is emitted as a standalone Escape key and the rest of the
//! buffer is retried.
use super::Decoder;
use super::result::ParseResult;
use super::util::sequence_fallback;
use crate::event::{Event, Key, KeyCode, KeyModifiers};

impl Decoder {
    pub(super) fn parse_escape(&self, buf: &[u8]) -> ParseResult {
        // Base case: a lone `ESC` at the end of the buffer. Wait for a
        // continuation byte; resolve to a standalone `Esc` keypress only
        // once the caller signals the escape timeout has elapsed.
        if buf.len() < 2 {
            return if self.expired {
                ParseResult::Event(Event::KeyPress(self.lone_escape()), 1)
            } else {
                ParseResult::IncompleteEscape
            };
        }

        if self.expired
            && buf.len() == 2
            && matches!(buf[1], b'[' | b'O' | b']' | b'P' | b'_' | b'X' | b'^')
        {
            return sequence_fallback(buf, 2);
        }

        // A run of Escapes needs iterative handling: the C0 arm below would
        // recurse once per byte.
        if buf[1] == 0x1b {
            let count = buf.iter().take_while(|&&byte| byte == 0x1b).count();
            let mut result = self.try_parse(&buf[count - 1..]);
            for _ in 1..count {
                result = self.prefix_escape(result);
            }
            return result;
        }

        // Route to the appropriate per-class decoder, fall back to
        // `Alt+<printable>` for plain ASCII, or treat the `ESC` as a
        // standalone keypress.
        match buf[1] {
            b'[' => self.parse_csi(buf),
            b'O' => self.parse_ss3(buf),
            b']' => self.parse_osc(buf),
            b'P' => self.parse_dcs(buf),
            b'_' => self.parse_apc(buf),
            b'X' => self.parse_sos_pm_apc(buf, b'X'),
            b'^' => self.parse_sos_pm_apc(buf, b'^'),
            b if (0x20..0x7f).contains(&b) => {
                let code = if b == b' ' {
                    KeyCode::Space
                } else {
                    KeyCode::Char(b as char)
                };
                ParseResult::Event(
                    Event::KeyPress(Key::new(code, KeyModifiers::ALT).normalized()),
                    2,
                )
            }
            // A C0 byte or DEL: the key that byte is, with Alt.
            //
            // The bare mapping is asked rather than a key named again here.
            // Naming them twice is how `ESC CR` came to disagree with a bare
            // `CR` about which key it was, and asking covers every byte that
            // mapping names rather than the few anyone thought to list.
            // Whatever renames one of them renames both spellings with it:
            // [`DecoderFlags`](crate::event::DecoderFlags) can make `0x09`
            // and `0x0d` into `ctrl+i` and `ctrl+m`, and `0x7f` into
            // `delete`.
            //
            // An inner key already carrying Alt has nothing to gain from the
            // outer `ESC`, so that one stands alone instead. Escape runs
            // share this rule through `prefix_escape`.
            //
            // Among these is `ESC CR`, the legacy spelling of `alt+enter`,
            // which is what a terminal with no Kitty keyboard support sends
            // for it and what an editor binds `shift+enter` to when it has
            // nothing better. A reader pressing Escape and then Enter is
            // separated from it by the escape deadline rather than by a read
            // boundary: a lone `ESC` resolves once the deadline passes, and
            // the source emits it before reading again, so the two meet here
            // only while the deadline is still running. That is the trade
            // `ESC` followed by any printable byte already makes.
            b if b < 0x20 || b == 0x7f => self.prefix_escape(self.try_parse(&buf[1..])),
            // Alt-sends-Escape spells Alt+ö as `ESC C3 B6`. A split character
            // waits for its remaining bytes, and invalid UTF-8 leaves a lone
            // Escape.
            b if b >= 0xc0 => self.prefix_escape(self.parse_utf8(&buf[1..])),
            _ => ParseResult::Event(Event::KeyPress(self.lone_escape()), 1),
        }
    }

    /// Apply one Escape to an inner parse result without accepting that result.
    pub(super) fn prefix_escape(&self, inner: ParseResult) -> ParseResult {
        match inner {
            ParseResult::Event(Event::KeyPress(k), n)
                if !k.repeat && !k.modifiers.contains(KeyModifiers::ALT) =>
            {
                ParseResult::Event(Event::KeyPress(with_alt(k)), n + 1)
            }
            ParseResult::Win32(input, consumed) => match input.with_alt_prefix() {
                Some(input) => ParseResult::Win32(input, consumed + 1),
                None => ParseResult::Event(Event::KeyPress(self.lone_escape()), 1),
            },
            ParseResult::Event(..)
            | ParseResult::Pair(..)
            | ParseResult::None(_)
            | ParseResult::IncompleteString => {
                ParseResult::Event(Event::KeyPress(self.lone_escape()), 1)
            }
            ParseResult::Incomplete => ParseResult::IncompletePrefixed,
            ParseResult::IncompleteEscape => ParseResult::IncompleteEscape,
            ParseResult::IncompletePrefixed => ParseResult::IncompletePrefixed,
        }
    }

    pub(crate) fn expire_escape_prefix(&mut self) -> Option<Event> {
        let count = self.escape_prefixes;
        if count == 0 {
            return None;
        }
        let key = self.lone_escape();
        let key = if count.is_multiple_of(2) {
            self.escape_prefixes -= 2;
            with_alt(key)
        } else {
            self.escape_prefixes -= 1;
            key
        };
        self.separated_sequence = true;
        Some(Event::KeyPress(key))
    }
}

fn with_alt(mut key: Key) -> Key {
    key.modifiers |= KeyModifiers::ALT;
    key.text = None;
    key.normalized()
}
