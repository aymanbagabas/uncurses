//! Translation of Windows console input records into decoder input.
//!
//! ## Purpose
//!
//! The Windows [`EventSource`] reads `INPUT_RECORD`s from the console. This
//! module turns them into the byte grammar the [`Decoder`](super::decode::Decoder)
//! reads, or into events that bypass it. The record types here are plain data,
//! so the translation runs and is tested on every platform.
//!
//! ```text
//! ConsoleRecord ──▶ ConsoleInput ──▶ VT / win32-input bytes ──▶ Decoder ──▶ Event
//!       │                ├─ Key: UTF-8 or CSI vk;sc;ch;kd;cks;rep _
//!       │                └─ Mouse: SGR mouse
//!       └─ Resize, Focus ────────────────────────────────▶ Event::Resize / FocusIn / FocusOut
//! ```
//!
//! ## Gotchas
//!
//! Resize and focus notifications arrive as console input records. The source
//! queues them as events after it decodes the bytes of earlier records. They
//! never enter the byte stream, where a bracketed paste would keep them as
//! pasted text. When the decoder holds an incomplete token, such as a lone
//! Escape or a split control sequence, the event waits for that token. It goes
//! out as soon as the token decodes or its timeout resolves it, before the next
//! token. Inside a paste or a control string, the event goes out at once.
//!
//! UTF-16 surrogate pairs can be split across key records. The translator
//! buffers high surrogates separately for key-up and key-down directions and
//! writes only complete characters, in both input modes. The decoder pairs
//! halves only for win32-input packets that a terminal sends.
//!
//! Inside a bracketed paste, every key-down record writes only its text, times
//! its repeat count. Releases and records without a character write nothing.
//! Outside a paste in native mode, text-only records (`vk == 0`) become UTF-8,
//! and other keys, including `VK_PACKET`, become packets.
#![cfg(any(windows, test))]

use std::io::Write;
use std::time::Instant;

use super::Event;
use super::source::{EventSource, Input};
use crate::terminal::Winsize;

// Control-key state bits from the Windows console API.
const RIGHT_ALT_PRESSED: u32 = 0x0001;
const LEFT_ALT_PRESSED: u32 = 0x0002;
const RIGHT_CTRL_PRESSED: u32 = 0x0004;
const LEFT_CTRL_PRESSED: u32 = 0x0008;
const SHIFT_PRESSED: u32 = 0x0010;

// Mouse record flags and buttons from the Windows console API.
const MOUSE_MOVED: u32 = 0x0001;
const MOUSE_WHEELED: u32 = 0x0004;
const MOUSE_HWHEELED: u32 = 0x0008;
const FROM_LEFT_1ST_BUTTON_PRESSED: u32 = 0x0001;
const RIGHTMOST_BUTTON_PRESSED: u32 = 0x0002;
const FROM_LEFT_2ND_BUTTON_PRESSED: u32 = 0x0004;

/// The fields of a console `KEY_EVENT_RECORD`.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct KeyRecord {
    pub(super) key_down: bool,
    pub(super) repeat: u16,
    pub(super) vk: u16,
    pub(super) scan: u16,
    /// One UTF-16 code unit.
    pub(super) ch: u16,
    pub(super) control_keys: u32,
}

/// The fields of a console `MOUSE_EVENT_RECORD`.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct MouseRecord {
    pub(super) x: i16,
    pub(super) y: i16,
    pub(super) buttons: u32,
    pub(super) control_keys: u32,
    pub(super) flags: u32,
}

/// A console input record that the translator handles.
// Unix tests do not build every record kind.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug)]
pub(super) enum ConsoleRecord {
    Key(KeyRecord),
    Mouse(MouseRecord),
    /// A `WINDOW_BUFFER_SIZE_RECORD`.
    Resize {
        rows: i16,
        cols: i16,
    },
    /// A `FOCUS_EVENT_RECORD`; `true` when the console gains focus.
    Focus(bool),
    /// A record without input meaning, such as a menu record.
    Ignored,
}

/// Translation state that spans console records.
#[derive(Debug, Default)]
pub(super) struct ConsoleInput {
    vt_input: bool,
    /// Pending high surrogate per key direction (0 = up, 1 = down).
    /// The console delivers astral code points as two `KEY_EVENT` records,
    /// one per UTF-16 unit.
    pending_high_surrogate: [Option<u16>; 2],
    last_size: Option<(i16, i16)>,
    last_mouse_buttons: u32,
    /// Out-of-band events that wait for earlier bytes to decode, each with
    /// the count of pending bytes that must decode before it.
    deferred: Vec<(usize, Event)>,
}

impl ConsoleInput {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(super) fn new(vt_input: bool) -> Self {
        Self {
            vt_input,
            ..Self::default()
        }
    }

    pub(super) fn vt_input(&self) -> bool {
        self.vt_input
    }

    /// Select the key serialization. Return `true` when the setting changes.
    /// A change discards incomplete UTF-16 pairs.
    pub(super) fn set_vt_input(&mut self, enabled: bool) -> bool {
        let changed = self.vt_input != enabled;
        if changed {
            self.reset_pairing();
        }
        self.vt_input = enabled;
        changed
    }

    /// Discard incomplete UTF-16 pairs after an input discontinuity.
    pub(super) fn reset_pairing(&mut self) {
        self.pending_high_surrogate = [None, None];
    }

    /// Append the bytes for `record` to `buf`, or return an event that must
    /// bypass the decoder.
    ///
    /// Set `in_paste` while the decoder is inside a bracketed paste. Key
    /// records then write only their text.
    pub(super) fn translate(
        &mut self,
        record: &ConsoleRecord,
        in_paste: bool,
        buf: &mut Vec<u8>,
    ) -> Option<Event> {
        match *record {
            ConsoleRecord::Key(key) => serialize_key_event(
                &key,
                self.vt_input,
                in_paste,
                &mut self.pending_high_surrogate,
                buf,
            ),
            ConsoleRecord::Mouse(mouse) => {
                serialize_mouse_event(&mouse, &mut self.last_mouse_buttons, buf);
            }
            ConsoleRecord::Resize { rows, cols } => {
                return resize_event(rows, cols, &mut self.last_size);
            }
            ConsoleRecord::Focus(true) => return Some(Event::FocusIn),
            ConsoleRecord::Focus(false) => return Some(Event::FocusOut),
            ConsoleRecord::Ignored => {}
        }
        None
    }
}

impl<I> EventSource<I>
where
    I: Input,
{
    /// Select the key serialization, and discard incomplete UTF-16 pairs when
    /// it changes.
    pub(super) fn apply_vt_input(&mut self, enabled: bool) {
        if self.console.set_vt_input(enabled) {
            self.parser.reset_win32_pairing();
        }
    }

    /// Discard incomplete UTF-16 pairs in the translator and the decoder.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(super) fn reset_console_pairing(&mut self) {
        self.console.reset_pairing();
        self.parser.reset_win32_pairing();
    }

    /// Decode one batch of console records in order.
    pub(super) fn feed_console_records(
        &mut self,
        records: impl IntoIterator<Item = ConsoleRecord>,
        ready_at: Instant,
    ) {
        let mut bytes: Vec<u8> = Vec::new();
        for record in records {
            // Decode each record before the next one, so the translator sees
            // whether the decoder is inside a paste, and an out-of-band event
            // sees which input is still incomplete. Inside a paste, text without
            // an Escape cannot end the paste, so it decodes in one piece.
            let in_paste = self.parser.in_paste();
            let start = bytes.len();
            let event = self.console.translate(&record, in_paste, &mut bytes);
            let batch = event.is_none()
                && in_paste
                && self.pending.is_empty()
                && !bytes[start..].contains(&0x1b);
            if !batch && !bytes.is_empty() {
                self.feed_ready_bytes(&bytes, ready_at);
                bytes.clear();
            }
            if let Some(event) = event {
                self.queue_out_of_band(event);
            }
        }
        if !bytes.is_empty() {
            self.feed_ready_bytes(&bytes, ready_at);
        }
    }

    /// Queue an event that did not come from the byte stream after the events
    /// of earlier bytes.
    ///
    /// Incomplete input at the head of the buffer is one token, such as a
    /// lone Escape or a split control sequence. The event waits for that
    /// token, and goes out as soon as the token decodes or its timeout
    /// resolves it, before any later token. A later record can still complete
    /// the token: an Escape record and an `a` record decode as Alt+a, then the
    /// event. Inside a paste or a control string, the pending bytes belong to
    /// the transfer, so the event goes out at once.
    fn queue_out_of_band(&mut self, event: Event) {
        let boundary = if self.out_of_band_ready() {
            0
        } else {
            self.pending.len()
        };
        self.console.deferred.push((boundary, event));
        self.release_out_of_band();
    }

    /// Count bytes that the decoder consumed toward waiting events.
    pub(super) fn consume_out_of_band(&mut self, n: usize) {
        for (boundary, _) in &mut self.console.deferred {
            *boundary = boundary.saturating_sub(n);
        }
    }

    /// Release waiting events whose earlier input has fully decoded.
    pub(super) fn release_out_of_band(&mut self) {
        // Events that the decoder holds belong to the token it consumed last.
        if self.parser.has_queued_events() {
            return;
        }
        let ready = self
            .console
            .deferred
            .iter()
            .take_while(|(boundary, _)| *boundary == 0)
            .count();
        for (_, event) in self.console.deferred.drain(..ready).collect::<Vec<_>>() {
            self.emit(event);
        }
    }

    /// Return `true` when no earlier input waits to decode before an event.
    /// Inside a paste or a control string, pending bytes belong to the
    /// transfer, and the event can go out before them.
    fn out_of_band_ready(&self) -> bool {
        self.pending.is_empty()
            || self.parser.in_paste()
            || self.parser.in_clipboard()
            || self.parser.in_string()
            || self.parser.waiting_for_terminator()
    }
}

fn serialize_key_event(
    kev: &KeyRecord,
    vt_input: bool,
    in_paste: bool,
    pending_high_surrogate: &mut [Option<u16>; 2],
    buf: &mut Vec<u8>,
) {
    // Pair UTF-16 halves before any bytes reach the decoder. A bracketed paste
    // keeps complete packets as pasted text, so a half must never be a packet.
    // Each key direction has its own slot, so a release between the halves of
    // a press does not break the pair. Character-free records, such as Alt-code
    // numpad keys, keep a pending half.
    let pending = &mut pending_high_surrogate[usize::from(kev.key_down)];
    let mut paired = false;
    let ch = match kev.ch {
        0 => None,
        high @ 0xD800..=0xDBFF => {
            *pending = Some(high);
            return;
        }
        low @ 0xDC00..=0xDFFF => {
            let pair = pending
                .take()
                .and_then(|high| char::decode_utf16([high, low]).next()?.ok());
            // A low half without a high half has no character to report.
            let Some(c) = pair else { return };
            paired = true;
            Some(c)
        }
        unit => {
            *pending = None;
            char::from_u32(u32::from(unit))
        }
    };

    // An Alt-code character arrives on the Alt release, so VT mode also writes a
    // pair that a release completes.
    let text = ch.filter(|_| kev.key_down || (vt_input && paired));
    // Autorepeat folds presses into one record. A release completes no press.
    let count = if kev.key_down { kev.repeat.max(1) } else { 1 };

    // Inside a bracketed paste, the decoder keeps every byte as pasted text,
    // so a record writes only its text. Windows Terminal types pasted text
    // with ordinary virtual keys, which would otherwise become packets.
    //
    // In VT mode, records without a character are console-internal (modifier
    // and Alt-code records), so they produce no bytes. One rare exception
    // exists: a native key, such as Home, that the console queued before VT
    // input started stays untranslated and is dropped here. That needs a key
    // press in the short window around a mode change. A fix must tell that
    // backlog apart from live records without a race.
    //
    // Text-only records (`vk == 0`) carry committed text, so they also go out
    // as UTF-8 in native mode. Their releases add nothing.
    if in_paste || vt_input || kev.vk == 0 {
        if let Some(c) = text {
            for _ in 0..count {
                push_utf8(buf, c);
            }
        }
        return;
    }
    // Other keys, including VK_PACKET, keep their direction, modifiers, and
    // repeat count in a packet. A paired character goes out as one scalar value
    // above U+FFFF.
    let _ = write!(
        buf,
        "\x1b[{};{};{};{};{};{}_",
        kev.vk,
        kev.scan,
        ch.map_or(0, u32::from),
        u8::from(kev.key_down),
        kev.control_keys,
        kev.repeat
    );
}

fn serialize_mouse_event(mev: &MouseRecord, last_mouse_buttons: &mut u32, buf: &mut Vec<u8>) {
    let alt = (mev.control_keys & (LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED)) != 0;
    let ctrl = (mev.control_keys & (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED)) != 0;
    let shift = (mev.control_keys & SHIFT_PRESSED) != 0;
    let wheel_delta = high_word_signed(mev.buttons);

    let (cb, is_release, is_move) = match mev.flags {
        0 => {
            let (button, release) = mouse_button_change(*last_mouse_buttons, mev.buttons);
            (button, release, false)
        }
        MOUSE_MOVED => {
            let (button, _) = mouse_button_change(*last_mouse_buttons, mev.buttons);
            (button, false, true)
        }
        MOUSE_WHEELED => {
            let cb = if wheel_delta > 0 { 64 } else { 65 };
            (Some(cb), false, false)
        }
        MOUSE_HWHEELED => {
            let cb = if wheel_delta > 0 { 67 } else { 66 };
            (Some(cb), false, false)
        }
        _ => (None, false, false),
    };
    *last_mouse_buttons = mev.buttons;
    let Some(mut cb) = cb else { return };
    if is_move {
        cb |= 32;
    }
    if shift {
        cb |= 4;
    }
    if alt {
        cb |= 8;
    }
    if ctrl {
        cb |= 16;
    }
    let x = mev.x as i32 + 1;
    let y = mev.y as i32 + 1;
    let final_byte = if is_release { 'm' } else { 'M' };
    let _ = write!(buf, "\x1b[<{cb};{x};{y}{final_byte}");
}

fn resize_event(rows: i16, cols: i16, last_size: &mut Option<(i16, i16)>) -> Option<Event> {
    if *last_size == Some((rows, cols)) {
        return None;
    }
    *last_size = Some((rows, cols));
    // Pixel dimensions are unavailable on this target.
    Some(Event::Resize(Winsize {
        row: rows as u16,
        col: cols as u16,
        xpixel: 0,
        ypixel: 0,
    }))
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn push_utf8(buf: &mut Vec<u8>, c: char) {
    buf.extend_from_slice(c.encode_utf8(&mut [0u8; 4]).as_bytes());
}

fn high_word_signed(v: u32) -> i16 {
    ((v >> 16) & 0xFFFF) as i16
}

/// Diff the previous and current button bitmasks into a single
/// SGR-style button code (left=0, middle=1, right=2) plus a "released"
/// flag. If multiple buttons changed in one record, report the first
/// change in L/R/M order to match what most terminals emit.
fn mouse_button_change(prev: u32, current: u32) -> (Option<u8>, bool) {
    let table: [(u32, u8); 3] = [
        (FROM_LEFT_1ST_BUTTON_PRESSED, 0),
        (RIGHTMOST_BUTTON_PRESSED, 2),
        (FROM_LEFT_2ND_BUTTON_PRESSED, 1),
    ];
    for (mask, code) in table.iter() {
        let was = (prev & mask) != 0;
        let now = (current & mask) != 0;
        if was != now {
            return (Some(*code), was);
        }
    }
    if current != 0 {
        for (mask, code) in table.iter() {
            if (current & mask) != 0 {
                return (Some(*code), false);
            }
        }
    }
    (None, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::decode::{Decoder, DecoderFlags};

    #[test]
    fn high_word_signed_extracts_signed_wheel_delta() {
        // 0x00780000 -> high word 0x0078 (+120, one notch up)
        assert_eq!(high_word_signed(0x0078_0000), 120);
        // 0xFF880000 -> high word 0xFF88 (-120, one notch down)
        assert_eq!(high_word_signed(0xFF88_0000), -120);
        assert_eq!(high_word_signed(0), 0);
    }

    #[test]
    fn mouse_button_change_press_and_release() {
        // Press left button (bit 0).
        let (cb, release) = mouse_button_change(0, 0b0000_0001);
        assert_eq!(cb, Some(0));
        assert!(!release);

        // Release left button.
        let (cb, release) = mouse_button_change(0b0000_0001, 0);
        assert_eq!(cb, Some(0));
        assert!(release);

        // Press right button (bit 1 in Windows mapping).
        let (cb, release) = mouse_button_change(0, 0b0000_0010);
        assert_eq!(cb, Some(2));
        assert!(!release);
    }

    #[test]
    fn mouse_button_change_no_change() {
        // No buttons held, no change -> nothing to report.
        assert_eq!(mouse_button_change(0, 0), (None, false));
        // Button held across two records (e.g. a MOUSE_MOVED drag) -> the
        // helper surfaces the currently-held button so the caller can tag
        // the drag with it; the diff itself is empty so `released` is false.
        assert_eq!(
            mouse_button_change(0b0000_0001, 0b0000_0001),
            (Some(0), false)
        );
    }

    fn key_record(key_down: bool, vk: u16, scan: u16, ch: u16, cks: u32, rep: u16) -> KeyRecord {
        KeyRecord {
            key_down,
            repeat: rep,
            vk,
            scan,
            ch,
            control_keys: cks,
        }
    }

    #[test]
    fn translate_uses_current_vt_input_setting() {
        let mut console = ConsoleInput::default();
        assert!(!console.vt_input());
        let record = ConsoleRecord::Key(key_record(true, 0x41, 0x1E, b'A' as u16, 0, 1));

        for (enabled, expected) in [
            (false, b"\x1b[65;30;65;1;0;1_".as_slice()),
            (true, b"A".as_slice()),
            (false, b"\x1b[65;30;65;1;0;1_".as_slice()),
            (true, b"A".as_slice()),
        ] {
            console.set_vt_input(enabled);
            let mut buf = Vec::new();
            console.translate(&record, false, &mut buf);
            assert_eq!(buf, expected);
        }
    }

    #[test]
    fn vt_input_changes_reset_surrogates() {
        let mut console = ConsoleInput::default();
        let mut buf = Vec::new();

        for (enabled, key_down, ch) in [
            (true, true, 0xD83D),
            (true, true, 0xDE80),
            (true, true, 0xD83D),
            (true, false, 0xD83D),
            (false, true, b'a' as u16),
            (true, true, 0xDE80),
            (true, false, 0xDE80),
        ] {
            console.set_vt_input(enabled);
            if !enabled {
                assert_eq!(console.pending_high_surrogate, [None, None]);
            }
            let record = ConsoleRecord::Key(key_record(key_down, 0, 0, ch, 0, 1));
            console.translate(&record, false, &mut buf);
        }
        assert_eq!(buf, b"\xf0\x9f\x9a\x80a");
        assert_eq!(console.pending_high_surrogate, [None, None]);
    }

    #[test]
    fn key_event_vt_input_pairs_surrogates() {
        let mut buf = Vec::new();
        let mut pending = [None, None];

        // High surrogate alone -> buffered, no output.
        let high = key_record(true, 0, 0, 0xD83D, 0, 1);
        serialize_key_event(&high, true, false, &mut pending, &mut buf);
        assert!(buf.is_empty());
        assert_eq!(pending[1], Some(0xD83Du16));

        // Low surrogate completes the pair (U+1F600).
        let low = key_record(true, 0, 0, 0xDE00, 0, 1);
        serialize_key_event(&low, true, false, &mut pending, &mut buf);
        assert_eq!(buf, [0xF0, 0x9F, 0x98, 0x80]);
        assert_eq!(pending[1], None);
    }

    #[test]
    fn key_event_vt_input_pairs_alt_code_surrogates() {
        let mut buf = Vec::new();
        let mut pending = [None, None];
        for (vk, ch) in [(0x12, 0xD83D), (0x66, 0), (0x63, 0), (0x12, 0xDE80)] {
            serialize_key_event(
                &key_record(false, vk, 0, ch, 0, 1),
                true,
                false,
                &mut pending,
                &mut buf,
            );
        }
        assert_eq!(buf, b"\xf0\x9f\x9a\x80");
        assert_eq!(pending, [None, None]);
    }

    #[test]
    fn key_event_vt_input_keeps_character_after_unpaired_high_surrogate() {
        let mut buf = Vec::new();
        let mut pending = [None, None];
        for ch in [0xD83D, b'a' as u16, 0xDE80] {
            serialize_key_event(
                &key_record(true, 0, 0, ch, 0, 1),
                true,
                false,
                &mut pending,
                &mut buf,
            );
        }
        assert_eq!(buf, b"a");
        assert_eq!(pending, [None, None]);
    }

    #[test]
    fn key_event_vt_input_drops_lone_low_surrogate() {
        let mut buf = Vec::new();
        let mut pending = [None, None];
        let lone = key_record(true, 0, 0, 0xDC00, 0, 1);
        serialize_key_event(&lone, true, false, &mut pending, &mut buf);
        assert!(buf.is_empty());
        assert!(pending[1].is_none());
    }

    #[test]
    fn key_event_vt_input_ignores_key_up() {
        let mut buf = Vec::new();
        let mut pending = [None, None];
        let kev = key_record(false, 0x41, 0x1E, b'A' as u16, 0, 1);
        serialize_key_event(&kev, true, false, &mut pending, &mut buf);
        assert!(buf.is_empty());
    }

    #[test]
    fn key_event_non_vt_emits_win32_input_sequence() {
        let mut buf = Vec::new();
        let mut pending = [None, None];
        // VK 0x25 = VK_LEFT, scan 0x4B, no unicode, key down, no mods,
        // single repeat.
        let kev = key_record(true, 0x25, 0x4B, 0, 0, 1);
        serialize_key_event(&kev, false, false, &mut pending, &mut buf);
        assert_eq!(buf, b"\x1b[37;75;0;1;0;1_");
    }

    #[test]
    fn key_event_non_vt_zero_vk_with_char_emits_utf8() {
        let mut buf = Vec::new();
        let mut pending = [None, None];
        let kev = key_record(true, 0, 0, b'x' as u16, 0, 1);
        serialize_key_event(&kev, false, false, &mut pending, &mut buf);
        assert_eq!(buf, b"x");
    }

    #[test]
    fn key_event_non_vt_text_records_pair_surrogates_into_utf8() {
        // Text-only records report presses only.
        let mut buf = Vec::new();
        let mut pending = [None, None];
        for (key_down, ch) in [
            (true, 0xD83D),
            (false, 0xD83D),
            (true, 0xDE80),
            (false, 0xDE80),
        ] {
            let kev = key_record(key_down, 0, 0, ch, 0, 1);
            serialize_key_event(&kev, false, false, &mut pending, &mut buf);
        }
        assert_eq!(buf, "🚀".as_bytes());
        assert_eq!(pending, [None, None]);
    }

    #[test]
    fn key_event_non_vt_text_records_repeat_their_text() {
        let mut buf = Vec::new();
        let mut pending = [None, None];
        for (key_down, ch) in [(true, 0xE9), (true, 0xD83D), (true, 0xDE80), (false, 0xE9)] {
            let kev = key_record(key_down, 0, 0, ch, 0, 2);
            serialize_key_event(&kev, false, false, &mut pending, &mut buf);
        }
        assert_eq!(buf, "éé🚀🚀".as_bytes());
    }

    #[test]
    fn key_event_non_vt_packets_keep_direction_modifiers_and_repeat() {
        let mut buf = Vec::new();
        let mut pending = [None, None];
        for (key_down, ch) in [
            (true, 0xE9),
            (false, 0xE9),
            (true, 0xD83D),
            (true, 0xDE80),
            (false, 0xD83D),
            (false, 0xDE80),
        ] {
            let kev = key_record(key_down, 0xE7, 0, ch, SHIFT_PRESSED, 2);
            serialize_key_event(&kev, false, false, &mut pending, &mut buf);
        }
        assert_eq!(
            buf,
            b"\x1b[231;0;233;1;16;2_\x1b[231;0;233;0;16;2_\
              \x1b[231;0;128640;1;16;2_\x1b[231;0;128640;0;16;2_"
                .as_slice()
        );
    }

    #[test]
    fn key_event_in_paste_writes_only_the_text_of_presses() {
        let mut buf = Vec::new();
        let mut pending = [None, None];
        for (key_down, vk, ch, rep) in [
            (true, 0x10, 0, 1), // Shift: no character
            (true, 0x41, u16::from(b'A'), 1),
            (false, 0x41, u16::from(b'A'), 1),
            (true, 0x20, u16::from(b' '), 2),
            (false, 0x20, u16::from(b' '), 1),
            (true, 0xE7, 0xE9, 2), // VK_PACKET
            (false, 0xE7, 0xE9, 2),
            (true, 0x51, 0xD83D, 1),
            (false, 0x51, 0xD83D, 1),
            (true, 0x51, 0xDE80, 1),
            (false, 0x51, 0xDE80, 1),
            (true, 0x0D, u16::from(b'\r'), 1),
        ] {
            let kev = key_record(key_down, vk, 0, ch, SHIFT_PRESSED, rep);
            serialize_key_event(&kev, false, true, &mut pending, &mut buf);
        }
        assert_eq!(buf, "A  éé🚀\r".as_bytes());
    }

    #[test]
    fn key_event_non_vt_interleaved_release_keeps_press_pair() {
        use crate::event::KeyCode;

        let mut buf = Vec::new();
        let mut pending = [None, None];
        for (key_down, ch) in [
            (true, 0xD83D),
            (false, 0xD83D),
            (true, 0xDE80),
            (false, 0xDE80),
        ] {
            let kev = key_record(key_down, 0x51, 0x10, ch, 0, 1);
            serialize_key_event(&kev, false, false, &mut pending, &mut buf);
        }
        assert_eq!(
            buf,
            b"\x1b[81;16;128640;1;0;1_\x1b[81;16;128640;0;0;1_".as_slice()
        );
        let events = Decoder::new(DecoderFlags::empty()).parse(&buf);
        assert_eq!(events.len(), 2, "{events:?}");
        for event in &events {
            assert_eq!(event.as_key().unwrap().code, KeyCode::Char('🚀'));
        }
    }

    #[test]
    fn key_event_non_vt_text_press_ends_pending_high_surrogate() {
        let mut buf = Vec::new();
        let mut pending = [None, None];
        for ch in [0xD83D, b'a' as u16, 0xDE80] {
            let kev = key_record(true, 0, 0, ch, 0, 1);
            serialize_key_event(&kev, false, false, &mut pending, &mut buf);
        }
        assert_eq!(buf, b"a");
        assert_eq!(pending, [None, None]);
    }

    fn mouse_record(x: i16, y: i16, buttons: u32, cks: u32, flags: u32) -> MouseRecord {
        MouseRecord {
            x,
            y,
            buttons,
            control_keys: cks,
            flags,
        }
    }

    #[test]
    fn mouse_event_left_click_press() {
        let mut buf = Vec::new();
        let mut last = 0u32;
        let mev = mouse_record(4, 9, 0b0000_0001, 0, 0);
        serialize_mouse_event(&mev, &mut last, &mut buf);
        // SGR mouse: CSI < cb ; x+1 ; y+1 M
        assert_eq!(buf, b"\x1b[<0;5;10M");
        assert_eq!(last, 0b0000_0001);
    }

    #[test]
    fn mouse_event_left_click_release() {
        let mut buf = Vec::new();
        let mut last = 0b0000_0001u32;
        let mev = mouse_record(4, 9, 0, 0, 0);
        serialize_mouse_event(&mev, &mut last, &mut buf);
        assert_eq!(buf, b"\x1b[<0;5;10m");
    }

    #[test]
    fn mouse_event_move_sets_move_bit() {
        let mut buf = Vec::new();
        let mut last = 0u32;
        let mev = mouse_record(0, 0, 0, 0, MOUSE_MOVED);
        serialize_mouse_event(&mev, &mut last, &mut buf);
        // No button change so nothing emitted (cb is None).
        assert!(buf.is_empty());

        // Move while left button held: cb = 0 | 32 = 32.
        let mev = mouse_record(2, 3, 0b0000_0001, 0, MOUSE_MOVED);
        let mut last = 0b0000_0001u32;
        serialize_mouse_event(&mev, &mut last, &mut buf);
        assert_eq!(buf, b"\x1b[<32;3;4M");
    }

    #[test]
    fn mouse_event_wheel_up_and_down() {
        let mut buf = Vec::new();
        let mut last = 0u32;
        // Wheel up: +delta in the high word.
        let mev = mouse_record(0, 0, 0x0078_0000, 0, MOUSE_WHEELED);
        serialize_mouse_event(&mev, &mut last, &mut buf);
        assert_eq!(buf, b"\x1b[<64;1;1M");

        buf.clear();
        let mut last = 0u32;
        // Wheel down: -delta.
        let mev = mouse_record(0, 0, 0xFF88_0000, 0, MOUSE_WHEELED);
        serialize_mouse_event(&mev, &mut last, &mut buf);
        assert_eq!(buf, b"\x1b[<65;1;1M");
    }

    #[test]
    fn mouse_event_modifiers_set_bits() {
        let mut buf = Vec::new();
        let mut last = 0u32;
        // Left-click + Shift + Ctrl => cb = 0 | 4 | 16 = 20.
        let mev = mouse_record(0, 0, 0b0000_0001, SHIFT_PRESSED | LEFT_CTRL_PRESSED, 0);
        serialize_mouse_event(&mev, &mut last, &mut buf);
        assert_eq!(buf, b"\x1b[<20;1;1M");
    }

    #[cfg(unix)]
    #[test]
    fn resize_records_bypass_a_bracketed_paste() {
        let (reader, _writer) = std::io::pipe().unwrap();
        let mut source = EventSource::new(reader).unwrap();
        source.console.set_vt_input(true);
        let key = |ch| ConsoleRecord::Key(key_record(true, 0, 0, ch, 0, 1));
        let resize = ConsoleRecord::Resize {
            rows: 40,
            cols: 120,
        };
        let mut records: Vec<_> = "\x1b[200~ab".encode_utf16().map(key).collect();
        // The second record has the same size, so it produces no event.
        records.extend([resize, resize]);
        records.extend("cd\x1b[201~".encode_utf16().map(key));
        source.feed_console_records(records, Instant::now());

        let mut payload = Vec::new();
        let mut resizes = Vec::new();
        let mut paste_open = false;
        while let Some(event) = source.try_read() {
            match event {
                Event::PasteStart => paste_open = true,
                Event::PasteChunk(chunk) => payload.extend(chunk),
                Event::PasteEnd { complete: true } => paste_open = false,
                Event::Resize(size) => resizes.push((paste_open, size.row, size.col)),
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert_eq!(payload, b"abcd");
        assert_eq!(resizes, [(true, 40, 120)]);
    }

    #[test]
    fn focus_records_become_focus_events() {
        let mut console = ConsoleInput::default();
        let mut buf = Vec::new();
        assert!(matches!(
            console.translate(&ConsoleRecord::Focus(true), false, &mut buf),
            Some(Event::FocusIn)
        ));
        assert!(matches!(
            console.translate(&ConsoleRecord::Focus(false), false, &mut buf),
            Some(Event::FocusOut)
        ));
        assert!(buf.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn native_paste_keeps_text_and_out_of_band_records_apart() {
        let (reader, _writer) = std::io::pipe().unwrap();
        let mut source = EventSource::new(reader).unwrap();
        source.apply_vt_input(false);
        let text = |s: &str| -> Vec<ConsoleRecord> {
            s.encode_utf16()
                .flat_map(|ch| {
                    [true, false].map(|down| ConsoleRecord::Key(key_record(down, 0, 0, ch, 0, 1)))
                })
                .collect()
        };
        let mut records = text("\x1b[200~hé");
        // The emoji halves come from VK_PACKET records with releases between them.
        for (key_down, ch) in [
            (true, 0xD83D),
            (false, 0xD83D),
            (true, 0xDE80),
            (false, 0xDE80),
        ] {
            records.push(ConsoleRecord::Key(key_record(key_down, 0xE7, 0, ch, 0, 1)));
        }
        records.push(ConsoleRecord::Resize { rows: 30, cols: 90 });
        records.push(ConsoleRecord::Focus(false));
        records.extend(text("日"));
        records.push(ConsoleRecord::Focus(true));
        records.extend(text("!\x1b[201~"));
        source.feed_console_records(records, Instant::now());

        let mut payload = Vec::new();
        let mut others = Vec::new();
        let mut paste_open = false;
        while let Some(event) = source.try_read() {
            match event {
                Event::PasteStart => paste_open = true,
                Event::PasteChunk(chunk) => payload.extend(chunk),
                Event::PasteEnd { complete: true } => paste_open = false,
                Event::Resize(size) => others.push(format!("{paste_open} resize {}", size.col)),
                Event::FocusIn => others.push(format!("{paste_open} in")),
                Event::FocusOut => others.push(format!("{paste_open} out")),
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert!(!paste_open);
        assert_eq!(payload, "hé🚀日!".as_bytes());
        assert_eq!(others, ["true resize 90", "true out", "true in"]);
    }

    #[cfg(unix)]
    fn drain_events<R: Input>(source: &mut EventSource<R>) -> Vec<String> {
        let mut events = Vec::new();
        while let Some(event) = source.try_read() {
            events.push(match event {
                Event::KeyPress(key) => format!("{:?} {:?}", key.code, key.modifiers),
                Event::Resize(size) => format!("resize {}", size.col),
                other => format!("{other:?}"),
            });
        }
        events
    }

    #[cfg(unix)]
    fn source_with_vt_input(vt_input: bool) -> EventSource<std::io::PipeReader> {
        let (reader, _writer) = std::io::pipe().unwrap();
        let mut source = EventSource::new(reader).unwrap();
        source.apply_vt_input(vt_input);
        source
    }

    #[cfg(unix)]
    fn text_records(s: &str) -> Vec<ConsoleRecord> {
        s.encode_utf16()
            .map(|ch| ConsoleRecord::Key(key_record(true, 0, 0, ch, 0, 1)))
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn resize_after_escape_waits_for_the_escape_token() {
        let resize = ConsoleRecord::Resize { rows: 30, cols: 90 };

        // A later record in the same batch continues the Escape.
        let mut source = source_with_vt_input(true);
        let mut records = text_records("\x1b");
        records.push(resize);
        records.extend(text_records("a"));
        source.feed_console_records(records, Instant::now());
        assert_eq!(
            drain_events(&mut source),
            ["Char('a') KeyModifiers(ALT)", "resize 90"]
        );

        // Without a continuation, the Escape timeout resolves the Escape first.
        let mut source = source_with_vt_input(true);
        let mut records = text_records("\x1b");
        records.push(resize);
        source.feed_console_records(records, Instant::now());
        assert_eq!(drain_events(&mut source), Vec::<String>::new());
        source.expire_partial();
        source.feed_console_records(text_records("a"), Instant::now());
        assert_eq!(
            drain_events(&mut source),
            [
                "Escape KeyModifiers(0x0)",
                "resize 90",
                "Char('a') KeyModifiers(0x0)"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn resize_between_escape_and_its_sequence_keeps_the_sequence() {
        let mut source = source_with_vt_input(true);
        let mut records = text_records("\x1b");
        records.push(ConsoleRecord::Resize { rows: 30, cols: 90 });
        records.extend(text_records("[Ab"));
        source.feed_console_records(records, Instant::now());
        assert_eq!(
            drain_events(&mut source),
            [
                "Up KeyModifiers(0x0)",
                "resize 90",
                "Char('b') KeyModifiers(0x0)"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn resize_waits_for_a_sequence_split_across_batches() {
        let mut source = source_with_vt_input(true);
        source.feed_console_records(text_records("\x1b[1;5"), Instant::now());
        let mut records = vec![ConsoleRecord::Resize { rows: 30, cols: 90 }];
        records.extend(text_records("Ab"));
        source.feed_console_records(records, Instant::now());
        assert_eq!(
            drain_events(&mut source),
            [
                "Up KeyModifiers(CTRL)",
                "resize 90",
                "Char('b') KeyModifiers(0x0)"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn resize_goes_out_when_the_pending_sequence_falls_back() {
        // A native key packet interrupts the partial sequence. The resize goes
        // out after the fallback events of that sequence, before the key.
        let mut source = source_with_vt_input(false);
        source.feed_console_records(text_records("\x1b[1;5"), Instant::now());
        source.feed_console_records(
            [
                ConsoleRecord::Resize { rows: 30, cols: 90 },
                ConsoleRecord::Key(key_record(true, 0x41, 0x1E, u16::from(b'a'), 0, 1)),
                ConsoleRecord::Key(key_record(true, 0x42, 0x30, u16::from(b'b'), 0, 1)),
            ],
            Instant::now(),
        );
        let events = drain_events(&mut source);
        let resize = events.iter().position(|e| e == "resize 90").unwrap();
        assert_eq!(
            &events[resize..],
            [
                "resize 90",
                "Char('a') KeyModifiers(0x0)",
                "Char('b') KeyModifiers(0x0)"
            ],
            "{events:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn focus_inside_a_split_paste_opener_keeps_the_paste() {
        let mut source = source_with_vt_input(true);
        let mut records = text_records("\x1b");
        records.push(ConsoleRecord::Focus(true));
        records.extend(text_records("[200~hi\x1b[201~"));
        source.feed_console_records(records, Instant::now());
        let mut events = Vec::new();
        let mut payload = Vec::new();
        while let Some(event) = source.try_read() {
            match event {
                Event::PasteChunk(chunk) => payload.extend(chunk),
                other => events.push(other),
            }
        }
        assert_eq!(
            events,
            [
                Event::PasteStart,
                Event::FocusIn,
                Event::PasteEnd { complete: true }
            ]
        );
        assert_eq!(payload, b"hi");
    }

    #[cfg(unix)]
    #[test]
    fn native_paste_of_ordinary_keys_keeps_only_their_text() {
        let (reader, _writer) = std::io::pipe().unwrap();
        let mut source = EventSource::new(reader).unwrap();
        source.apply_vt_input(false);
        let text = |s: &str| -> Vec<ConsoleRecord> {
            s.encode_utf16()
                .map(|ch| ConsoleRecord::Key(key_record(true, 0, 0, ch, 0, 1)))
                .collect()
        };
        // Windows Terminal types pasted text with ordinary virtual keys.
        let mut records = text("\x1b[200~");
        for (key_down, vk, ch, rep) in [
            (true, 0x48, u16::from(b'h'), 1),
            (false, 0x48, u16::from(b'h'), 1),
            (true, 0x10, 0, 1),
            (true, 0x31, u16::from(b'!'), 2),
            (false, 0x31, u16::from(b'!'), 1),
            (false, 0x10, 0, 1),
            (true, 0xE7, 0xD83D, 2),
            (false, 0xE7, 0xD83D, 2),
            (true, 0xE7, 0xDE80, 2),
            (false, 0xE7, 0xDE80, 2),
        ] {
            records.push(ConsoleRecord::Key(key_record(key_down, vk, 0, ch, 0, rep)));
        }
        records.extend(text("\x1b[201~"));
        source.feed_console_records(records, Instant::now());

        let mut payload = Vec::new();
        let mut chunks = 0;
        let mut ended = false;
        while let Some(event) = source.try_read() {
            match event {
                Event::PasteStart => {}
                Event::PasteChunk(chunk) => {
                    chunks += 1;
                    payload.extend(chunk);
                }
                Event::PasteEnd { complete: true } => ended = true,
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert!(ended);
        assert_eq!(payload, "h!!🚀🚀".as_bytes());
        // The records between the markers decode together.
        assert_eq!(chunks, 1);
    }

    #[cfg(unix)]
    #[test]
    fn native_packets_outside_a_paste_keep_releases_and_repeats() {
        use crate::event::KeyCode;

        let (reader, _writer) = std::io::pipe().unwrap();
        let mut source = EventSource::new(reader).unwrap();
        source.apply_vt_input(false);
        let records = [
            (true, 0xE9),
            (false, 0xE9),
            (true, 0xD83D),
            (true, 0xDE80),
            (false, 0xD83D),
            (false, 0xDE80),
        ]
        .map(|(key_down, ch)| {
            let rep = if key_down { 2 } else { 1 };
            ConsoleRecord::Key(key_record(key_down, 0xE7, 0, ch, 0, rep))
        });
        source.feed_console_records(records, Instant::now());

        let mut events = Vec::new();
        while let Some(event) = source.try_read() {
            let kind = match &event {
                Event::KeyPress(key) if key.repeat => "repeat",
                Event::KeyPress(_) => "press",
                Event::KeyRelease(_) => "release",
                other => panic!("unexpected event: {other:?}"),
            };
            let key = event.as_key().unwrap();
            let KeyCode::Char(c) = key.code else {
                panic!("unexpected key: {key:?}");
            };
            events.push(format!("{kind} {c}"));
        }
        assert_eq!(
            events,
            [
                "press é",
                "repeat é",
                "release é",
                "press 🚀",
                "repeat 🚀",
                "release 🚀"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn vt_input_changes_reset_decoder_surrogates() {
        use crate::event::KeyCode;

        let (reader, _writer) = std::io::pipe().unwrap();
        let mut source = EventSource::new(reader).unwrap();
        source.apply_vt_input(false);
        // A terminal's win32-input packet leaves a high half in the decoder.
        source.feed_ready_bytes(b"\x1b[0;0;55357;1;0;1_", Instant::now());
        source.apply_vt_input(true);
        source.apply_vt_input(false);
        source.feed_ready_bytes(b"\x1b[0;0;56960;1;0;1_", Instant::now());
        let key = source.try_read().unwrap();
        assert_eq!(key.as_key().unwrap().code, KeyCode::Char('\u{fffd}'));
        assert!(source.try_read().is_none());
    }

    /// End-to-end Windows paste pipeline: simulate the KEY_EVENT_RECORD
    /// stream a VT-input-mode console produces when the user pastes
    /// text containing characters from each UTF-8 length class —
    /// ASCII, two-byte (Latin-1 supplement), three-byte (BMP CJK), and
    /// four-byte (supplementary, delivered as a UTF-16 surrogate pair).
    ///
    /// The bytes from `serialize_key_event` are fed to the same
    /// `Decoder` used by the source, and the `PasteChunk` payloads
    /// must reassemble to the exact original Unicode bytes — no
    /// `U+FFFD` substitution, no surrogate leakage, no dropped
    /// codepoints.
    #[test]
    fn windows_paste_pipeline_preserves_unicode_round_trip() {
        let body = "héllo 日本 😀 world";
        let mut pending = [None, None];
        let mut bytes = Vec::new();

        // Helper: append every UTF-16 code unit of `s` as one KEY_EVENT
        // record (key-down), matching what ReadConsoleInputW emits.
        let feed = |s: &str, out: &mut Vec<u8>, pending: &mut [Option<u16>; 2]| {
            for unit in s.encode_utf16() {
                let kev = key_record(true, 0, 0, unit, 0, 1);
                serialize_key_event(&kev, true, false, pending, out);
            }
        };

        feed("\x1b[200~", &mut bytes, &mut pending);
        feed(body, &mut bytes, &mut pending);
        feed("\x1b[201~", &mut bytes, &mut pending);

        // Sanity check: the serializer emitted exactly the UTF-8 of the
        // wire (bracket markers + body) without surrogate fragments.
        let mut expected = Vec::new();
        expected.extend_from_slice(b"\x1b[200~");
        expected.extend_from_slice(body.as_bytes());
        expected.extend_from_slice(b"\x1b[201~");
        assert_eq!(bytes, expected);

        // Drive the decoder and reassemble.
        let mut decoder = Decoder::new(DecoderFlags::empty());
        let events = decoder.parse(&bytes);
        assert!(matches!(events.first(), Some(Event::PasteStart)));
        assert!(matches!(
            events.last(),
            Some(Event::PasteEnd { complete: true })
        ));

        let mut assembled = Vec::new();
        for ev in &events {
            if let Event::PasteChunk(b) = ev {
                assembled.extend_from_slice(b);
            }
        }
        assert_eq!(assembled, body.as_bytes());
    }

    /// Same as the round-trip test above, but the paste body is split
    /// across two decoder calls. A 4-byte emoji (a UTF-16 surrogate pair)
    /// is kept whole inside the first chunk, and the rest of the body is
    /// fed in a second call. Even when assembled from two separate decoder
    /// calls, the paste must equal the original.
    #[test]
    fn windows_paste_pipeline_chunked_feed_preserves_emoji() {
        let body = "ok 😀 done";
        let mut pending = [None, None];
        let mut prefix = Vec::new();
        let mut suffix = Vec::new();

        // Emit `\x1b[200~ok ` into prefix.
        for unit in "\x1b[200~ok ".encode_utf16() {
            let kev = key_record(true, 0, 0, unit, 0, 1);
            serialize_key_event(&kev, true, false, &mut pending, &mut prefix);
        }
        // Emit the emoji's surrogate pair into prefix (so the high
        // surrogate is buffered and the low surrogate flushes the full
        // UTF-8 sequence in one shot).
        for unit in "😀".encode_utf16() {
            let kev = key_record(true, 0, 0, unit, 0, 1);
            serialize_key_event(&kev, true, false, &mut pending, &mut prefix);
        }
        // Emit the rest into suffix.
        for unit in " done\x1b[201~".encode_utf16() {
            let kev = key_record(true, 0, 0, unit, 0, 1);
            serialize_key_event(&kev, true, false, &mut pending, &mut suffix);
        }

        let mut decoder = Decoder::new(DecoderFlags::empty());
        let mut events = decoder.parse(&prefix);
        events.extend(decoder.parse(&suffix));
        assert!(matches!(events.first(), Some(Event::PasteStart)));
        assert!(matches!(
            events.last(),
            Some(Event::PasteEnd { complete: true })
        ));

        let mut assembled = Vec::new();
        for ev in &events {
            if let Event::PasteChunk(b) = ev {
                assembled.extend_from_slice(b);
            }
        }
        assert_eq!(assembled, body.as_bytes());
    }
}
