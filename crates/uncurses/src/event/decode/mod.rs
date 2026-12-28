//! Byte-stream decoder for terminal events.
//!
//! ## Purpose
//!
//! [`Decoder`] translates terminal input bytes into [`Event`] values. It knows
//! the byte grammar for C0 controls, UTF-8 characters, 7-bit and 8-bit escape
//! sequence introducers, bracketed paste, mouse protocols, keyboard extensions,
//! terminal query replies, and Windows input-mode packets.
//!
//! ```text
//! bytes ──▶ ground byte dispatch
//!   │        ├─ UTF-8 / C0 controls ─────▶ KeyPress
//!   │        └─ ESC or C1 introducer ─┬──▶ CSI / SS3 / OSC / DCS / APC
//!   │                                  └──▶ Alt-key or pending ESC
//!   └─ paste mode ───────────────────────▶ PasteChunk … PasteEnd
//! ```
//!
//! ## Key types
//!
//! * [`Decoder`] owns the state that must survive across feeds: an internal
//!   buffer for [`Decoder::parse`], bracketed-paste state, queued multi-event
//!   expansions, UTF-8 mouse mode, and Windows surrogate/modifier state.
//! * [`DecoderFlags`] selects a few ambiguous legacy interpretations such as
//!   Tab versus `Ctrl+i` and Backspace versus Delete.
//! * [`Event`] carries the decoded result; unknown sequences are preserved as
//!   [`Event::Unknown`], and long unknown strings stream as `String*` events,
//!   instead of being silently dropped.
//!
//! ## APIs
//!
//! [`EventSource`](crate::event::EventSource) owns the byte buffer and calls
//! [`Decoder::parse_one_run`] to transfer compact repeat runs.
//! Tests also use [`Decoder::parse`] for buffered feeds and
//! [`Decoder::parse_one`] for individual event delivery.
//!
//! ## Gotchas
//!
//! Escape-timeout policy is intentionally outside the normal parse path. A lone
//! `ESC` or incomplete C1 introducer returns incomplete until the caller decides
//! the deadline has expired, then calls [`Decoder::drain`] or the source-internal
//! expiry path. During bracketed paste, timeout disambiguation is suspended and
//! bytes are streamed as raw [`Event::PasteChunk`] payloads.
//! Once bytes follow a string introducer, the decoder keeps the body out of
//! Escape-timeout fallback. Another Escape sequence interrupts it, while a
//! trailing Escape waits for the next byte to distinguish a terminator.
use super::key::{Key, KeyCode, KeyModifiers};
mod apc;
// Benches need the test harness `#[bench]` runs under; without it the
// functions are stripped and only their helpers would remain.
#[cfg(all(uncurses_bench, test))]
mod bench;
mod csi;
mod dcs;
mod escape;
mod flags;
mod kitty;
mod osc;
mod paste;
mod result;
mod sos_pm;
mod ss3;
mod strings;
mod utf8;
mod util;
mod win32;
use super::queue::{EventQueue, EventRun};
use super::{Event, SequenceKind};
pub use flags::DecoderFlags;
use result::ParseResult;
pub(crate) use util::{STRING_BUFFER_LEN, is_c1_introducer};
use win32::Win32State;

/// Escape ambiguity at the head of the source's pending bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EscapeState {
    None,
    Lone,
    Pending,
    Prefix,
}

/// Stateful byte parser that produces [`Event`] values.
///
/// `Decoder` can either own its pending bytes through [`Decoder::parse`] or be
/// driven by an external buffer through [`Decoder::parse_one`]. It tracks state
/// that is meaningful across calls: bracketed paste mode, pending events from a
/// sequence that expands to several events, UTF-8 mouse mode, and Windows input
/// surrogate/modifier state.
///
/// The decoder does not perform I/O and does not implement wall-clock timeout
/// policy by itself. Callers that need Escape-key disambiguation must call
/// [`Decoder::drain`] or use [`EventSource`](crate::event::EventSource), which
/// applies the timeout around [`Decoder::parse_one`].
pub struct Decoder {
    #[cfg(test)]
    buf: Vec<u8>,
    /// Decoder behavior flags (disambiguation toggles for legacy keys).
    pub(super) flags: DecoderFlags,
    backspace_mode: bool,
    /// True while we are between `Event::PasteStart` and `Event::PasteEnd`.
    pub(super) in_paste: bool,
    /// The clipboard reply or unknown string whose body is streaming.
    stream: Option<strings::Stream>,
    waiting_for_terminator: bool,
    /// When `true`, raw mouse coordinates after `CSI M` are decoded as UTF-8
    /// codepoints (mode 1005) instead of single bytes.
    utf8_mouse: bool,
    /// When `true`, the parse loop treats any `ParseResult::Incomplete` as a
    /// timed-out partial sequence and resolves it to best-effort events
    /// (typically a bare Escape key followed by the remaining bytes).
    expired: bool,
    escape_state: EscapeState,
    /// Escape prefixes removed from the source buffer while their inner
    /// sequence remains incomplete.
    escape_prefixes: usize,
    /// An expired prefix was emitted while its inner sequence remained pending.
    separated_sequence: bool,
    /// Compact runs drained before consuming new input bytes.
    pub(super) pending: EventQueue,
    /// Windows modifier and surrogate state, updated only for accepted input.
    win32: Win32State,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new(DecoderFlags::empty())
    }
}

impl Decoder {
    /// Construct a decoder with the given behavior flags.
    ///
    /// `flags` chooses the preferred interpretation for a few ambiguous legacy
    /// input bytes. The decoder starts outside paste mode, with UTF-8 mouse mode
    /// disabled and no buffered input. Construction allocates the internal
    /// `parse` buffer but performs no I/O and never panics.
    pub fn new(flags: DecoderFlags) -> Self {
        Self {
            #[cfg(test)]
            buf: Vec::with_capacity(256),
            flags,
            backspace_mode: false,
            in_paste: false,
            stream: None,
            waiting_for_terminator: false,
            utf8_mouse: false,
            expired: false,
            escape_state: EscapeState::None,
            escape_prefixes: 0,
            separated_sequence: false,
            pending: EventQueue::default(),
            win32: Win32State::default(),
        }
    }

    /// Return `true` when events of consumed input wait to be returned.
    #[cfg(any(windows, test))]
    pub(crate) fn has_queued_events(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Returns `true` when the parser holds an unfinished escape sequence
    /// (a buffered partial input that begins with `ESC` or with one of the
    /// 8-bit C1 sequence introducers, and is not part of an active bracketed
    /// paste or a string body).
    ///
    /// Callers can use this to drive an escape-sequence timeout: if no
    /// further bytes arrive before the timeout elapses, call
    /// [`Decoder::drain`] to resolve the partial sequence.
    #[cfg(test)]
    pub(crate) fn has_pending(&self) -> bool {
        if self.buf.is_empty() || self.in_paste || self.waiting_for_terminator() {
            return false;
        }
        let b0 = self.buf[0];
        b0 == 0x1b || is_c1_introducer(b0)
    }

    /// Force-drain any buffered partial escape sequence as best-effort events.
    ///
    /// A leading `ESC` byte resolves to whichever key
    /// [`DecoderFlags::CTRL_OPEN_BRACKET`] says it is, the same answer the
    /// source's timeout path gives; the remaining bytes are then re-parsed
    /// normally. An ambiguous two-byte introducer such as `ESC '['` resolves
    /// to an Alt-modified key.
    ///
    /// Bracketed paste and string bodies wait for their terminators.
    #[cfg(test)]
    pub(crate) fn drain(&mut self) -> Vec<Event> {
        if self.in_paste || self.buf.is_empty() {
            return Vec::new();
        }
        self.expired = true;
        let events = self.parse(&[]);
        self.expired = false;
        events
    }

    /// Choose a different reading for the ambiguous legacy keys.
    ///
    /// Buffered input is left alone: the flags decide how a byte is named,
    /// not how it is framed, so a sequence half-read keeps being read.
    pub fn set_flags(&mut self, flags: DecoderFlags) {
        self.flags = flags;
    }

    /// The reading currently chosen for the ambiguous legacy keys.
    pub fn flags(&self) -> DecoderFlags {
        self.flags
    }

    /// Return the current Backarrow mode. Reset (`false`) is the default.
    pub fn backspace_mode(&self) -> bool {
        self.backspace_mode
    }

    /// Select the Backarrow mode used for future legacy key decoding.
    pub fn set_backspace_mode(&mut self, enabled: bool) {
        self.backspace_mode = enabled;
    }

    /// Enable or disable UTF-8 mouse decoding (xterm mode 1005).
    ///
    /// When enabled, X10-style `CSI M` mouse reports read their three values as
    /// UTF-8 codepoints instead of raw bytes. This setting only affects future
    /// parses and does not modify already-buffered bytes.
    #[cfg(test)]
    pub(crate) fn set_utf8_mouse(&mut self, enabled: bool) {
        self.utf8_mouse = enabled;
    }

    /// Slice-driven parse — pulls **one** event from `data` and returns
    /// `(consumed, event)`.
    ///
    /// * `(n, Some(event))` — `event` was decoded; the caller should
    ///   advance its buffer past the first `n` bytes.
    /// * `(0, None)` — the buffer holds a partial sequence; the caller
    ///   should keep the bytes and retry after reading more input.
    /// * `(n, None)` with `n > 0` — `n` bytes were consumed but produced
    ///   no user-facing event (e.g. an invalid CSI intermediate byte or a
    ///   malformed UTF-8 byte).
    ///
    /// The parser does **not** retain `data` between calls. Any unconsumed
    /// bytes remain the caller's responsibility. Inside a bracketed
    /// paste, paste content streams as [`Event::PasteChunk`] — large
    /// pastes split across multiple calls naturally. OSC 52 replies similarly
    /// stream as [`Event::ClipboardStart`], [`Event::ClipboardChunk`], and
    /// [`Event::ClipboardEnd`].
    ///
    /// Escape-sequence timeout is **not** handled here; if `data`
    /// begins with `0x1B` and no continuation byte is available, this
    /// returns `(0, None)`. The caller (typically an `EventSource`)
    /// must apply its own timeout policy and synthesise a bare
    /// [`KeyCode::Escape`] when desired.
    #[cfg(test)]
    pub fn parse_one(&mut self, data: &[u8]) -> (usize, Option<Event>) {
        let (consumed, run) = self.parse_one_run(data);
        let event = run.map(|run| {
            let (event, rest) = run.take_first();
            if let Some(rest) = rest {
                self.pending.push_front_run(rest);
            }
            event
        });
        (consumed, event)
    }

    /// Transfer a compact run to the source without expanding its repeats.
    pub(super) fn parse_one_run(&mut self, data: &[u8]) -> (usize, Option<EventRun>) {
        self.waiting_for_terminator = false;
        self.escape_state = EscapeState::None;
        if let Some(run) = self.pending.pop_run() {
            return (0, Some(run));
        }
        if data.is_empty() {
            return (0, None);
        }

        if self.in_paste {
            let (consumed, event) = self.parse_paste_chunk(data);
            return (consumed, event.map(|event| EventRun::new(event, 1)));
        }
        if let Some(stream) = self.stream {
            let (consumed, event) = self.parse_stream_chunk(data, stream);
            return (consumed, event.map(|event| EventRun::new(event, 1)));
        }
        let mut result = match data[0] {
            b @ 0x20..=0x7e if self.escape_prefixes == 0 => {
                // Printable ASCII is one key per byte under every flag, so
                // it skips the general dispatch.
                self.separated_sequence = false;
                let key = Event::KeyPress(printable_key(b));
                return (1, Some(EventRun::new(key, 1)));
            }
            0x1b => self.parse_escape(data),
            _ => self.try_parse(data),
        };
        if matches!(result, ParseResult::IncompletePrefixed) {
            let prefixes = data.iter().take_while(|&&byte| byte == 0x1b).count() - 1;
            if prefixes == 0 {
                // One Escape before a partial UTF-8 character. The Escape deadline
                // resolves it if the character never completes.
                self.escape_state = EscapeState::Pending;
                return (0, None);
            }
            self.escape_prefixes += prefixes;
            return (prefixes, None);
        }
        for _ in 0..self.escape_prefixes {
            result = self.prefix_escape(result);
        }

        match result {
            ParseResult::Event(event, consumed) => {
                let consumed = self.consume_escape_prefixes(consumed);
                if matches!(event, Event::PasteStart) {
                    self.in_paste = true;
                }
                self.begin_stream(&event);
                (consumed, Some(EventRun::new(event, 1)))
            }
            ParseResult::Pair(first, second, consumed) => {
                let consumed = self.consume_escape_prefixes(consumed);
                self.pending.push_back(second);
                (consumed, Some(EventRun::new(first, 1)))
            }
            ParseResult::Win32(input, consumed) => {
                let consumed = self.consume_escape_prefixes(consumed);
                (consumed, self.accept_win32(input))
            }
            ParseResult::Incomplete => {
                if data[0] == 0x1b || is_c1_introducer(data[0]) {
                    self.escape_state = EscapeState::Pending;
                }
                (0, None)
            }
            ParseResult::IncompleteEscape => {
                self.escape_state = if data.len() == 1 && self.escape_prefixes == 0 {
                    EscapeState::Lone
                } else {
                    EscapeState::Pending
                };
                (0, None)
            }
            ParseResult::IncompletePrefixed => {
                self.escape_state = EscapeState::Prefix;
                (0, None)
            }
            ParseResult::IncompleteString => {
                self.waiting_for_terminator = true;
                (0, None)
            }
            ParseResult::None(consumed) => {
                let consumed = self.consume_escape_prefixes(consumed);
                if consumed > 0 {
                    (consumed, None)
                } else {
                    let event = Event::Unknown {
                        kind: SequenceKind::Raw,
                        bytes: data[..1].to_vec(),
                    };
                    (1, Some(EventRun::new(event, 1)))
                }
            }
        }
    }

    /// `true` while the decoder is between `PasteStart` and `PasteEnd`.
    /// Useful for embedders implementing their own watchdog or
    /// idle-timeout policy on top of `EventSource`.
    pub fn in_paste(&self) -> bool {
        self.in_paste
    }

    pub(crate) fn waiting_for_terminator(&self) -> bool {
        self.waiting_for_terminator || self.stream.is_some()
    }

    pub(crate) fn escape_timeout_pending(&self) -> bool {
        self.escape_state != EscapeState::None
    }

    pub(crate) fn lone_escape_pending(&self) -> bool {
        self.escape_state == EscapeState::Lone
    }

    pub(crate) fn escape_before_sequence(&self) -> bool {
        self.escape_state == EscapeState::Prefix
    }

    fn consume_escape_prefixes(&mut self, consumed: usize) -> usize {
        let prefixes = consumed.min(self.escape_prefixes);
        self.escape_prefixes -= prefixes;
        let consumed = consumed - prefixes;
        if consumed > 0 {
            self.separated_sequence = false;
        }
        consumed
    }

    pub(crate) fn separated_sequence_pending(&self) -> bool {
        self.separated_sequence && self.escape_timeout_pending()
    }

    pub(crate) fn clear_escape_state(&mut self) {
        self.escape_state = EscapeState::None;
        self.escape_prefixes = 0;
        self.separated_sequence = false;
        self.waiting_for_terminator = false;
    }

    /// Force-exit bracketed paste mode. If the decoder was inside a
    /// paste, the flag is cleared and `Some(Event::PasteEnd { complete: false })` is
    /// returned for the caller to enqueue. Returns `None` when the
    /// decoder was not in paste.
    ///
    /// Intended as an escape hatch for callers detecting a stuck
    /// paste (e.g. a malformed stream that never sent the terminator)
    /// or applying their own size cap / cooldown policy.
    pub fn end_paste(&mut self) -> Option<Event> {
        if self.in_paste {
            self.in_paste = false;
            Some(Event::PasteEnd { complete: false })
        } else {
            None
        }
    }

    /// Toggle the escape-timeout flag. When `true`, the decoder
    /// commits buffered partial escape sequences as best-effort key
    /// events instead of returning `Incomplete`. Embedders driving the
    /// decoder against an external buffer (e.g. [`crate::event::EventSource`])
    /// set this before draining once the escape deadline elapses.
    pub(crate) fn set_expired(&mut self, value: bool) {
        self.expired = value;
    }

    /// Synthesise the timeout fallback for a leading byte that the
    /// caller has decided cannot be a partial sequence anymore.
    ///
    /// `b0` must be either `0x1B` (bare Escape key) or an 8-bit
    /// C1 introducer (Ctrl+Alt fallback). Returns the synthesised
    /// event; the caller should advance its buffer by one byte.
    pub(crate) fn expire_leading(&self, b0: u8) -> Option<Event> {
        if b0 == 0x1b {
            Some(Event::KeyPress(self.lone_escape()))
        } else if is_c1_introducer(b0) {
            // 0x80..=0x9F → '@'..'_' (Ctrl+Alt+letter convention).
            // Lowercase ASCII letters so `normalize()` doesn't
            // synthesize an extra SHIFT modifier from the uppercase
            // form; ctrl is treated case-insensitively.
            let c = ((b0 - 0x40) as char).to_ascii_lowercase();
            Some(Event::KeyPress(
                Key::new(KeyCode::Char(c), KeyModifiers::CTRL | KeyModifiers::ALT).normalized(),
            ))
        } else {
            None
        }
    }

    /// What a lone `ESC` is, once nothing more is coming for it.
    ///
    /// `0x1b` is the Escape key and `ctrl+[` both, and
    /// [`CTRL_OPEN_BRACKET`](DecoderFlags::CTRL_OPEN_BRACKET) is how an
    /// application says which it wants. Said in one place because a byte
    /// resolves on more than one path, and a reader who asked for the Ctrl
    /// reading means it wherever the byte lands.
    pub(super) fn lone_escape(&self) -> Key {
        if self.flags.contains(DecoderFlags::CTRL_OPEN_BRACKET) {
            Key::new(KeyCode::Char('['), KeyModifiers::CTRL).normalized()
        } else {
            Key::new(KeyCode::Escape, KeyModifiers::empty()).normalized()
        }
    }

    /// Feed bytes into the decoder-owned buffer and return all complete events.
    ///
    /// Any incomplete prefix is retained inside the decoder for the next call.
    /// Complete sequences may produce several events, and bracketed paste bodies
    /// may produce one or more [`Event::PasteChunk`] values depending on feed
    /// boundaries. Passing an empty slice is valid and can drain events queued by
    /// a previous multi-event sequence.
    ///
    /// This method never panics for malformed terminal input; unknown or invalid
    /// bytes are surfaced as unknown events or skipped according to the parser's
    /// recovery rules.
    #[cfg(test)]
    pub(crate) fn parse(&mut self, data: &[u8]) -> Vec<Event> {
        self.buf.extend_from_slice(data);
        let mut events = Vec::new();

        loop {
            self.waiting_for_terminator = false;
            // Drain any events queued by previously-parsed sequences (e.g. a
            // win32-input-mode key with a repeat count greater than one)
            // before consuming new bytes.
            if let Some(evt) = self.pending.pop_front() {
                events.push(evt);
                continue;
            }
            if self.buf.is_empty() {
                break;
            }

            // While in bracketed paste, stream the bytes as PasteChunk
            // events. Assembly is the caller's responsibility.
            if self.in_paste {
                let mut scan = 0;
                let mut terminated = false;
                let mut hold_from: Option<usize> = None;
                while scan < self.buf.len() {
                    if self.buf[scan] != 0x1B {
                        scan += 1;
                        continue;
                    }
                    match self.try_parse(&self.buf[scan..]) {
                        ParseResult::Event(Event::PasteEnd { complete: true }, consumed) => {
                            if scan > 0 {
                                events.push(Event::PasteChunk(self.buf[..scan].to_vec()));
                            }
                            self.buf.drain(..scan + consumed);
                            self.in_paste = false;
                            events.push(Event::PasteEnd { complete: true });
                            terminated = true;
                            break;
                        }
                        ParseResult::Incomplete
                        | ParseResult::IncompleteEscape
                        | ParseResult::IncompletePrefixed
                        | ParseResult::IncompleteString => {
                            hold_from = Some(scan);
                            break;
                        }
                        ParseResult::Event(_, consumed)
                        | ParseResult::Pair(_, _, consumed)
                        | ParseResult::Win32(_, consumed) => {
                            scan += consumed.max(1);
                        }
                        ParseResult::None(consumed) => {
                            scan += consumed.max(1);
                        }
                    }
                }
                if terminated {
                    continue;
                }
                let take = hold_from.unwrap_or(self.buf.len());
                if take > 0 {
                    events.push(Event::PasteChunk(self.buf[..take].to_vec()));
                    self.buf.drain(..take);
                }
                break;
            }

            if let Some(stream) = self.stream {
                let bytes = std::mem::take(&mut self.buf);
                let (consumed, event) = self.parse_stream_chunk(&bytes, stream);
                self.buf = bytes;
                self.buf.drain(..consumed);
                if let Some(event) = event {
                    events.push(event);
                    continue;
                }
                break;
            }

            match self.try_parse(&self.buf) {
                ParseResult::Event(event, consumed) => {
                    let is_paste_start = matches!(event, Event::PasteStart);
                    self.begin_stream(&event);
                    events.push(event);
                    self.buf.drain(..consumed);
                    if is_paste_start {
                        self.in_paste = true;
                    }
                }
                ParseResult::Pair(first, second, consumed) => {
                    events.extend([first, second]);
                    self.buf.drain(..consumed);
                }
                ParseResult::Win32(input, consumed) => {
                    if let Some(run) = self.accept_win32(input) {
                        self.pending.push_front_run(run);
                    }
                    self.buf.drain(..consumed);
                }
                ParseResult::Incomplete
                | ParseResult::IncompleteEscape
                | ParseResult::IncompletePrefixed => {
                    if self.expired {
                        // Timeout reached: resolve the leading byte the way
                        // the source resolves one, so a partial sequence that
                        // expired here and one that expired there agree about
                        // what its `ESC` was. Anything with no key of its own
                        // is reported as Unknown, so no bytes are silently
                        // dropped.
                        let b0 = self.buf[0];
                        if let Some(event) = self.expire_leading(b0) {
                            events.push(event);
                            self.buf.drain(..1);
                            continue;
                        }
                        events.push(Event::Unknown {
                            kind: SequenceKind::Raw,
                            bytes: self.buf.clone(),
                        });
                        self.buf.clear();
                    }
                    break;
                }
                ParseResult::IncompleteString => {
                    self.waiting_for_terminator = true;
                    break;
                }
                ParseResult::None(consumed) => {
                    if consumed > 0 {
                        self.buf.drain(..consumed);
                    } else {
                        let byte = self.buf[0];
                        events.push(Event::Unknown {
                            kind: SequenceKind::Raw,
                            bytes: vec![byte],
                        });
                        self.buf.drain(..1);
                    }
                }
            }
        }

        events
    }

    fn try_parse(&self, buf: &[u8]) -> ParseResult {
        if buf.is_empty() {
            return ParseResult::Incomplete;
        }

        let key = match buf[0] {
            0x00 => {
                let code = if self.flags.contains(DecoderFlags::CTRL_AT) {
                    KeyCode::Char('@')
                } else {
                    KeyCode::Space
                };
                Key::new(code, KeyModifiers::CTRL)
            }
            0x08 if !self.flags.contains(DecoderFlags::CTRL_H)
                && (self.backspace_mode || self.flags.contains(DecoderFlags::CTRL_BACKSPACE)) =>
            {
                let modifiers = if self.backspace_mode {
                    KeyModifiers::empty()
                } else {
                    KeyModifiers::CTRL
                };
                Key::new(KeyCode::Backspace, modifiers)
            }
            0x09 if !self.flags.contains(DecoderFlags::CTRL_I) => {
                Key::new(KeyCode::Tab, KeyModifiers::empty())
            }
            0x0a if self.flags.contains(DecoderFlags::LF_IS_ENTER) => {
                Key::new(KeyCode::Enter, KeyModifiers::empty())
            }
            0x0d if !self.flags.contains(DecoderFlags::CTRL_M) => {
                Key::new(KeyCode::Enter, KeyModifiers::empty())
            }
            b @ 0x01..=0x1a => Key::new(KeyCode::Char((b - 1 + b'a') as char), KeyModifiers::CTRL),
            0x1b => return self.parse_escape(buf),
            // Ctrl+\, Ctrl+], Ctrl+^, Ctrl+_
            b @ 0x1c..=0x1f => Key::new(KeyCode::Char((b + 0x40) as char), KeyModifiers::CTRL),
            0x20 => Key::new(KeyCode::Space, KeyModifiers::empty()),
            0x7f => {
                let (code, modifiers) = if self.flags.contains(DecoderFlags::DEL_IS_DELETE) {
                    (KeyCode::Delete, KeyModifiers::empty())
                } else {
                    let modifiers = if self.backspace_mode {
                        KeyModifiers::CTRL
                    } else {
                        KeyModifiers::empty()
                    };
                    (KeyCode::Backspace, modifiers)
                };
                Key::new(code, modifiers)
            }
            // 8-bit C1 control codes that introduce a string/control sequence
            // (equivalent to their `ESC X` 7-bit forms).
            0x8f => return self.parse_ss3(buf),
            0x90 => return self.parse_dcs(buf),
            0x98 => return self.parse_sos_pm_apc(buf, b'X'),
            0x9b => return self.parse_csi(buf),
            0x9d => return self.parse_osc(buf),
            0x9e => return self.parse_sos_pm_apc(buf, b'^'),
            0x9f => return self.parse_apc(buf),
            // Remaining C1 control codes (0x80..=0x9F) — including a stray
            // ST (0x9C) — are encoded as Ctrl+Alt+<code - 0x40>. Lowercase
            // ASCII letters so `normalize()` does not synthesize SHIFT
            // from the uppercase form.
            b @ 0x80..=0x9f => {
                let c = ((b - 0x40) as char).to_ascii_lowercase();
                Key::new(KeyCode::Char(c), KeyModifiers::CTRL | KeyModifiers::ALT)
            }
            b if b >= 0x80 => return self.parse_utf8(buf),
            b => Key::new(KeyCode::Char(b as char), KeyModifiers::empty()),
        };
        ParseResult::Event(Event::KeyPress(key.normalized()), 1)
    }
}

/// The key `try_parse` decodes for a printable ASCII byte (`0x20..=0x7e`).
fn printable_key(byte: u8) -> Key {
    let code = if byte == b' ' {
        KeyCode::Space
    } else {
        KeyCode::Char(byte as char)
    };
    Key::new(code, KeyModifiers::empty()).normalized()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Size;

    fn unknown(kind: SequenceKind, bytes: &[u8]) -> Event {
        Event::Unknown {
            kind,
            bytes: bytes.to_vec(),
        }
    }

    #[test]
    fn kitty_modifier_order_applies_across_csi_key_forms_and_input_splits() {
        use crate::event::{Key, KeyCode, KeyModifiers};

        for (body, expected) in [
            (
                b"1;9D".as_slice(),
                Event::KeyPress(Key::new(KeyCode::Left, KeyModifiers::SUPER)),
            ),
            (
                b"3;17~",
                Event::KeyPress(Key::new(KeyCode::Delete, KeyModifiers::HYPER)),
            ),
            (
                b"1;33H",
                Event::KeyPress(Key::new(KeyCode::Home, KeyModifiers::META)),
            ),
            (
                b"27;9;97~",
                Event::KeyPress(Key::new(KeyCode::Char('a'), KeyModifiers::SUPER)),
            ),
            (
                b"27;33;97~",
                Event::KeyPress(Key::new(KeyCode::Char('a'), KeyModifiers::META)),
            ),
            (
                b"127;9u",
                Event::KeyPress(Key::new(KeyCode::Backspace, KeyModifiers::SUPER)),
            ),
            (
                b"127;33u",
                Event::KeyPress(Key::new(KeyCode::Backspace, KeyModifiers::META)),
            ),
            (
                b"1;257D",
                Event::KeyPress(Key::new(KeyCode::Left, KeyModifiers::empty())),
            ),
            (
                b"127;265u",
                Event::KeyPress(Key::new(KeyCode::Backspace, KeyModifiers::SUPER)),
            ),
            (
                b"13;65:2~",
                Event::KeyPress(Key {
                    repeat: true,
                    ..Key::new(KeyCode::F(3), KeyModifiers::CAPS_LOCK)
                }),
            ),
            (
                b"1;129:3P",
                Event::KeyRelease(Key::new(KeyCode::F(1), KeyModifiers::NUM_LOCK)),
            ),
            (
                b"3;256~",
                Event::KeyPress(Key::new(
                    KeyCode::Delete,
                    KeyModifiers::SHIFT
                        | KeyModifiers::ALT
                        | KeyModifiers::CTRL
                        | KeyModifiers::SUPER
                        | KeyModifiers::HYPER
                        | KeyModifiers::META
                        | KeyModifiers::CAPS_LOCK
                        | KeyModifiers::NUM_LOCK,
                )),
            ),
        ] {
            for prefix in [b"\x1b[".as_slice(), b"\x9b"] {
                let bytes = [prefix, body].concat();
                for split in 0..=bytes.len() {
                    let mut decoder = Decoder::default();
                    let mut events = decoder.parse(&bytes[..split]);
                    events.extend(decoder.parse(&bytes[split..]));
                    assert_eq!(events, vec![expected.clone()], "{bytes:?}, split {split}");
                    assert_eq!(
                        events[0].as_key().unwrap().modifiers,
                        expected.as_key().unwrap().modifiers,
                        "{bytes:?}, split {split}"
                    );
                    assert_eq!(
                        events[0].as_key().unwrap().repeat,
                        expected.as_key().unwrap().repeat,
                        "{bytes:?}, split {split}"
                    );
                }
            }
        }
    }

    #[test]
    fn ambiguous_f3_uses_kitty_modifier_order_and_keeps_cursor_report() {
        use crate::event::{KeyCode, KeyModifiers};

        let mut decoder = Decoder::default();
        let events = decoder.parse(b"\x1b[1;9R");
        assert_eq!(events.len(), 2);
        let key = events[0].as_key().unwrap();
        assert_eq!(key.code, KeyCode::F(3));
        assert_eq!(key.modifiers, KeyModifiers::SUPER);
        assert!(matches!(
            events[1],
            Event::CursorPosition { position, page: 0 }
                if position == crate::layout::Position::new(8, 0)
        ));
    }

    #[test]
    fn ambiguous_cursor_reports_emit_f3_then_report_through_lookahead_and_paste() {
        use crate::layout::Position;

        let report = |x, y| Event::CursorPosition {
            position: Position::new(x, y),
            page: 0,
        };
        // The ambiguous report leads, so the Escape lookahead and the paste
        // scan both see it. DECXCPR in both CSI forms and a report off row 1
        // stay unambiguous.
        let body: &[u8] = b"\x1b[1;2R\x1b[?1;2R\x9b?1;2R\x1b[2;2R\x9b1;9R";
        let body_events = [
            Event::KeyPress(Key::new(KeyCode::F(3), KeyModifiers::SHIFT)),
            report(1, 0),
            report(1, 0),
            report(1, 0),
            report(1, 1),
            Event::KeyPress(Key::new(KeyCode::F(3), KeyModifiers::SUPER)),
            report(8, 0),
        ];
        for (prefix, mut expected) in [
            (b"".as_slice(), vec![]),
            (
                b"\x1b".as_slice(),
                vec![Event::KeyPress(Key::new(
                    KeyCode::Escape,
                    KeyModifiers::empty(),
                ))],
            ),
            (
                b"\x1b[200~\x1b[1;2R\x1b[201~",
                vec![
                    Event::PasteStart,
                    Event::PasteChunk(b"\x1b[1;2R".to_vec()),
                    Event::PasteEnd { complete: true },
                ],
            ),
        ] {
            let wire = [prefix, body].concat();
            expected.extend(body_events.iter().cloned());
            for split in 0..=wire.len() {
                let mut decoder = Decoder::default();
                let mut events = decoder.parse(&wire[..split]);
                events.extend(decoder.parse(&wire[split..]));
                assert_eq!(events, expected, "parse, prefix {prefix:?}, split {split}");

                let mut decoder = Decoder::default();
                let mut pending = Vec::new();
                let mut events = Vec::new();
                for chunk in [&wire[..split], &wire[split..]] {
                    pending.extend_from_slice(chunk);
                    loop {
                        let (consumed, event) = decoder.parse_one(&pending);
                        if consumed == 0 && event.is_none() {
                            break;
                        }
                        pending.drain(..consumed);
                        if let Some(event) = event {
                            events.push(event);
                        }
                    }
                }
                assert_eq!(
                    events, expected,
                    "parse_one, prefix {prefix:?}, split {split}"
                );
                assert!(pending.is_empty());
            }
        }
    }

    #[test]
    fn legacy_preferences_preserve_kitty_modifier_order() {
        use crate::event::{KeyCode, KeyModifiers};

        let mut decoder = Decoder::new(DecoderFlags::CTRL_I);
        assert_eq!(decoder.flags(), DecoderFlags::CTRL_I);
        assert_eq!(first_press(&mut decoder, b"\t").code, KeyCode::Char('i'));
        decoder.set_flags(DecoderFlags::CTRL_M);
        assert_eq!(
            first_press(&mut decoder, b"\x1b[1;9D").modifiers,
            KeyModifiers::SUPER
        );
        assert_eq!(first_press(&mut decoder, b"\r").code, KeyCode::Char('m'));
    }

    #[test]
    fn backspace_mode_report_does_not_change_decoder_state() {
        let mut decoder = Decoder::default();
        let input = b"\x1b[?67;1$y\x08";
        let (consumed, report) = decoder.parse_one(input);
        assert!(matches!(report, Some(Event::ModeReport { .. })));
        let (_, event) = decoder.parse_one(&input[consumed..]);
        assert_eq!(
            event,
            Some(Event::KeyPress(Key::new(
                KeyCode::Char('h'),
                KeyModifiers::CTRL
            )))
        );
    }

    #[test]
    fn legacy_backspace_matrix() {
        let h = &Key::new(KeyCode::Char('h'), KeyModifiers::CTRL);
        let bs = &Key::new(KeyCode::Backspace, KeyModifiers::empty());
        let ctrl_bs = &Key::new(KeyCode::Backspace, KeyModifiers::CTRL);
        let del = &Key::new(KeyCode::Delete, KeyModifiers::empty());
        let h_flag = DecoderFlags::CTRL_H;
        let c_flag = DecoderFlags::CTRL_BACKSPACE;
        let d_flag = DecoderFlags::DEL_IS_DELETE;
        let cases = [
            (DecoderFlags::empty(), [h, bs, bs, ctrl_bs]),
            (d_flag, [h, del, bs, del]),
            (c_flag, [ctrl_bs, bs, bs, ctrl_bs]),
            (c_flag | d_flag, [ctrl_bs, del, bs, del]),
            (h_flag, [h, bs, h, ctrl_bs]),
            (h_flag | d_flag, [h, del, h, del]),
            (h_flag | c_flag, [h, bs, h, ctrl_bs]),
            (h_flag | c_flag | d_flag, [h, del, h, del]),
        ];
        for (flags, expected) in cases {
            for (enabled, offset) in [(false, 0), (true, 2)] {
                for (i, byte) in [0x08, 0x7f].into_iter().enumerate() {
                    for alt in [false, true] {
                        let mut decoder = Decoder::new(flags);
                        decoder.set_backspace_mode(enabled);
                        let bytes = [0x1b, byte];
                        let input = if alt { &bytes[..] } else { &bytes[1..] };
                        let mut key = expected[offset + i].clone();
                        if alt {
                            key.modifiers |= KeyModifiers::ALT;
                        }
                        assert_eq!(
                            decoder.parse_one(input),
                            (input.len(), Some(Event::KeyPress(key.normalized()))),
                            "mode={enabled}, flags={flags:?}, input={input:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn backspace_mode_reports_and_split_input() {
        use crate::ansi::mode::{Mode, ModeSetting};

        for initial in [false, true] {
            for setting in [
                ModeSetting::NotRecognized,
                ModeSetting::Set,
                ModeSetting::Reset,
                ModeSetting::PermanentlySet,
                ModeSetting::PermanentlyReset,
            ] {
                for introducer in [b"\x1b[".as_slice(), b"\x9b"] {
                    let mut input = introducer.to_vec();
                    input.extend_from_slice(format!("?67;{}$y\x08", setting.value()).as_bytes());
                    for split in 0..=input.len() {
                        let mut decoder = Decoder::default();
                        decoder.set_backspace_mode(initial);
                        let mut events = decoder.parse(&input[..split]);
                        events.extend(decoder.parse(&input[split..]));
                        let key = if initial {
                            Key::new(KeyCode::Backspace, KeyModifiers::empty())
                        } else {
                            Key::new(KeyCode::Char('h'), KeyModifiers::CTRL)
                        };
                        assert_eq!(
                            events,
                            [
                                Event::ModeReport {
                                    mode: Mode::BACKARROW_KEY,
                                    setting
                                },
                                Event::KeyPress(key)
                            ]
                        );
                        assert_eq!(decoder.backspace_mode(), initial);
                    }
                }
            }
        }
        let mut decoder = Decoder::default();
        decoder.parse(b"\x1b[67;1$y\x1b[?66;1$y");
        assert!(!decoder.backspace_mode());
    }

    #[test]
    fn backspace_mode_preserves_explicit_keys_and_paste() {
        let flags =
            DecoderFlags::CTRL_H | DecoderFlags::CTRL_BACKSPACE | DecoderFlags::DEL_IS_DELETE;
        for enabled in [false, true] {
            let mut decoder = Decoder::new(flags);
            decoder.set_backspace_mode(enabled);
            for (input, code, mods) in [
                (
                    b"\x1b[3~".as_slice(),
                    KeyCode::Delete,
                    KeyModifiers::empty(),
                ),
                (b"\x1b[3;5~", KeyCode::Delete, KeyModifiers::CTRL),
                (b"\x1b[57349u", KeyCode::Delete, KeyModifiers::empty()),
                (b"\x1b[127;5u", KeyCode::Backspace, KeyModifiers::CTRL),
                (b"\x1b[104;5u", KeyCode::Char('h'), KeyModifiers::CTRL),
                (b"\x1b[27;5;8~", KeyCode::Backspace, KeyModifiers::CTRL),
                (b"\x1b[27;5;127~", KeyCode::Backspace, KeyModifiers::CTRL),
                (b"\x07", KeyCode::Char('g'), KeyModifiers::CTRL),
                (b"\x09", KeyCode::Tab, KeyModifiers::empty()),
                (b"\x0a", KeyCode::Char('j'), KeyModifiers::CTRL),
                (b"\x0d", KeyCode::Enter, KeyModifiers::empty()),
            ] {
                assert_eq!(
                    decoder.parse_one(input),
                    (
                        input.len(),
                        Some(Event::KeyPress(Key::new(code, mods).normalized()))
                    )
                );
            }
            let input = b"\x1b[200~\x08\x7f\x1b[?67;1$y\x1b[?67;2$y\x1b[201~";
            let mut rest = input.as_slice();
            let mut pasted = Vec::new();
            while !rest.is_empty() {
                let (consumed, event) = decoder.parse_one(rest);
                assert!(consumed > 0);
                if let Some(Event::PasteChunk(bytes)) = event {
                    pasted.extend(bytes);
                }
                rest = &rest[consumed..];
            }
            assert_eq!(pasted, b"\x08\x7f\x1b[?67;1$y\x1b[?67;2$y");
            assert_eq!(decoder.backspace_mode(), enabled);
        }
    }
    use crate::ansi::cursor::CursorStyle;
    use crate::color::Color;
    use crate::event::ClipboardSelection;
    use crate::event::ColorScheme;
    use crate::event::SettingReport;

    #[test]
    fn test_parse_ctrl_c() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(&[0x03]);
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::KeyPress(k) => {
                assert_eq!(k.code, KeyCode::Char('c'));
                assert!(k.modifiers.contains(KeyModifiers::CTRL));
            }
            _ => panic!("Expected Key event"),
        }
    }

    #[test]
    fn test_parse_arrow_up() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b[A");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::KeyPress(k) => assert_eq!(k.code, KeyCode::Up),
            _ => panic!("Expected Key event"),
        }
    }

    #[test]
    fn test_parse_shift_arrow() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b[1;2A");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::KeyPress(k) => {
                assert_eq!(k.code, KeyCode::Up);
                assert!(k.modifiers.contains(KeyModifiers::SHIFT));
            }
            _ => panic!("Expected Key event"),
        }
    }

    #[test]
    fn test_parse_f5() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b[15~");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::KeyPress(k) => assert_eq!(k.code, KeyCode::F(5)),
            _ => panic!("Expected Key event"),
        }
    }

    #[test]
    fn test_parse_sgr_mouse() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b[<0;10;20M");
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], Event::MouseClick(_)));
    }

    #[test]
    fn test_parse_focus() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b[I");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0], Event::FocusIn);

        let events = parser.parse(b"\x1b[O");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0], Event::FocusOut);
    }

    #[test]
    fn test_parse_color_scheme_report() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        assert_eq!(
            parser.parse(b"\x1b[?997;1n"),
            vec![Event::ColorScheme(ColorScheme::Dark)]
        );
        assert_eq!(
            parser.parse(b"\x1b[?997;2n"),
            vec![Event::ColorScheme(ColorScheme::Light)]
        );
        // Unknown sub-report value: branch returns None; consumer may
        // see a fallthrough Unknown event but never a ColorScheme.
        let evs = parser.parse(b"\x1b[?997;9n");
        assert!(!evs.iter().any(|e| matches!(e, Event::ColorScheme(_))));
        // Wrong primary param is not a color scheme report.
        let evs = parser.parse(b"\x1b[?996;1n");
        assert!(!evs.iter().any(|e| matches!(e, Event::ColorScheme(_))));
        // Wrong number of params (1 or 3) is rejected.
        let evs = parser.parse(b"\x1b[?997n");
        assert!(!evs.iter().any(|e| matches!(e, Event::ColorScheme(_))));
        let evs = parser.parse(b"\x1b[?997;1;0n");
        assert!(!evs.iter().any(|e| matches!(e, Event::ColorScheme(_))));
    }

    #[test]
    fn test_parse_visibility_report() {
        use crate::event::Visibility;
        let mut parser = Decoder::new(DecoderFlags::empty());
        assert_eq!(
            parser.parse(b"\x1b[?999;1n"),
            vec![Event::Visibility(Visibility::Visible)]
        );
        assert_eq!(
            parser.parse(b"\x1b[?999;2n"),
            vec![Event::Visibility(Visibility::Hidden)]
        );
        // Round-trips against the writer used to produce these reports.
        let mut buf = Vec::new();
        crate::ansi::status::write_visibility_report(&mut buf, true).unwrap();
        crate::ansi::status::write_visibility_report(&mut buf, false).unwrap();
        assert_eq!(
            parser.parse(&buf),
            vec![
                Event::Visibility(Visibility::Visible),
                Event::Visibility(Visibility::Hidden),
            ]
        );
        // Unknown sub-report value: branch returns None; consumer may see a
        // fallthrough unknown event but never a Visibility.
        let evs = parser.parse(b"\x1b[?999;9n");
        assert!(!evs.iter().any(|e| matches!(e, Event::Visibility(_))));
        // 998 is the query we send, never something the terminal reports back.
        let evs = parser.parse(b"\x1b[?998;1n");
        assert!(!evs.iter().any(|e| matches!(e, Event::Visibility(_))));
        // Wrong number of params (1 or 3) is rejected.
        let evs = parser.parse(b"\x1b[?999n");
        assert!(!evs.iter().any(|e| matches!(e, Event::Visibility(_))));
        let evs = parser.parse(b"\x1b[?999;1;0n");
        assert!(!evs.iter().any(|e| matches!(e, Event::Visibility(_))));
        // Missing the private marker is not a visibility report either.
        let evs = parser.parse(b"\x1b[999;1n");
        assert!(!evs.iter().any(|e| matches!(e, Event::Visibility(_))));
    }

    #[test]
    fn test_parse_extended_cursor_position() {
        for prefix in [b"\x1b[".as_slice(), b"\x9b".as_slice()] {
            for (body, expected) in [
                ("5;10R", (9, 4, 0)),
                ("1;17R", (16, 0, 0)),
                ("?5;10R", (9, 4, 0)),
                ("?5;10;7R", (9, 4, 7)),
                ("?5;10;65536R", (9, 4, 65536)),
                ("?5;10;R", (9, 4, 0)),
                ("?5;10;0R", (9, 4, 0)),
                ("?1;5R", (4, 0, 0)),
                ("?1;5;1R", (4, 0, 1)),
                ("?1;5;2;3R", (4, 0, 2)),
                ("?0;0R", (0, 0, 0)),
                ("?;R", (0, 0, 0)),
                ("?;;R", (0, 0, 0)),
            ] {
                let bytes = [prefix, body.as_bytes()].concat();
                for split in 0..=bytes.len() {
                    let mut parser = Decoder::new(DecoderFlags::empty());
                    let mut events = parser.parse(&bytes[..split]);
                    events.extend(parser.parse(&bytes[split..]));
                    assert!(
                        matches!(events.as_slice(), [Event::CursorPosition { position, page }]
                            if (position.x, position.y, *page) == expected),
                        "{bytes:?}, split {split}: {events:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_reject_unrecognized_extended_cursor_position() {
        for bytes in [
            b"\x1b[?R".as_slice(),
            b"\x1b[?5R",
            b"\x1b[?5;10 R",
            b"\x1b[>5;10R",
            b"\x1b[<5;10R",
            b"\x1b[=5;10R",
        ] {
            let mut parser = Decoder::new(DecoderFlags::empty());
            let events = parser.parse(bytes);
            assert_eq!(events, vec![unknown(SequenceKind::Csi, &bytes[2..])]);
        }
    }

    #[test]
    fn test_parse_in_band_resize_with_pixels() {
        // CSI 48 ; rows ; cols ; ypix ; xpix t — full five-param form.
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b[48;30;100;480;800t");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::Resize(ws) => {
                assert_eq!((ws.row, ws.col), (30, 100));
                assert_eq!((ws.ypixel, ws.xpixel), (480, 800));
            }
            other => panic!("expected Resize, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_in_band_resize_without_pixels() {
        // CSI 48 ; rows ; cols t — pixel fields omitted. Must still decode
        // as a resize (not a generic window-op) with zero pixel size.
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b[48;30;100t");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::Resize(ws) => {
                assert_eq!((ws.row, ws.col), (30, 100));
                assert_eq!((ws.ypixel, ws.xpixel), (0, 0));
            }
            other => panic!("expected Resize, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_csi_z_shift_tab() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b[Z");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::KeyPress(k) => {
                assert_eq!(k.code, KeyCode::Tab);
                assert_eq!(k.modifiers, KeyModifiers::SHIFT);
            }
            _ => panic!("Expected Key event"),
        }
    }

    #[test]
    fn test_parse_paste_bracketed() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        // Full paste sequence in one feed: start + content + end.
        let events = parser.parse(b"\x1b[200~hello world\x1b[201~");
        assert_eq!(events.len(), 3);
        assert_eq!(events[0], Event::PasteStart);
        assert_eq!(events[1], Event::PasteChunk(b"hello world".to_vec()));
        assert_eq!(events[2], Event::PasteEnd { complete: true });
    }

    #[test]
    fn test_parse_paste_split_across_feeds() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let e1 = parser.parse(b"\x1b[200~hello ");
        assert_eq!(
            e1,
            vec![Event::PasteStart, Event::PasteChunk(b"hello ".to_vec())]
        );
        let e2 = parser.parse(b"world\x1b[201~");
        assert_eq!(
            e2,
            vec![
                Event::PasteChunk(b"world".to_vec()),
                Event::PasteEnd { complete: true }
            ]
        );
    }

    #[test]
    fn test_parse_paste_escape_inside() {
        // ESC sequences inside paste should be preserved verbatim (no
        // re-interpretation).
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b[200~a\x1b[Ab\x1b[201~");
        assert_eq!(events.len(), 3);
        assert_eq!(events[0], Event::PasteStart);
        assert_eq!(events[1], Event::PasteChunk(b"a\x1b[Ab".to_vec()));
        assert_eq!(events[2], Event::PasteEnd { complete: true });
    }

    #[test]
    fn test_parse_paste_preserves_control_codes_and_sequences() {
        // A paste body that mixes:
        //   * raw control bytes (NUL, BEL, BS, HT, LF, VT, FF, CR, DEL),
        //   * a C1 introducer (0x9B),
        //   * a full CSI sequence (Up arrow),
        //   * an OSC sequence (set title),
        //   * an SS3 sequence (F1),
        //   * a nested PasteStart marker,
        //   * raw non-UTF-8 bytes (0xFF 0xFE).
        // Everything except the closing `\x1b[201~` must round-trip
        // verbatim through the combined PasteChunk payloads.
        let body: Vec<u8> = [
            b"text".as_slice(),
            b"\x00\x07\x08\x09\x0a\x0b\x0c\x0d\x7f",
            b"\x9b",          // 8-bit CSI introducer (literal)
            b"\x1b[A",        // Up arrow CSI
            b"\x1b]0;hi\x07", // OSC set-title
            b"\x1bOP",        // SS3 F1
            b"\x1b[200~",     // nested PasteStart marker (literal)
            b"\xff\xfe",      // invalid UTF-8
            b"end",
        ]
        .concat();

        let mut wire = Vec::new();
        wire.extend_from_slice(b"\x1b[200~");
        wire.extend_from_slice(&body);
        wire.extend_from_slice(b"\x1b[201~");

        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(&wire);

        assert_eq!(events.first(), Some(&Event::PasteStart));
        assert_eq!(events.last(), Some(&Event::PasteEnd { complete: true }));

        let mut assembled = Vec::new();
        for ev in &events {
            if let Event::PasteChunk(b) = ev {
                assembled.extend_from_slice(b);
            }
        }
        assert_eq!(assembled, body);
    }

    #[test]
    fn test_parse_paste_8bit_start_and_end() {
        // 8-bit C1 introducers may START the paste (0x9B = CSI, followed
        // by `200~`). The closing terminator, however, is required to be
        // the 7-bit `\x1b[201~` form: 0x9B is a valid UTF-8 continuation
        // byte and treating it as an introducer inside paste content
        // would cause real Cyrillic/CJK paste content to escape paste
        // mode (see `test_paste_body_with_0x9b_is_not_terminated`).
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x9b200~hello\x1b[201~");
        assert_eq!(events.len(), 3);
        assert_eq!(events[0], Event::PasteStart);
        assert_eq!(events[1], Event::PasteChunk(b"hello".to_vec()));
        assert_eq!(events[2], Event::PasteEnd { complete: true });
    }

    #[test]
    fn test_paste_body_with_0x9b_is_not_terminated() {
        // Regression: 0x9B inside paste content (here, the second byte
        // of the UTF-8 encoding of `ћ` U+045B = D1 9B) must NOT be
        // treated as an 8-bit CSI introducer that could match a
        // following `201~` and escape paste mode. The bytes between the
        // 7-bit `\x1b[200~` start and the 7-bit `\x1b[201~` end must be
        // delivered verbatim as paste content.
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b[200~hello\xd1\x9b201~world\x1b[201~");
        let chunks: Vec<&[u8]> = events
            .iter()
            .filter_map(|e| match e {
                Event::PasteChunk(b) => Some(b.as_slice()),
                _ => None,
            })
            .collect();
        let joined: Vec<u8> = chunks.concat();
        assert_eq!(joined, b"hello\xd1\x9b201~world");
        assert_eq!(events.first(), Some(&Event::PasteStart));
        assert_eq!(events.last(), Some(&Event::PasteEnd { complete: true }));
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::PasteEnd { complete: true }))
                .count(),
            1,
            "exactly one PasteEnd; the 8-bit `\\x9b201~` substring must \
             not be recognised as a terminator",
        );
        // No stray keypresses (no Event::Key in the output).
        assert!(
            !events.iter().any(|e| e.as_key().is_some()),
            "paste content must not surface as keypresses: {events:?}",
        );
    }

    #[test]
    fn test_paste_body_with_0x9b_via_parse_one() {
        // Same regression as above, but exercising the `parse_one` path
        // (used by `EventSource::drain_parser`) rather than the
        // streaming `parse` path.
        let mut parser = Decoder::new(DecoderFlags::empty());
        let mut buf: Vec<u8> = Vec::from(&b"\x1b[200~hello\xd1\x9b201~world\x1b[201~"[..]);
        let mut events = Vec::new();
        loop {
            let (n, ev) = parser.parse_one(&buf);
            if n == 0 && ev.is_none() {
                break;
            }
            if n > 0 {
                buf.drain(..n);
            }
            if let Some(ev) = ev {
                events.push(ev);
            }
        }
        let chunks: Vec<u8> = events
            .iter()
            .filter_map(|e| match e {
                Event::PasteChunk(b) => Some(b.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(chunks, b"hello\xd1\x9b201~world");
        assert_eq!(events.first(), Some(&Event::PasteStart));
        assert_eq!(events.last(), Some(&Event::PasteEnd { complete: true }));
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::PasteEnd { complete: true }))
                .count(),
            1,
        );
        assert!(!events.iter().any(|e| e.as_key().is_some()));
    }

    #[test]
    fn test_decoder_end_paste_escape_hatch() {
        // end_paste() force-exits paste mode when in paste, returning
        // a PasteEnd event for the caller to enqueue.
        let mut parser = Decoder::new(DecoderFlags::empty());
        let evs = parser.parse(b"\x1b[200~partial");
        assert_eq!(evs[0], Event::PasteStart);
        assert!(parser.in_paste());

        let synth = parser.end_paste();
        assert_eq!(synth, Some(Event::PasteEnd { complete: false }));
        assert!(!parser.in_paste());

        // Subsequent bytes are no longer treated as paste content.
        let evs = parser.parse(b"a");
        assert!(matches!(
            evs[0],
            Event::KeyPress(ref k) if k.code == KeyCode::Char('a')
        ));
    }

    #[test]
    fn test_decoder_end_paste_noop_when_not_in_paste() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        assert!(!parser.in_paste());
        assert_eq!(parser.end_paste(), None);
    }

    #[test]
    fn test_parse_c0_extras() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        // 0x1c -> Ctrl+\
        let events = parser.parse(&[0x1c]);
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::KeyPress(k) => {
                assert_eq!(k.code, KeyCode::Char('\\'));
                assert!(k.modifiers.contains(KeyModifiers::CTRL));
            }
            _ => panic!("expected key"),
        }
    }

    #[test]
    fn interrupted_prefixes_preserve_following_keys_across_splits() {
        let mut prefixes: Vec<_> = b"[]OP_X^"
            .iter()
            .map(|&intro| {
                (
                    vec![0x1b, intro],
                    Event::KeyPress(
                        Key::new(KeyCode::Char(intro as char), KeyModifiers::ALT).normalized(),
                    ),
                )
            })
            .collect();
        for prefix in [b"\x1b[1;".as_slice(), b"\x9b1;"] {
            prefixes.push((prefix.to_vec(), unknown(SequenceKind::Raw, prefix)));
        }
        for (prefix, recovered) in prefixes {
            for next in [b"\x1b[A".as_slice(), b"\x1ba", b"\x1b\x1b[A"] {
                let mut expected = vec![recovered.clone()];
                expected.extend(Decoder::default().parse(next));
                let wire = [prefix.as_slice(), next].concat();
                for split in 0..=wire.len() {
                    let mut decoder = Decoder::default();
                    let mut events = decoder.parse(&wire[..split]);
                    events.extend(decoder.parse(&wire[split..]));
                    assert_eq!(events, expected, "wire={wire:?}, split={split}");
                }
            }
        }
    }

    #[test]
    fn empty_strings_preserve_split_terminators() {
        for (intro, expected) in [
            (b']', unknown(SequenceKind::Osc, b"")),
            (b'P', unknown(SequenceKind::Dcs, b"")),
            (b'_', unknown(SequenceKind::Apc, b"")),
            (b'X', unknown(SequenceKind::Sos, b"")),
            (b'^', unknown(SequenceKind::Pm, b"")),
        ] {
            let wire = [0x1b, intro, 0x1b, b'\\'];
            for split in 0..=wire.len() {
                let mut decoder = Decoder::default();
                let mut events = decoder.parse(&wire[..split]);
                events.extend(decoder.parse(&wire[split..]));
                assert_eq!(
                    events,
                    vec![expected.clone()],
                    "wire={wire:?}, split={split}"
                );
            }
        }
    }

    #[test]
    fn interrupted_strings_preserve_following_escape_sequences() {
        for intro in [
            b"\x1b]".as_slice(),
            b"\x9d",
            b"\x1bP",
            b"\x90",
            b"\x1b_",
            b"\x9f",
            b"\x1bX",
            b"\x98",
            b"\x1b^",
            b"\x9e",
        ] {
            let interrupted = [intro, b"qqqq"].concat();
            for next in [
                b"\x1b[A".as_slice(),
                b"\x1b[<0;10;20M",
                b"\x1ba",
                b"\x1b]52;c;Zm9v\x1b\\",
            ] {
                let mut expected = vec![unknown(SequenceKind::Raw, &interrupted)];
                expected.extend(Decoder::default().parse(next));
                let wire = [interrupted.as_slice(), next].concat();
                for split in 0..=wire.len() {
                    let mut decoder = Decoder::default();
                    let mut events = decoder.parse(&wire[..split]);
                    events.extend(decoder.parse(&wire[split..]));
                    assert_eq!(
                        crate::event::decode_safety_tests::normalize(events),
                        expected,
                        "wire={wire:?}, split={split}"
                    );
                }
            }
        }
    }

    #[test]
    fn string_controls_preserve_utf8() {
        let text = ["\u{dc}\u{271c}\u{1f71c}\u{9c}".as_bytes(), b"\xff\xc3x\xe0"].concat();
        let with_bel = [text.as_slice(), b"\x07"].concat();
        for (intros, body, expected, allow_bel) in [
            (
                [b"\x1b]".as_slice(), b"\x9d"],
                [b"999;", text.as_slice()].concat(),
                unknown(SequenceKind::Osc, &[b"999;", text.as_slice()].concat()),
                true,
            ),
            (
                [b"\x1bP".as_slice(), b"\x90"],
                [b"q", with_bel.as_slice()].concat(),
                unknown(SequenceKind::Dcs, &[b"q", with_bel.as_slice()].concat()),
                false,
            ),
            (
                [b"\x1b_".as_slice(), b"\x9f"],
                [b"Gi=1;", with_bel.as_slice()].concat(),
                Event::KittyGraphics {
                    options: vec![("i".into(), "1".into())],
                    payload: with_bel.clone(),
                },
                false,
            ),
            (
                [b"\x1bX".as_slice(), b"\x98"],
                with_bel.clone(),
                unknown(SequenceKind::Sos, &with_bel),
                false,
            ),
            (
                [b"\x1b^".as_slice(), b"\x9e"],
                with_bel.clone(),
                unknown(SequenceKind::Pm, &with_bel),
                false,
            ),
        ] {
            for intro in intros {
                for ending in [b"\x1b\\".as_slice(), b"\x9c", b"\x07"] {
                    if ending == b"\x07" && !allow_bel {
                        continue;
                    }
                    let wire = [intro, &body, ending].concat();
                    for split in 0..=wire.len() {
                        let mut decoder = Decoder::default();
                        let mut events = decoder.parse(&wire[..split]);
                        events.extend(decoder.parse(&wire[split..]));
                        assert_eq!(
                            events,
                            std::slice::from_ref(&expected),
                            "wire={wire:?}, split={split}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn test_parse_dcs_xtgettcap() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        // DCS 1+r 626f3d31 ST -> bo=1 (hex-encoded)
        let events = parser.parse(b"\x1bP1+r626F=31\x1b\\");
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            Event::Termcap {
                recognized: true,
                ..
            }
        ));
    }

    #[test]
    fn test_parse_apc_kitty_graphics() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b_Ga=T,f=32,s=2,v=2;BASE64DATA\x1b\\");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::KittyGraphics { options, payload } => {
                assert_eq!(options.len(), 4);
                assert_eq!(options[0], ("a".to_string(), "T".to_string()));
                assert_eq!(payload, b"BASE64DATA");
            }
            other => panic!("expected KittyGraphics, got {:?}", other),
        }
        for body in [&b"1Gi=1;OK"[..], b"?Gi=1;OK", b" Gi=1;OK", b"Hi=1;OK"] {
            let wire = [b"\x1b_".as_slice(), body, b"\x1b\\"].concat();
            assert_eq!(parser.parse(&wire), vec![unknown(SequenceKind::Apc, body)]);
        }
    }

    #[test]
    fn test_parse_apc_glyph_replies() {
        use crate::event::{GlyphQueryTarget, GlyphReply, GlyphSupport};

        let names = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let cases: &[(&[u8], GlyphReply)] = &[
            (
                b"\x1b_25a1;s;fmt=vg,glyf,future;cap=grapheme\x1b\\",
                GlyphReply::Support(GlyphSupport {
                    formats: names(&["vg", "glyf", "future"]),
                    capabilities: names(&["grapheme"]),
                }),
            ),
            (
                b"\x9f25a1;s;fmt=\x9c",
                GlyphReply::Support(GlyphSupport::default()),
            ),
            (
                b"\x1b_25a1;q;cp=e0a0;status=\x1b\\",
                GlyphReply::Query {
                    target: Some(GlyphQueryTarget::Codepoint('\u{e0a0}')),
                    coverage: Some(vec![]),
                    reason: None,
                },
            ),
            (
                b"\x1b_25a1;q;grapheme=1f468,200d,1f469;status=system,glossary\x1b\\",
                GlyphReply::Query {
                    target: Some(GlyphQueryTarget::Grapheme(vec![
                        '\u{1f468}',
                        '\u{200d}',
                        '\u{1f469}',
                    ])),
                    coverage: Some(names(&["system", "glossary"])),
                    reason: None,
                },
            ),
            (
                b"\x1b_25a1;q;reason=malformed_query\x1b\\",
                GlyphReply::Query {
                    target: None,
                    coverage: None,
                    reason: Some("malformed_query".into()),
                },
            ),
            (
                b"\x1b_25a1;q;cp=d800;reason=malformed_query\x1b\\",
                GlyphReply::Query {
                    target: None,
                    coverage: None,
                    reason: Some("malformed_query".into()),
                },
            ),
            (
                b"\x1b_25a1;q;grapheme=;reason=malformed_query\x1b\\",
                GlyphReply::Query {
                    target: None,
                    coverage: None,
                    reason: Some("malformed_query".into()),
                },
            ),
            (
                b"\x1b_25a1;q;cp=+41;grapheme=41;status=\x1b\\",
                GlyphReply::Query {
                    target: None,
                    coverage: Some(vec![]),
                    reason: None,
                },
            ),
            (
                b"\x1b_25a1;r;cp=100000;status=1;reason=out_of_namespace\x1b\\",
                GlyphReply::Register {
                    codepoint: '\u{100000}',
                    status: 1,
                    reason: Some("out_of_namespace".into()),
                },
            ),
            (
                b"\x1b_25a1;c;status=0\x1b\\",
                GlyphReply::Clear {
                    codepoint: None,
                    status: 0,
                    reason: None,
                },
            ),
        ];
        for (input, reply) in cases {
            let mut parser = Decoder::new(DecoderFlags::empty());
            assert_eq!(
                parser.parse(input),
                vec![Event::Glyph(reply.clone())],
                "{}",
                input.escape_ascii()
            );
        }
        let pipeline: Vec<_> = cases
            .iter()
            .flat_map(|(input, _)| input.iter().copied())
            .collect();
        let mut parser = Decoder::new(DecoderFlags::empty());
        assert_eq!(
            parser.parse(&pipeline),
            cases
                .iter()
                .map(|(_, reply)| Event::Glyph(reply.clone()))
                .collect::<Vec<_>>()
        );

        // Unknown verbs, invalid hex, surrogates, and missing statuses keep
        // their bytes.
        for body in [
            &b"25a1;x;status=0"[..],
            b"25a1;r;cp=+41;status=0",
            b"25a1;r;cp=d800;status=0",
            b"25a1;r;cp=100000;status=+0",
            b"25a1;c;status=+0",
            b"25a1;r;cp=100000",
            b"25a1;q;cp=41",
            b"025a1;s;fmt=vg",
            b"25;0a1;s;fmt=vg",
            b"25:0a1;s;fmt=vg",
            b"?25a1;s;fmt=vg",
            b"25 a1;s;fmt=vg",
            b"25b1;s;fmt=vg",
            b"25a2;s;fmt=vg",
        ] {
            let mut input = b"\x1b_".to_vec();
            input.extend_from_slice(body);
            input.extend_from_slice(b"\x1b\\");
            let mut parser = Decoder::new(DecoderFlags::empty());
            assert_eq!(parser.parse(&input), vec![unknown(SequenceKind::Apc, body)]);
        }
    }

    #[test]
    fn test_parse_sos_pm() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1bXabc\x1b\\");
        assert_eq!(events.len(), 1);
        assert_eq!(events, vec![unknown(SequenceKind::Sos, b"abc")]);

        let events = parser.parse(b"\x1b^pm\x1b\\");
        assert_eq!(events.len(), 1);
        assert_eq!(events, vec![unknown(SequenceKind::Pm, b"pm")]);
    }

    #[test]
    fn test_parse_kitty_key_release() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        // CSI 97 ; 1:3 u  -> 'a' release
        let events = parser.parse(b"\x1b[97;1:3u");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::KeyRelease(k) => assert_eq!(k.code, KeyCode::Char('a')),
            other => panic!("expected KeyRelease, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_kitty_key_with_alternates() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        // CSI 97:65:97 ; 2 u  -> 'a' with shifted='A', base='a', shift mod
        let events = parser.parse(b"\x1b[97:65:97;2u");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::KeyPress(k) => {
                assert_eq!(k.code, KeyCode::Char('a'));
                assert_eq!(k.shifted_key, Some('A'));
                assert_eq!(k.base_key, Some('a'));
                assert!(k.modifiers.contains(KeyModifiers::SHIFT));
            }
            other => panic!("expected Key, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_ss3_f1() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1bOP");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::KeyPress(k) => assert_eq!(k.code, KeyCode::F(1)),
            _ => panic!("Expected Key event"),
        }
    }

    #[test]
    fn test_parse_da1() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b[?64;1;2;6;9c");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::PrimaryDeviceAttributes(p) => {
                assert_eq!(p, &vec![Some(64), Some(1), Some(2), Some(6), Some(9)])
            }
            other => panic!("Expected PrimaryDeviceAttributes, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_da2() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b[>1;95;0c");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::SecondaryDeviceAttributes(p) => {
                assert_eq!(p, &vec![Some(1), Some(95), Some(0)])
            }
            other => panic!("Expected SecondaryDeviceAttributes, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_decrpm() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        // CSI ? 1049 ; 1 $ y  -> alt-screen is Set
        let events = parser.parse(b"\x1b[?1049;1$y");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::ModeReport { mode, setting } => {
                assert_eq!(*mode, crate::ansi::mode::Mode::ALT_SCREEN_SAVE_CURSOR);
                assert_eq!(*setting, crate::ansi::mode::ModeSetting::Set);
            }
            other => panic!("Expected ModeReport, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_pixel_size() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        // CSI 4 ; 600 ; 800 t
        let events = parser.parse(b"\x1b[4;600;800t");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0], Event::WindowPixelSize(Size::new(800, 600)));
        assert_eq!(
            parser.parse(b"\x1b[4;0;65535t"),
            vec![Event::WindowPixelSize(Size::new(u16::MAX, 0))]
        );
    }

    #[test]
    fn test_parse_cell_size() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b[6;16;8t");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0], Event::CellPixelSize(Size::new(8, 16)));
        assert_eq!(
            parser.parse(b"\x1b[6;65535;0t"),
            vec![Event::CellPixelSize(Size::new(0, u16::MAX))]
        );
    }

    #[test]
    fn size_replies_preserve_parameter_guards() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        for op in [4, 6, 8] {
            for args in [vec![16], vec![16, 8, 1]] {
                let params = args
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(";");
                let wire = format!("\x1b[{op};{params}t");
                assert_eq!(
                    parser.parse(wire.as_bytes()),
                    vec![Event::WindowOp {
                        op,
                        args: args.into_iter().map(Some).collect(),
                    }],
                    "{wire:?}"
                );
            }
            for wire in [format!("\x1b[?{op};16;8t"), format!("\x1b[{op};16;8$t")] {
                assert_eq!(
                    parser.parse(wire.as_bytes()),
                    vec![unknown(SequenceKind::Csi, &wire.as_bytes()[2..])],
                    "{wire:?}"
                );
            }
        }
    }

    #[test]
    fn test_parse_kitty_keyboard_enhancements() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        // CSI ? 5 u (DISAMBIGUATE | REPORT_ALT_KEYS)
        let events = parser.parse(b"\x1b[?5u");
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0],
            Event::KittyKeyboardEnhancements(
                crate::ansi::kitty::KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES
                    | crate::ansi::kitty::KittyKeyboardFlags::REPORT_ALTERNATE_KEYS
            )
        );
    }

    #[test]
    fn test_parse_osc_fg_color() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b]10;rgb:abcd/0000/ffff\x1b\\");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::ForegroundColor(Color::Rgb(r, g, b)) => {
                assert_eq!((*r, *g, *b), (0xab, 0x00, 0xff));
            }
            other => panic!("Expected ForegroundColor, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_osc_palette_color() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        // OSC 4 ; 5 ; rgb:.... reply for palette index 5.
        let events = parser.parse(b"\x1b]4;5;rgb:abcd/0000/ffff\x1b\\");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::PaletteColor {
                index,
                color: Color::Rgb(r, g, b),
            } => {
                assert_eq!(*index, 5);
                assert_eq!((*r, *g, *b), (0xab, 0x00, 0xff));
            }
            other => panic!("Expected PaletteColor, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_osc_clipboard() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b]52;c;SGVsbG8=\x07");
        assert_eq!(
            events,
            [
                Event::ClipboardStart {
                    selection: ClipboardSelection::System
                },
                Event::ClipboardChunk(b"SGVsbG8=".to_vec()),
                Event::ClipboardEnd { complete: true },
            ]
        );
    }

    #[test]
    fn test_parse_modify_other_keys() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b[>4;2m");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::ModifyOtherKeys(m) => {
                assert_eq!(*m, crate::event::ModifyOtherKeysMode::Mode2)
            }
            other => panic!("Expected ModifyOtherKeys, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_urxvt_mouse() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        // URxvt: CSI Cb;Cx;Cy M with Cb=32 (left button press), col 11, row 21
        let events = parser.parse(b"\x1b[32;11;21M");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::MouseClick(m) => {
                assert_eq!(m.x, 10);
                assert_eq!(m.y, 20);
                assert_eq!(m.button, crate::event::MouseButton::Left);
            }
            other => panic!("Expected Mouse Click, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_utf8_mouse() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        parser.set_utf8_mouse(true);
        // 3 bytes: cb=32, cx=33, cy=33 → button Left, x=0, y=0
        let events = parser.parse(b"\x1b[M\x20\x21\x21");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::MouseClick(m) => {
                assert_eq!(m.x, 0);
                assert_eq!(m.y, 0);
            }
            other => panic!("Expected Mouse Click, got {:?}", other),
        }
    }

    /// A mode report for an ANSI mode reaches the caller. `$` is an
    /// intermediate byte, and URxvt ends some keys with it, so the scanner
    /// claims one before the grammar gets a say. Claiming it here left the row
    /// unread and let the `y` arrive as a keystroke, which is a reply this
    /// library both asks for and writes.
    #[test]
    fn an_ansi_mode_report_is_decoded() {
        for (seq, mode) in [
            (&b"\x1b[4;1$y"[..], 4u16),
            (&b"\x1b[2;1$y"[..], 2),
            (&b"\x1b[20;1$y"[..], 20),
        ] {
            let mut parser = Decoder::new(DecoderFlags::empty());
            let events = parser.parse(seq);
            let printable = String::from_utf8_lossy(seq).into_owned();
            assert_eq!(events.len(), 1, "{printable:?} decoded {events:?}");
            match &events[0] {
                Event::ModeReport { mode: m, setting } => {
                    assert_eq!(*m, crate::ansi::mode::Mode::Ansi(mode), "{printable:?}");
                    assert_eq!(
                        *setting,
                        crate::ansi::mode::ModeSetting::Set,
                        "{printable:?}"
                    );
                }
                other => panic!("{printable:?} decoded {other:?}, want a mode report"),
            }
        }
    }

    /// The keys the shortcut exists for still reach the caller. Each carries a
    /// single number, so a digit run is what tells them from a function that
    /// merely uses the same intermediate.
    #[test]
    fn urxvt_modifier_suffix_keys_still_decode() {
        for (seq, want) in [
            (&b"\x1b[23$"[..], (KeyCode::F(11), KeyModifiers::SHIFT)),
            (&b"\x1b[24^"[..], (KeyCode::F(12), KeyModifiers::CTRL)),
            (
                &b"\x1b[25@"[..],
                (KeyCode::F(13), KeyModifiers::SHIFT | KeyModifiers::CTRL),
            ),
        ] {
            let mut parser = Decoder::new(DecoderFlags::empty());
            let events = parser.parse(seq);
            let printable = String::from_utf8_lossy(seq).into_owned();
            // The count matters as much as the key. Leaking a second event is
            // the failure this change exists to fix, so a test that read only
            // the first would pass while the byte after it escaped.
            assert_eq!(events.len(), 1, "{printable:?} decoded {events:?}");
            match &events[0] {
                Event::KeyPress(k) => {
                    assert_eq!((k.code, k.modifiers), want, "{printable:?}");
                }
                other => panic!("{printable:?} decoded {other:?}, want a key"),
            }
        }
    }

    /// X10 mouse is `CSI M` exactly: no private byte, no intermediate, no
    /// parameters. An intermediate selects a different control function, and
    /// reading one as a mouse report is expensive rather than merely wrong,
    /// because the report takes its three coordinates from the bytes that
    /// follow it. Whatever the application typed next is eaten.
    #[test]
    fn an_intermediate_byte_is_not_an_x10_mouse_report() {
        for seq in [&b"\x1b[ Mabc"[..], &b"\x1b[!Mabc"[..]] {
            let mut parser = Decoder::new(DecoderFlags::empty());
            let events = parser.parse(seq);
            let printable = String::from_utf8_lossy(seq).into_owned();
            assert!(
                !matches!(
                    events.first(),
                    Some(
                        Event::MouseClick(_)
                            | Event::MouseRelease(_)
                            | Event::MouseWheel(_)
                            | Event::MouseMove(_)
                    )
                ),
                "{printable:?} decoded as a mouse report: {events:?}"
            );
            let typed: String = events
                .iter()
                .filter_map(|e| match e {
                    Event::KeyPress(k) => k.text.clone(),
                    _ => None,
                })
                .collect();
            assert_eq!(typed, "abc", "{printable:?} swallowed the keys after it");
        }
    }

    /// The same guard on the other branch that dispatches before `recognize`.
    #[test]
    fn an_intermediate_byte_is_not_a_win32_input_record() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b[1;2;3;4;5;6 _");
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::KeyPress(_) | Event::KeyRelease(_))),
            "an intermediate byte decoded as a win32 input record: {events:?}"
        );
    }

    #[test]
    fn test_parse_sgr_pixel_mouse_decoded_as_offsets() {
        // SGR-Pixel (mode 1016) uses the same wire format as SGR (1006). The
        // parser doesn't distinguish; it just emits 0-based offsets and the
        // caller interprets them as pixels.
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b[<0;100;200M");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::MouseClick(m) => {
                assert_eq!(m.x, 99);
                assert_eq!(m.y, 199);
            }
            other => panic!("Expected Mouse Click, got {:?}", other),
        }
    }

    #[test]
    fn test_legacy_key_urxvt_shift_arrows() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b[a");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::KeyPress(k) => {
                assert_eq!(k.code, KeyCode::Up);
                assert!(k.modifiers.contains(KeyModifiers::SHIFT));
            }
            other => panic!("Expected Key Up+Shift, got {:?}", other),
        }
    }

    #[test]
    fn test_legacy_key_urxvt_ctrl_f1() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b[11^");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::KeyPress(k) => {
                assert_eq!(k.code, KeyCode::F(1));
                assert!(k.modifiers.contains(KeyModifiers::CTRL));
            }
            other => panic!("Expected Key F1+Ctrl, got {:?}", other),
        }
    }

    // --- 8-bit C1 control codes -------------------------------------------

    #[test]
    fn test_c1_csi_arrow_equivalent_to_esc_csi() {
        // 0x9B is the 8-bit form of CSI; `0x9B A` should decode to Up arrow,
        // matching the 7-bit `ESC [ A` form.
        let mut a = Decoder::new(DecoderFlags::empty());
        let mut b = Decoder::new(DecoderFlags::empty());
        let evs_8bit = a.parse(&[0x9b, b'A']);
        let evs_7bit = b.parse(b"\x1b[A");
        assert_eq!(evs_8bit, evs_7bit);
        assert!(matches!(
            evs_8bit.first(),
            Some(Event::KeyPress(k)) if k.code == KeyCode::Up
        ));
    }

    #[test]
    fn test_c1_ss3_f1_equivalent_to_esc_o() {
        // 0x8F is the 8-bit form of SS3; `0x8F P` should decode to F1.
        let mut p = Decoder::new(DecoderFlags::empty());
        let evs = p.parse(&[0x8f, b'P']);
        assert!(matches!(
            evs.first(),
            Some(Event::KeyPress(k)) if k.code == KeyCode::F(1)
        ));
    }

    #[test]
    fn test_c1_osc_terminated_by_8bit_st() {
        // 0x9D = 8-bit OSC introducer, 0x9C = 8-bit ST terminator.
        let mut p = Decoder::new(DecoderFlags::empty());
        let mut buf = vec![0x9d];
        buf.extend_from_slice(b"10;rgb:1234/5678/9abc");
        buf.push(0x9c);
        let evs = p.parse(&buf);
        assert!(
            evs.iter().any(|e| matches!(e, Event::ForegroundColor(_))),
            "expected ForegroundColor event, got {:?}",
            evs
        );
    }

    #[test]
    fn test_c1_dcs_terminated_by_8bit_st() {
        // 0x90 = 8-bit DCS introducer; payload is an XTGETTCAP-style reply
        // with the cap name and value both hex-encoded (TN=xterm).
        let mut p = Decoder::new(DecoderFlags::empty());
        let mut buf = vec![0x90];
        buf.extend_from_slice(b"1+r544E=787465726D");
        buf.push(0x9c);
        let evs = p.parse(&buf);
        match evs.first() {
            Some(Event::Termcap { entries, .. }) => {
                assert_eq!(entries, &[("TN".to_string(), Some("xterm".to_string()))]);
            }
            other => panic!("expected Capability event, got {:?}", other),
        }
    }

    #[test]
    fn test_bel_does_not_terminate_dcs() {
        // BEL is an OSC-only terminator. Inside a DCS payload it must be
        // treated as part of the body, not as ST.
        let mut p = Decoder::new(DecoderFlags::empty());
        let evs = p.parse(b"\x1bP1$r0\x07more\x1b\\");
        // Single event: a setting report covering the whole payload (with
        // BEL embedded). The parser must NOT split it on BEL.
        assert_eq!(evs.len(), 1, "expected 1 event, got {:?}", evs);
        match &evs[0] {
            Event::SettingReport(SettingReport::Raw(body)) => {
                assert!(body.contains('\u{07}'));
                assert!(body.ends_with("more"));
            }
            other => panic!("expected SettingReport, got {other:?}"),
        }
    }

    #[test]
    fn test_bel_terminates_osc() {
        // OSC keeps its BEL-as-terminator behaviour.
        let mut p = Decoder::new(DecoderFlags::empty());
        let evs = p.parse(b"\x1b]10;rgb:1234/5678/9abc\x07");
        assert!(
            evs.iter().any(|e| matches!(e, Event::ForegroundColor(_))),
            "expected ForegroundColor, got {:?}",
            evs
        );
    }

    #[test]
    fn test_stray_c1_becomes_ctrl_alt_keypress() {
        // 0x9C (a stray ST byte) and other non-introducer C1 codes fall
        // through to the Ctrl+Alt+<code-0x40> encoding.
        let mut p = Decoder::new(DecoderFlags::empty());
        let evs = p.parse(&[0x9c]);
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            Event::KeyPress(k) => {
                assert_eq!(k.code, KeyCode::Char('\\'));
                assert!(k.modifiers.contains(KeyModifiers::CTRL));
                assert!(k.modifiers.contains(KeyModifiers::ALT));
            }
            other => panic!("expected Ctrl+Alt+\\ keypress, got {:?}", other),
        }
    }

    #[test]
    fn test_partial_c1_csi_is_incomplete_then_completes() {
        // A buffered 0x9B alone is incomplete (waiting for the final byte);
        // feeding the final byte should resolve it.
        let mut p = Decoder::new(DecoderFlags::empty());
        let evs1 = p.parse(&[0x9b]);
        assert!(evs1.is_empty(), "expected no events, got {:?}", evs1);
        assert!(p.has_pending(), "scanner should treat 0x9B as pending");
        let evs2 = p.parse(b"A");
        assert!(matches!(
            evs2.first(),
            Some(Event::KeyPress(k)) if k.code == KeyCode::Up
        ));
        assert!(!p.has_pending());
    }

    #[test]
    fn test_flush_partial_c1_emits_ctrl_alt_fallback() {
        // A timed-out stray 0x9B should resolve to Ctrl+Alt+[ (its C1
        // fallback) so no bytes are silently dropped.
        let mut p = Decoder::new(DecoderFlags::empty());
        let _ = p.parse(&[0x9b]);
        let evs = p.drain();
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            Event::KeyPress(k) => {
                assert_eq!(k.code, KeyCode::Char('['));
                assert!(k.modifiers.contains(KeyModifiers::CTRL));
                assert!(k.modifiers.contains(KeyModifiers::ALT));
            }
            other => panic!("expected Ctrl+Alt+[, got {:?}", other),
        }
    }

    #[test]
    fn test_win32_input_mode_press_release() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // 'A' (vk=0x41), Ctrl+Shift, key down, repeat 1.
        let evs = p.parse(b"\x1b[65;30;65;1;24;1_");
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            Event::KeyPress(k) => {
                assert_eq!(k.code, KeyCode::Char('a'));
                assert_eq!(k.shifted_key, Some('A'));
                assert!(k.modifiers.contains(KeyModifiers::CTRL));
                assert!(k.modifiers.contains(KeyModifiers::SHIFT));
            }
            other => panic!("expected KeyPress, got {:?}", other),
        }
        // Same key, key up, repeat 1.
        let evs = p.parse(b"\x1b[65;30;65;0;24;1_");
        assert_eq!(evs.len(), 1);
        assert!(matches!(evs[0], Event::KeyRelease(_)));
    }

    #[test]
    fn test_win32_input_mode_repeat_count() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // 'a' down, no modifiers, repeat 3.
        let evs = p.parse(b"\x1b[65;30;97;1;0;3_");
        assert_eq!(evs.len(), 3);
        for e in &evs {
            match e {
                Event::KeyPress(k) => assert_eq!(k.code, KeyCode::Char('a')),
                other => panic!("expected Key, got {:?}", other),
            }
        }
    }

    #[test]
    fn test_win32_input_mode_arrow() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // VK_LEFT (0x25), no character.
        let evs = p.parse(b"\x1b[37;75;0;1;0;1_");
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            Event::KeyPress(k) => assert_eq!(k.code, KeyCode::Left),
            other => panic!("expected Left, got {:?}", other),
        }
    }

    #[test]
    fn test_win32_input_mode_surrogate_pair() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // High surrogate of U+1F600 (😀): vk=0, ch=0xD83D.
        let evs = p.parse(b"\x1b[0;0;55357;1;0;1_");
        assert!(evs.is_empty(), "high surrogate should buffer silently");
        // Low surrogate: 0xDE00.
        let evs = p.parse(b"\x1b[0;0;56832;1;0;1_");
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            Event::KeyPress(k) => assert_eq!(k.code, KeyCode::Char('\u{1F600}')),
            other => panic!("expected combined char, got {:?}", other),
        }
    }

    #[test]
    fn test_csi_tilde_parameter_counts() {
        for prefix in [b"\x1b[".as_slice(), b"\x9b".as_slice()] {
            for (body, expected) in [
                (
                    "1~",
                    Some(vec![Event::KeyPress(Key::new(
                        KeyCode::Home,
                        KeyModifiers::empty(),
                    ))]),
                ),
                (
                    "15;5~",
                    Some(vec![Event::KeyPress(Key::new(
                        KeyCode::F(5),
                        KeyModifiers::CTRL,
                    ))]),
                ),
                (
                    "15;5:3~",
                    Some(vec![Event::KeyRelease(Key::new(
                        KeyCode::F(5),
                        KeyModifiers::CTRL,
                    ))]),
                ),
                (
                    "27;5;97~",
                    Some(vec![Event::KeyPress(Key::new(
                        KeyCode::Char('a'),
                        KeyModifiers::CTRL,
                    ))]),
                ),
                (
                    "200~\x1b[201~",
                    Some(vec![Event::PasteStart, Event::PasteEnd { complete: true }]),
                ),
                ("201~", Some(vec![Event::PasteEnd { complete: true }])),
                (
                    "200~a\x1b[201;1~b\x1b[201~",
                    Some(vec![
                        Event::PasteStart,
                        Event::PasteChunk(b"a\x1b[201;1~b".to_vec()),
                        Event::PasteEnd { complete: true },
                    ]),
                ),
                ("27~", None),
                ("27;5~", None),
                ("27;5;97;1~", None),
                ("27;5;97;~", None),
                ("1;2;3~", None),
                ("15;2;3~", None),
                ("200;1~", None),
                ("200;~", None),
                ("200;1;2~", None),
                ("201;1~", None),
                ("201;~", None),
                ("201;1;2~", None),
            ] {
                let mut wire = [prefix, body.as_bytes()].concat();
                let mut expected =
                    expected.unwrap_or_else(|| vec![unknown(SequenceKind::Csi, body.as_bytes())]);
                wire.push(b'x');
                expected.push(Event::KeyPress(Key::new(
                    KeyCode::Char('x'),
                    KeyModifiers::empty(),
                )));
                let mut parser = Decoder::new(DecoderFlags::empty());
                assert_eq!(parser.parse(&wire), expected, "{wire:?}");
            }
        }
    }

    #[test]
    fn test_modify_other_keys_2_astral_codepoint() {
        // 😀 = U+1F600 = 128512 (above u16::MAX); the param must round-trip
        // through the parser without truncation.
        let mut p = Decoder::new(DecoderFlags::empty());
        let evs = p.parse(b"\x1b[27;0;128512~");
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            Event::KeyPress(k) => assert_eq!(k.code, KeyCode::Char('\u{1f600}')),
            other => panic!("expected Key('😀'), got {:?}", other),
        }
    }

    #[test]
    fn test_csi_keys_reject_extra_parameters() {
        for prefix in [b"\x1b[".as_slice(), b"\x9b".as_slice()] {
            for final_byte in b"ABCDEFHPQRSZ" {
                let bytes = [prefix, b"1;2;3", &[*final_byte]].concat();
                for split in 0..=bytes.len() {
                    let mut parser = Decoder::new(DecoderFlags::empty());
                    let mut events = parser.parse(&bytes[..split]);
                    events.extend(parser.parse(&bytes[split..]));
                    assert_eq!(
                        events,
                        vec![unknown(SequenceKind::Csi, &bytes[prefix.len()..])],
                        "{bytes:?}, split {split}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_csi_keys_keep_subparameters() {
        let mut parser = Decoder::new(DecoderFlags::empty());
        let events = parser.parse(b"\x1b[1;5:2A\x1b[1;5:3Q");
        assert!(
            matches!(events.as_slice(), [Event::KeyPress(up), Event::KeyRelease(f2)]
                if up.code == KeyCode::Up && up.modifiers == KeyModifiers::CTRL && up.repeat
                    && f2.code == KeyCode::F(2) && f2.modifiers == KeyModifiers::CTRL && !f2.repeat),
            "{events:?}"
        );
    }

    #[test]
    fn test_bare_csi_r_is_f3() {
        for bytes in [b"\x1b[R".as_slice(), b"\x9bR".as_slice()] {
            for split in 0..=bytes.len() {
                let mut decoder = Decoder::new(DecoderFlags::empty());
                let mut events = decoder.parse(&bytes[..split]);
                events.extend(decoder.parse(&bytes[split..]));
                assert_eq!(events.len(), 1);
                assert!(
                    matches!(
                        &events[0],
                        Event::KeyPress(key)
                            if key.code == KeyCode::F(3) && key.modifiers.is_empty()
                    ),
                    "{events:?}"
                );
            }
        }
    }

    #[test]
    fn test_f3_cpr_ambiguity_emits_multi() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let evs = p.parse(b"\x1b[1;5R");
        assert_eq!(evs.len(), 2);
        match &evs[0] {
            Event::KeyPress(k) => {
                assert_eq!(k.code, KeyCode::F(3));
                assert!(k.modifiers.contains(KeyModifiers::CTRL));
            }
            other => panic!("expected F3, got {:?}", other),
        }
        match &evs[1] {
            Event::CursorPosition { position, page }
                if position.x == 4 && position.y == 0 && *page == 0 => {}
            other => panic!("expected CursorPosition (4, 0), got {:?}", other),
        }
    }

    #[test]
    fn test_csi_8_t_emits_window_cell_size() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let evs = p.parse(b"\x1b[8;24;80t");
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0], Event::WindowCellSize(Size::new(80, 24)));
        assert_eq!(
            p.parse(b"\x1b[8;;t"),
            vec![Event::WindowCellSize(Size::ZERO)]
        );
    }

    #[test]
    fn test_dcs_xtversion() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let evs = p.parse(b"\x1bP>|xterm 380\x1b\\");
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            Event::TerminalName(s) => assert_eq!(s, "xterm 380"),
            other => panic!("expected TerminalName, got {:?}", other),
        }
    }

    #[test]
    fn test_dcs_tertiary_da() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // Hex-encoded "~VTE" (7E 56 54 45).
        let evs = p.parse(b"\x1bP!|7E565445\x1b\\");
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            Event::TertiaryDeviceAttributes(s) => assert_eq!(s, "~VTE"),
            other => panic!("expected TertiaryDeviceAttributes, got {:?}", other),
        }
    }

    #[test]
    fn test_dcs_xtgettcap_hex_decodes_pairs() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // 1+r TN=78746572 6D ; Co=323536
        // Hex-encoded "TN=xterm;Co=256".
        let evs = p.parse(b"\x1bP1+r544E=787465726D;436F=323536\x1b\\");
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            Event::Termcap { entries, .. } => assert_eq!(
                entries,
                &[
                    ("TN".to_string(), Some("xterm".to_string())),
                    ("Co".to_string(), Some("256".to_string())),
                ]
            ),
            other => panic!("expected Capability, got {:?}", other),
        }
    }

    #[test]
    fn test_dcs_xtgettcap_skips_invalid_pairs() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // Three entries: invalid hex name, valid pair, valid name-only.
        let evs = p.parse(b"\x1bP1+rZZ=AA;544E=78;6B62\x1b\\");
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            // "TN=x" and the boolean "kb" survive; "ZZ=AA" is skipped.
            Event::Termcap { entries, .. } => assert_eq!(
                entries,
                &[
                    ("TN".to_string(), Some("x".to_string())),
                    ("kb".to_string(), None),
                ]
            ),
            other => panic!("expected Capability, got {:?}", other),
        }
    }

    #[test]
    fn test_dcs_decrqss_reports_settings() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // SGR report.
        let evs = p.parse(b"\x1bP1$r0;1m\x1b\\");
        assert_eq!(evs.len(), 1);
        assert_eq!(
            evs[0],
            Event::SettingReport(SettingReport::Sgr(crate::ansi::sgr::Sgr {
                params: vec![vec![0], vec![1]],
            }))
        );
        // DECSCUSR is decoded rather than handed back as a string.
        let evs = p.parse(b"\x1bP1$r2 q\x1b\\");
        assert_eq!(
            evs[0],
            Event::SettingReport(SettingReport::CursorStyle(CursorStyle::SteadyBlock))
        );
        // XTQMODKEYS, whose private prefix is what tells it apart from SGR.
        let evs = p.parse(b"\x1bP1$r>4;2m\x1b\\");
        assert_eq!(
            evs[0],
            Event::SettingReport(SettingReport::Raw(">4;2m".to_string()))
        );
        // The unrecognized form carries no data at all.
        let evs = p.parse(b"\x1bP0$r\x1b\\");
        assert_eq!(evs[0], Event::SettingReport(SettingReport::Unrecognized));
    }

    #[test]
    fn test_dcs_decrqss_sgr_params() {
        use crate::ansi::sgr::Sgr;

        for (body, params) in [
            ("m", vec![]),
            (
                ";1;38:2::10:20:30m",
                vec![vec![0], vec![1], vec![38, 2, 0, 10, 20, 30]],
            ),
            (
                "4:3;48;5;200;65535m",
                vec![vec![4, 3], vec![48], vec![5], vec![200], vec![65535]],
            ),
        ] {
            for (intro, terminator) in [
                (b"\x1bP".as_slice(), b"\x1b\\".as_slice()),
                (b"\x90".as_slice(), b"\x9c".as_slice()),
            ] {
                let bytes = [intro, b"1$r", body.as_bytes(), terminator].concat();
                for split in 0..=bytes.len() {
                    let mut decoder = Decoder::default();
                    let mut events = decoder.parse(&bytes[..split]);
                    events.extend(decoder.parse(&bytes[split..]));
                    assert_eq!(
                        events,
                        vec![Event::SettingReport(SettingReport::Sgr(Sgr {
                            params: params.clone()
                        }))],
                        "{body:?}, split {split}",
                    );
                }
            }
        }

        for body in [
            "65536m",
            "4294967296m",
            "38:2:65536:1:2m",
            ">4;2m",
            "1mtrailing",
        ] {
            let mut decoder = Decoder::default();
            let bytes = format!("\x1bP1$r{body}\x1b\\");
            assert_eq!(
                decoder.parse(bytes.as_bytes()),
                vec![Event::SettingReport(SettingReport::Raw(body.into()))],
            );
        }
    }

    #[test]
    fn test_dcs_decrqss_cursor_style_edges() {
        let mut p = Decoder::new(DecoderFlags::empty());

        // An omitted DECSCUSR parameter means 0, the terminal's default.
        let evs = p.parse(b"\x1bP1$r q\x1b\\");
        assert_eq!(
            evs[0],
            Event::SettingReport(SettingReport::CursorStyle(CursorStyle::Default))
        );

        // A parameter outside 0..=6 names no style we know, so the reply is
        // handed back rather than coerced into one.
        let evs = p.parse(b"\x1bP1$r9 q\x1b\\");
        assert_eq!(
            evs[0],
            Event::SettingReport(SettingReport::Raw("9 q".to_string()))
        );

        // A blinking bar style decodes.
        let evs = p.parse(b"\x1bP1$r5 q\x1b\\");
        assert_eq!(
            evs[0],
            Event::SettingReport(SettingReport::CursorStyle(CursorStyle::BlinkingBar))
        );
    }

    #[test]
    fn test_dcs_xtgettcap_value_containing_delimiters() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // kf13=\E[1;2P, verbatim from xterm-256color. The value holds a `;`,
        // which is only a delimiter in the hex form, so the entry must stay
        // whole rather than splitting into a bogus second capability.
        let evs = p.parse(b"\x1bP1+r6B663133=1B5B313B3250\x1b\\");
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            Event::Termcap { entries, .. } => assert_eq!(
                entries,
                &[("kf13".to_string(), Some("\x1b[1;2P".to_string()))]
            ),
            other => panic!("expected Termcap, got {:?}", other),
        }
    }

    #[test]
    fn test_dcs_xtgettcap_failure_is_reported() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // DCS 0 + r 524742 ST — a failure reply echoing the unsupported
        // "RGB" cap. It must surface as a Termcap with recognized=false and
        // the decoded payload, not be dropped.
        let evs = p.parse(b"\x1bP0+r524742\x1b\\");
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            Event::Termcap {
                recognized,
                entries,
            } => {
                assert!(!recognized);
                assert_eq!(entries, &[("RGB".to_string(), None)]);
            }
            other => panic!("expected Termcap, got {:?}", other),
        }
    }

    #[test]
    fn test_dcs_xtgettcap_truecolor_success() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // DCS 1 + r 524742 ST — a successful reply for the boolean "RGB"
        // cap (name only, no value): recognized truecolor support.
        let evs = p.parse(b"\x1bP1+r524742\x1b\\");
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            Event::Termcap {
                recognized,
                entries,
            } => {
                assert!(recognized);
                assert_eq!(entries, &[("RGB".to_string(), None)]);
            }
            other => panic!("expected Termcap, got {:?}", other),
        }
        // Same for the "Tc" boolean cap (hex 5463).
        let evs = p.parse(b"\x1bP1+r5463\x1b\\");
        match &evs[0] {
            Event::Termcap {
                recognized,
                entries,
            } => {
                assert!(recognized);
                assert_eq!(entries, &[("Tc".to_string(), None)]);
            }
            other => panic!("expected Termcap, got {:?}", other),
        }
    }

    #[test]
    fn test_kitty_text_astral_codepoint() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // 'a' key with associated-text "😀" (U+1F600, > 0xFFFF).
        let evs = p.parse(b"\x1b[97;1;128512u");
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            Event::KeyPress(k) => assert_eq!(k.text.as_deref(), Some("\u{1F600}")),
            other => panic!("expected Key, got {:?}", other),
        }
    }

    #[test]
    fn test_win32_lock_modifiers_propagated() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // 'a' with CapsLock-on (cks=0x80).
        let evs = p.parse(b"\x1b[65;30;97;1;128;1_");
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            Event::KeyPress(k) => {
                assert!(k.modifiers.contains(KeyModifiers::CAPS_LOCK))
            }
            other => panic!("expected Key, got {:?}", other),
        }
    }

    #[test]
    fn test_kitty_lock_modifiers() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // 'a' with CapsLock (kitty bit 64, encoded as 65 = 64+1).
        let evs = p.parse(b"\x1b[97;65u");
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            Event::KeyPress(k) => {
                assert!(k.modifiers.contains(KeyModifiers::CAPS_LOCK))
            }
            other => panic!("expected Key, got {:?}", other),
        }
    }

    // --- parse_one (slice-driven) -----------------------------------------

    #[test]
    fn test_parse_one_simple_key() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let (n, ev) = p.parse_one(b"a");
        assert_eq!(n, 1);
        match ev {
            Some(Event::KeyPress(k)) => assert_eq!(k.code, KeyCode::Char('a')),
            other => panic!("expected Key('a'), got {:?}", other),
        }
    }

    #[test]
    fn test_parse_one_incomplete_returns_zero() {
        let mut p = Decoder::new(DecoderFlags::empty());
        assert_eq!(p.parse_one(b"\x1b"), (0, None));
        assert_eq!(p.parse_one(b"\x1b["), (0, None));
        assert_eq!(p.parse_one(b"\x1b[2"), (0, None));
    }

    #[test]
    fn test_parse_one_paste_stream() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // PasteStart
        let (n, ev) = p.parse_one(b"\x1b[200~");
        assert_eq!(n, 6);
        assert!(matches!(ev, Some(Event::PasteStart)));

        // Chunk 1: "hello"
        let (n, ev) = p.parse_one(b"hello");
        assert_eq!(n, 5);
        match ev {
            Some(Event::PasteChunk(b)) => assert_eq!(b, b"hello"),
            other => panic!("expected PasteChunk, got {:?}", other),
        }

        // Chunk 2: " world" followed by terminator
        let (n, ev) = p.parse_one(b" world\x1b[201~");
        // Emits the content chunk first; PasteEnd is queued.
        match ev {
            Some(Event::PasteChunk(b)) => assert_eq!(b, b" world"),
            other => panic!("expected PasteChunk, got {:?}", other),
        }
        assert_eq!(n, 12);

        // Drain the queued PasteEnd.
        let (n, ev) = p.parse_one(b"");
        assert_eq!(n, 0);
        assert!(matches!(ev, Some(Event::PasteEnd { complete: true })));
    }

    #[test]
    fn test_parse_one_paste_partial_terminator_holdback() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let (_, _) = p.parse_one(b"\x1b[200~"); // PasteStart
        // Buffer ends with the first two bytes of the terminator — the
        // parser must hold them back so it can complete the match on the
        // next call.
        let (n, ev) = p.parse_one(b"abc\x1b[");
        assert_eq!(n, 3);
        match ev {
            Some(Event::PasteChunk(b)) => assert_eq!(b, b"abc"),
            other => panic!("expected PasteChunk(\"abc\"), got {:?}", other),
        }
    }

    // --- chunked-input tests --------------------------------------------
    //
    // The decoder is fed in arbitrary fragments by callers (EventSource).
    // These tests verify that splitting any byte sequence at any boundary
    // produces the same Events as feeding it whole.

    #[test]
    fn test_chunked_csi_focus_then_text() {
        // First chunk is just the CSI introducer; no event yet.
        let mut p = Decoder::new(DecoderFlags::empty());
        assert_eq!(p.parse(b"\x1b["), vec![]);

        // Second chunk completes the focus-in and adds three plain chars.
        let events = p.parse(b"Iabc");
        assert_eq!(events.len(), 4);
        assert_eq!(events[0], Event::FocusIn);
        for (i, ch) in ['a', 'b', 'c'].iter().enumerate() {
            match &events[i + 1] {
                Event::KeyPress(k) => assert_eq!(k.code, KeyCode::Char(*ch)),
                other => panic!("expected Char({ch}), got {other:?}"),
            }
        }
    }

    /// Feed `data` to a fresh decoder one byte at a time, returning the
    /// collected Events. Mirrors how an `EventSource` would deliver bytes
    /// from a slow tty (one read at a time).
    fn feed_byte_by_byte(data: &[u8]) -> Vec<Event> {
        let mut p = Decoder::new(DecoderFlags::empty());
        let mut events = Vec::new();
        for b in data {
            events.extend(p.parse(std::slice::from_ref(b)));
        }
        events
    }

    #[test]
    fn test_chunked_byte_by_byte_focus_out() {
        assert_eq!(feed_byte_by_byte(b"\x1b[O"), vec![Event::FocusOut]);
    }

    #[test]
    fn test_chunked_byte_by_byte_modified_arrow() {
        // Ctrl+Up encoded as CSI 1 ; 5 A — every byte after the first
        // ESC must be buffered until A arrives.
        let events = feed_byte_by_byte(b"\x1b[1;5A");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::KeyPress(k) => {
                assert_eq!(k.code, KeyCode::Up);
                assert!(k.modifiers.contains(KeyModifiers::CTRL));
            }
            other => panic!("expected Ctrl+Up, got {other:?}"),
        }
    }

    #[test]
    fn test_chunked_byte_by_byte_sgr_mouse_press() {
        // SGR mouse press button 0 at (10,20).
        let events = feed_byte_by_byte(b"\x1b[<0;11;21M");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::MouseClick(m) => {
                assert_eq!(m.x, 10);
                assert_eq!(m.y, 20);
                assert_eq!(m.button, crate::event::MouseButton::Left);
            }
            other => panic!("expected Mouse Click, got {other:?}"),
        }
    }

    #[test]
    fn test_chunked_byte_by_byte_utf8_multibyte_char() {
        // 📺 is U+1F4FA, encoded as four UTF-8 bytes (F0 9F 93 BA).
        // Feeding one byte at a time must coalesce them into a single
        // Char keypress without emitting Unknown for partial bytes.
        let events = feed_byte_by_byte("📺".as_bytes());
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::KeyPress(k) => assert_eq!(k.code, KeyCode::Char('📺')),
            other => panic!("expected Char('📺'), got {other:?}"),
        }
    }

    #[test]
    fn test_chunked_byte_by_byte_bracketed_paste() {
        // PasteStart, content "hi📺", PasteEnd — fed one byte at a time.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\x1b[200~hi");
        bytes.extend_from_slice("📺".as_bytes());
        bytes.extend_from_slice(b"\x1b[201~");

        let events = feed_byte_by_byte(&bytes);
        // PasteStart first, PasteEnd last, with any number of PasteChunk
        // events in between whose concatenation matches the original
        // content exactly, regardless of UTF-8 byte boundaries.
        assert_eq!(events.first(), Some(&Event::PasteStart));
        assert_eq!(events.last(), Some(&Event::PasteEnd { complete: true }));
        let mut chunk_count = 0;
        let mut buf = Vec::new();
        for ev in &events {
            if let Event::PasteChunk(b) = ev {
                chunk_count += 1;
                buf.extend_from_slice(b);
            }
        }
        assert!(chunk_count >= 1, "expected at least one PasteChunk");
        // The bytes between PasteStart and PasteEnd should round-trip
        // verbatim when reassembled by the caller.
        assert_eq!(buf, "hi📺".as_bytes());
    }

    #[test]
    fn test_chunked_split_in_middle_of_csi_params() {
        // Ctrl+Up split in the middle of the parameter list.
        let mut p = Decoder::new(DecoderFlags::empty());
        assert_eq!(p.parse(b"\x1b[1;"), vec![]);
        let events = p.parse(b"5A");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::KeyPress(k) => {
                assert_eq!(k.code, KeyCode::Up);
                assert!(k.modifiers.contains(KeyModifiers::CTRL));
            }
            other => panic!("expected Ctrl+Up, got {other:?}"),
        }
    }

    #[test]
    fn test_chunked_split_after_intermediate_only() {
        // Just the ESC by itself should buffer with no event yet.
        let mut p = Decoder::new(DecoderFlags::empty());
        assert_eq!(p.parse(b"\x1b"), vec![]);
        assert_eq!(p.parse(b"["), vec![]);
        assert_eq!(p.parse(b"I"), vec![Event::FocusIn]);
    }

    fn press(events: Vec<Event>) -> Key {
        match events.as_slice() {
            [Event::KeyPress(k)] => k.clone(),
            other => panic!("expected single KeyPress, got {other:?}"),
        }
    }

    #[test]
    fn legacy_lf_and_cr_are_distinct() {
        let mut p = Decoder::default();
        let input = b"\n\r";
        let (consumed, event) = p.parse_one(input);
        assert_eq!(consumed, 1);
        assert_eq!(
            event,
            Some(Event::KeyPress(
                Key::new(KeyCode::Char('j'), KeyModifiers::CTRL).normalized()
            ))
        );
        assert_eq!(
            p.parse_one(&input[consumed..]),
            (
                1,
                Some(Event::KeyPress(
                    Key::new(KeyCode::Enter, KeyModifiers::empty()).normalized()
                ))
            )
        );
    }

    #[test]
    fn decoder_flag_lf_is_enter() {
        let mut p = Decoder::new(DecoderFlags::LF_IS_ENTER);
        for (bytes, code, modifiers) in [
            (b"\n".as_slice(), KeyCode::Enter, KeyModifiers::empty()),
            (b"\x1b\n", KeyCode::Enter, KeyModifiers::ALT),
            (b"\r", KeyCode::Enter, KeyModifiers::empty()),
            (b"\x1b[106;5u", KeyCode::Char('j'), KeyModifiers::CTRL),
        ] {
            assert_eq!(
                p.parse_one(bytes),
                (
                    bytes.len(),
                    Some(Event::KeyPress(Key::new(code, modifiers).normalized()))
                ),
                "for {bytes:?}"
            );
        }

        p.set_flags(DecoderFlags::LF_IS_ENTER | DecoderFlags::CTRL_M);
        assert_eq!(
            press(p.parse(b"\n")),
            Key::new(KeyCode::Enter, KeyModifiers::empty()).normalized()
        );
        assert_eq!(
            press(p.parse(b"\r")),
            Key::new(KeyCode::Char('m'), KeyModifiers::CTRL).normalized()
        );

        p.set_flags(DecoderFlags::empty());
        assert_eq!(
            press(p.parse(b"\n")),
            Key::new(KeyCode::Char('j'), KeyModifiers::CTRL).normalized()
        );
    }

    #[test]
    fn decoder_flag_ctrl_i_swaps_tab() {
        let mut p = Decoder::new(DecoderFlags::empty());
        assert_eq!(press(p.parse(b"\t")).code, KeyCode::Tab);

        let mut p = Decoder::new(DecoderFlags::CTRL_I);
        let k = press(p.parse(b"\t"));
        assert_eq!(k.code, KeyCode::Char('i'));
        assert_eq!(k.modifiers, KeyModifiers::CTRL);
    }

    #[test]
    fn decoder_flag_ctrl_m_swaps_enter() {
        let mut p = Decoder::new(DecoderFlags::empty());
        assert_eq!(press(p.parse(b"\r")).code, KeyCode::Enter);

        let mut p = Decoder::new(DecoderFlags::CTRL_M);
        let k = press(p.parse(b"\r"));
        assert_eq!(k.code, KeyCode::Char('m'));
        assert_eq!(k.modifiers, KeyModifiers::CTRL);
    }

    #[test]
    fn decoder_flag_ctrl_at_swaps_ctrl_space() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let k = press(p.parse(b"\x00"));
        assert_eq!(k.code, KeyCode::Space);
        assert_eq!(k.modifiers, KeyModifiers::CTRL);

        let mut p = Decoder::new(DecoderFlags::CTRL_AT);
        let k = press(p.parse(b"\x00"));
        assert_eq!(k.code, KeyCode::Char('@'));
        assert_eq!(k.modifiers, KeyModifiers::CTRL);
    }

    #[test]
    fn decoder_flag_backspace_is_delete() {
        let mut p = Decoder::new(DecoderFlags::empty());
        assert_eq!(press(p.parse(b"\x7f")).code, KeyCode::Backspace);

        let mut p = Decoder::new(DecoderFlags::DEL_IS_DELETE);
        assert_eq!(press(p.parse(b"\x7f")).code, KeyCode::Delete);
    }

    #[test]
    fn decoder_flag_ctrl_open_bracket_swaps_lone_esc() {
        // Default: lone ESC -> Escape.
        let p = Decoder::new(DecoderFlags::empty());
        let ev = p.expire_leading(0x1b).expect("expire returns event");
        match ev {
            Event::KeyPress(k) => assert_eq!(k.code, KeyCode::Escape),
            other => panic!("expected KeyPress(Escape), got {other:?}"),
        }

        // With CTRL_OPEN_BRACKET: lone ESC -> Ctrl+[.
        let p = Decoder::new(DecoderFlags::CTRL_OPEN_BRACKET);
        let ev = p.expire_leading(0x1b).expect("expire returns event");
        match ev {
            Event::KeyPress(k) => {
                assert_eq!(k.code, KeyCode::Char('['));
                assert_eq!(k.modifiers, KeyModifiers::CTRL);
            }
            other => panic!("expected Ctrl+[, got {other:?}"),
        }
    }

    #[test]
    fn decoder_flag_find_key_swaps_csi_1_tilde() {
        let mut p = Decoder::new(DecoderFlags::empty());
        assert_eq!(press(p.parse(b"\x1b[1~")).code, KeyCode::Home);

        let mut p = Decoder::new(DecoderFlags::FIND_KEY);
        assert_eq!(press(p.parse(b"\x1b[1~")).code, KeyCode::Find);

        // Code 7 (Home alias) is unaffected.
        let mut p = Decoder::new(DecoderFlags::FIND_KEY);
        assert_eq!(press(p.parse(b"\x1b[7~")).code, KeyCode::Home);
    }

    #[test]
    fn decoder_flag_select_key_swaps_csi_4_tilde() {
        let mut p = Decoder::new(DecoderFlags::empty());
        assert_eq!(press(p.parse(b"\x1b[4~")).code, KeyCode::End);

        let mut p = Decoder::new(DecoderFlags::SELECT_KEY);
        assert_eq!(press(p.parse(b"\x1b[4~")).code, KeyCode::Select);

        // Code 8 (End alias) is unaffected.
        let mut p = Decoder::new(DecoderFlags::SELECT_KEY);
        assert_eq!(press(p.parse(b"\x1b[8~")).code, KeyCode::End);
    }

    #[test]
    fn decoder_flag_find_key_swaps_urxvt_modifier_suffix() {
        // URxvt: ESC [ 1 $ -> Shift+Home; with FIND_KEY -> Shift+Find.
        let mut p = Decoder::new(DecoderFlags::FIND_KEY);
        let k = press(p.parse(b"\x1b[1$"));
        assert_eq!(k.code, KeyCode::Find);
        assert!(k.modifiers.contains(KeyModifiers::SHIFT));
    }

    #[test]
    fn escape_before_string_body_keeps_payload_out_of_timeout_fallback() {
        let mut p = Decoder::new(DecoderFlags::empty());
        assert_eq!(
            p.parse(b"\x1b\x1b]q"),
            vec![Event::KeyPress(Key::new(
                KeyCode::Escape,
                KeyModifiers::empty()
            ))],
        );
        assert!(!p.has_pending());
        assert!(p.drain().is_empty());
        assert_eq!(p.parse(b"\x1b\\"), vec![unknown(SequenceKind::Osc, b"q")]);
    }

    #[test]
    fn esc_esc_alone_waits_for_timeout_then_alt_esc() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // Before expiry, holding ESC ESC produces no event.
        assert_eq!(p.parse(b"\x1b\x1b"), vec![]);
        // After drain (timeout) the pair resolves to Alt+Esc.
        let events = p.drain();
        match events.as_slice() {
            [Event::KeyPress(k)] => {
                assert_eq!(k.code, KeyCode::Escape);
                assert_eq!(k.modifiers, KeyModifiers::ALT);
            }
            other => panic!("expected single Alt+Esc, got {other:?}"),
        }
    }

    #[test]
    fn esc_esc_arrow_promotes_to_alt_up() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let k = press(p.parse(b"\x1b\x1b[A"));
        assert_eq!(k.code, KeyCode::Up);
        assert_eq!(k.modifiers, KeyModifiers::ALT);
    }

    #[test]
    fn escape_before_kitty_repeat_stays_separate() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let events = p.parse(b"\x1b\x1b[97;1:2u");
        match events.as_slice() {
            [Event::KeyPress(escape), Event::KeyPress(repeat)] => {
                assert_eq!(escape.code, KeyCode::Escape);
                assert_eq!(escape.modifiers, KeyModifiers::empty());
                assert!(!escape.repeat);
                assert_eq!(repeat.code, KeyCode::Char('a'));
                assert_eq!(repeat.modifiers, KeyModifiers::empty());
                assert!(repeat.repeat);
            }
            other => panic!("expected Escape then a repeated KeyPress, got {other:?}"),
        }
    }

    #[test]
    fn esc_cr_is_alt_enter() {
        // The legacy spelling of Alt+Enter, and what an editor with no
        // Kitty keyboard support binds Shift+Enter to. What tells it apart
        // from a reader pressing Escape and then Enter is the escape
        // deadline, not a read boundary: the decoder holds a lone ESC across
        // reads, so a CR arriving in a later read is still Alt+Enter while
        // the deadline runs.
        let mut p = Decoder::new(DecoderFlags::empty());
        let k = press(p.parse(b"\x1b\r"));
        assert_eq!(k.code, KeyCode::Enter);
        assert_eq!(k.modifiers, KeyModifiers::ALT);
    }

    #[test]
    fn legacy_esc_lf_is_alt_ctrl_j() {
        for split in [false, true] {
            let mut p = Decoder::default();
            let events = if split {
                assert!(p.parse(b"\x1b").is_empty());
                p.parse(b"\n")
            } else {
                p.parse(b"\x1b\n")
            };
            assert_eq!(
                press(events),
                Key::new(KeyCode::Char('j'), KeyModifiers::ALT | KeyModifiers::CTRL).normalized()
            );
        }
    }

    #[test]
    fn esc_tab_is_alt_tab() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let k = press(p.parse(b"\x1b\t"));
        assert_eq!(k.code, KeyCode::Tab);
        assert_eq!(k.modifiers, KeyModifiers::ALT);
    }

    #[test]
    fn a_lone_escape_follows_the_flag_that_renames_it_wherever_it_lands() {
        // `0x1b` is the Escape key and `ctrl+[` both, so an application that
        // asked for the Ctrl reading means it on every path the byte can
        // resolve through, not only the one the source happens to take.
        let mut p = Decoder::new(DecoderFlags::CTRL_OPEN_BRACKET);
        assert!(p.parse(b"\x1b").is_empty(), "a lone ESC waits");
        let k = press(p.drain());
        assert_eq!(k.code, KeyCode::Char('['));
        assert_eq!(k.modifiers, KeyModifiers::CTRL);

        // And the inner one of a run, which the outer ESC promotes. The run
        // waits too: the inner ESC is a prefix until the deadline says it is
        // not.
        let mut p = Decoder::new(DecoderFlags::CTRL_OPEN_BRACKET);
        assert!(p.parse(b"\x1b\x1b").is_empty());
        let k = press(p.drain());
        assert_eq!(k.code, KeyCode::Char('['));
        assert_eq!(k.modifiers, KeyModifiers::CTRL | KeyModifiers::ALT);

        // And the one at the head of a sequence that never finished, which
        // resolves as its own key with the rest re-parsed after it.
        let mut p = Decoder::new(DecoderFlags::CTRL_OPEN_BRACKET);
        assert!(p.parse(b"\x1b[1").is_empty(), "a partial CSI waits");
        let events = p.drain();
        match events.as_slice() {
            [
                Event::KeyPress(esc),
                Event::KeyPress(bracket),
                Event::KeyPress(digit),
            ] => {
                assert_eq!(esc.code, KeyCode::Char('['));
                assert_eq!(esc.modifiers, KeyModifiers::CTRL);
                assert_eq!(bracket.code, KeyCode::Char('['));
                assert_eq!(bracket.modifiers, KeyModifiers::empty());
                assert_eq!(digit.code, KeyCode::Char('1'));
                assert_eq!(digit.modifiers, KeyModifiers::empty());
            }
            other => panic!("expected [ctrl+[, '[', '1'], got {other:?}"),
        }
    }

    /// Without the flag the same bytes are the Escape key, which is what a
    /// terminal means by them.
    #[test]
    fn a_lone_escape_is_the_escape_key_by_default() {
        let mut p = Decoder::new(DecoderFlags::empty());
        assert!(p.parse(b"\x1b").is_empty());
        let k = press(p.drain());
        assert_eq!(k.code, KeyCode::Escape);
        assert_eq!(k.modifiers, KeyModifiers::empty());
    }

    #[test]
    fn esc_nul_is_alt_ctrl_space() {
        // Every C0 byte has a key in the bare mapping, so every one of them
        // has an Alt spelling. `0x00` is the one at the bottom of the range.
        let mut p = Decoder::new(DecoderFlags::empty());
        let k = press(p.parse(b"\x1b\x00"));
        assert_eq!(k.code, KeyCode::Space);
        assert_eq!(k.modifiers, KeyModifiers::ALT | KeyModifiers::CTRL);
    }

    #[test]
    fn esc_the_top_of_the_c0_range_is_alt_ctrl_punctuation() {
        // `0x1c` to `0x1f` are Ctrl+\, Ctrl+], Ctrl+^ and Ctrl+_, which sit
        // above the Ctrl-letter range and were reached by no Alt spelling.
        for (byte, glyph) in [(0x1c_u8, '\\'), (0x1d, ']'), (0x1e, '^'), (0x1f, '_')] {
            let mut p = Decoder::new(DecoderFlags::empty());
            let k = press(p.parse(&[0x1b, byte]));
            assert_eq!(k.code, KeyCode::Char(glyph), "for {byte:#04x}");
            assert_eq!(
                k.modifiers,
                KeyModifiers::ALT | KeyModifiers::CTRL,
                "for {byte:#04x}"
            );
        }
    }

    #[test]
    fn esc_del_follows_the_flag_that_renames_the_bare_byte() {
        // `DEL_IS_DELETE` renames a bare `0x7f`, and the prefixed form
        // is the same key with Alt because it is asked for rather than
        // named again.
        let mut p = Decoder::new(DecoderFlags::empty());
        let k = press(p.parse(b"\x1b\x7f"));
        assert_eq!(k.code, KeyCode::Backspace);
        assert_eq!(k.modifiers, KeyModifiers::ALT);

        let mut p = Decoder::new(DecoderFlags::DEL_IS_DELETE);
        let k = press(p.parse(b"\x1b\x7f"));
        assert_eq!(k.code, KeyCode::Delete);
        assert_eq!(k.modifiers, KeyModifiers::ALT);
    }

    #[test]
    fn esc_cr_follows_the_flag_that_renames_the_bare_byte() {
        // `CTRL_M` makes a bare `0x0d` Ctrl+M rather than Enter. The
        // prefixed form is the same key with Alt added, because it is
        // decoded by asking the bare mapping rather than by naming the key
        // again.
        let mut p = Decoder::new(DecoderFlags::CTRL_M);
        let k = press(p.parse(b"\x1b\r"));
        assert_eq!(k.code, KeyCode::Char('m'));
        assert_eq!(k.modifiers, KeyModifiers::ALT | KeyModifiers::CTRL);

        let mut p = Decoder::new(DecoderFlags::CTRL_I);
        let k = press(p.parse(b"\x1b\t"));
        assert_eq!(k.code, KeyCode::Char('i'));
        assert_eq!(k.modifiers, KeyModifiers::ALT | KeyModifiers::CTRL);
    }

    #[test]
    fn a_cr_in_a_later_read_still_joins_the_escape_before_it() {
        // The decoder holds a lone ESC across reads, so what separates
        // `alt+enter` from Escape-then-Enter is the deadline rather than a
        // read boundary. This is the half that keeps `alt+enter` working
        // when the two bytes land in different reads.
        let mut p = Decoder::new(DecoderFlags::empty());
        assert!(p.parse(b"\x1b").is_empty(), "a lone ESC waits");
        let k = press(p.parse(b"\r"));
        assert_eq!(k.code, KeyCode::Enter);
        assert_eq!(k.modifiers, KeyModifiers::ALT);
    }

    #[test]
    fn a_lone_esc_still_waits_for_its_timeout_before_enter() {
        // Escape typed on its own, and Enter afterwards: the two are
        // separate keys, which is what the timeout is for. Nothing resolves
        // until it expires.
        let mut p = Decoder::new(DecoderFlags::empty());
        assert!(p.parse(b"\x1b").is_empty(), "a lone ESC waits");
        // What `EventSource::expire_partial` does once the deadline has
        // passed, before it reads again: it drains the parser, which
        // resolves the buffered ESC. Only then has the Enter nothing left to
        // attach to. Feeding the CR without draining first would join them,
        // whichever read it came in on.
        let mut events = p.drain();
        events.extend(p.parse(b"\r"));
        match events.as_slice() {
            [Event::KeyPress(esc), Event::KeyPress(enter)] => {
                assert_eq!(esc.code, KeyCode::Escape);
                assert_eq!(esc.modifiers, KeyModifiers::empty());
                assert_eq!(enter.code, KeyCode::Enter);
                assert_eq!(enter.modifiers, KeyModifiers::empty());
            }
            other => panic!("expected [Esc, Enter], got {other:?}"),
        }
    }

    #[test]
    fn esc_esc_printable_yields_lone_esc_then_alt_char() {
        // ESC ESC <printable>: the inner ESC <printable> already
        // resolves to Alt+<printable>, so the outer ESC has nothing
        // new to add and lands as a standalone Esc keypress first.
        let mut p = Decoder::new(DecoderFlags::empty());
        let events = p.parse(b"\x1b\x1ba");
        match events.as_slice() {
            [Event::KeyPress(esc), Event::KeyPress(alt_a)] => {
                assert_eq!(esc.code, KeyCode::Escape);
                assert!(!esc.modifiers.contains(KeyModifiers::ALT));
                assert_eq!(alt_a.code, KeyCode::Char('a'));
                assert_eq!(alt_a.modifiers, KeyModifiers::ALT);
            }
            other => panic!("expected [Esc, Alt+a], got {other:?}"),
        }
    }

    #[test]
    fn esc_esc_modified_arrow_compounds_alt() {
        // Shift+Up via CSI 1;2A, prefixed with another ESC -> Shift+Alt+Up.
        let mut p = Decoder::new(DecoderFlags::empty());
        let k = press(p.parse(b"\x1b\x1b[1;2A"));
        assert_eq!(k.code, KeyCode::Up);
        assert!(k.modifiers.contains(KeyModifiers::ALT));
        assert!(k.modifiers.contains(KeyModifiers::SHIFT));
    }

    #[test]
    fn esc_esc_non_key_emits_lone_esc_then_inner() {
        // ESC followed by a focus-in (CSI I, non-key). The leading ESC has
        // nothing to promote, so it lands as a standalone Esc keypress and
        // FocusIn follows on the next iteration.
        let mut p = Decoder::new(DecoderFlags::empty());
        let events = p.parse(b"\x1b\x1b[I");
        match events.as_slice() {
            [Event::KeyPress(k), Event::FocusIn] => {
                assert_eq!(k.code, KeyCode::Escape);
                assert!(!k.modifiers.contains(KeyModifiers::ALT));
            }
            other => panic!("expected [Esc, FocusIn], got {other:?}"),
        }
    }

    #[test]
    fn triple_esc_then_arrow_yields_lone_esc_then_alt_up() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let events = p.parse(b"\x1b\x1b\x1b[A");
        match events.as_slice() {
            [Event::KeyPress(esc), Event::KeyPress(alt_up)] => {
                assert_eq!(esc.code, KeyCode::Escape);
                assert!(!esc.modifiers.contains(KeyModifiers::ALT));
                assert_eq!(alt_up.code, KeyCode::Up);
                assert_eq!(alt_up.modifiers, KeyModifiers::ALT);
            }
            other => panic!("expected [Esc, Alt+Up], got {other:?}"),
        }
    }

    #[test]
    fn triple_esc_alone_drains_to_lone_esc_then_alt_esc() {
        let mut p = Decoder::new(DecoderFlags::empty());
        assert_eq!(p.parse(b"\x1b\x1b\x1b"), vec![]);
        let events = p.drain();
        match events.as_slice() {
            [Event::KeyPress(esc), Event::KeyPress(alt_esc)] => {
                assert_eq!(esc.code, KeyCode::Escape);
                assert!(!esc.modifiers.contains(KeyModifiers::ALT));
                assert_eq!(alt_esc.code, KeyCode::Escape);
                assert_eq!(alt_esc.modifiers, KeyModifiers::ALT);
            }
            other => panic!("expected [Esc, Alt+Esc], got {other:?}"),
        }
    }

    #[test]
    fn esc_alt_letter_unchanged() {
        // Regression: a single ESC + printable still resolves to Alt+<char>
        // with no extra events.
        let mut p = Decoder::new(DecoderFlags::empty());
        let k = press(p.parse(b"\x1ba"));
        assert_eq!(k.code, KeyCode::Char('a'));
        assert_eq!(k.modifiers, KeyModifiers::ALT);
    }

    #[test]
    fn esc_utf8_character_is_alt_character() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let k = press(p.parse("\x1bö".as_bytes()));
        assert_eq!(k.code, KeyCode::Char('ö'));
        assert_eq!(k.modifiers, KeyModifiers::ALT);
        assert_eq!(k.text, None);
    }

    #[test]
    fn esc_utf8_character_split_across_reads_waits_for_the_rest() {
        let mut p = Decoder::new(DecoderFlags::empty());
        assert!(p.parse(b"\x1b\xf0\x9f").is_empty());
        let k = press(p.parse(b"\x9a\x80"));
        assert_eq!(k.code, KeyCode::Char('🚀'));
        assert_eq!(k.modifiers, KeyModifiers::ALT);

        // The escape timeout still separates the Escape from a partial character.
        let mut p = Decoder::new(DecoderFlags::empty());
        assert!(p.parse(b"\x1b\xc3").is_empty());
        let events = p.drain();
        let [Event::KeyPress(esc), Event::Unknown { .. }] = events.as_slice() else {
            panic!("expected [Esc, Unknown], got {events:?}");
        };
        assert_eq!(esc.code, KeyCode::Escape);
        assert_eq!(esc.modifiers, KeyModifiers::empty());
    }

    #[test]
    fn esc_invalid_utf8_is_a_lone_escape() {
        // C3 needs a continuation byte; `a` is not one.
        let mut p = Decoder::new(DecoderFlags::empty());
        let events = p.parse(b"\x1b\xc3a");
        let [Event::KeyPress(esc), Event::KeyPress(a)] = events.as_slice() else {
            panic!("expected [Esc, a], got {events:?}");
        };
        assert_eq!(esc.code, KeyCode::Escape);
        assert_eq!(esc.modifiers, KeyModifiers::empty());
        assert_eq!(a.code, KeyCode::Char('a'));
        assert_eq!(a.modifiers, KeyModifiers::empty());
    }

    #[test]
    fn esc_run_drains_letters_and_holds_trailing_esc() {
        // `\x1babc\x1b` (no timeout) drains Alt+a, b, c and leaves the
        // trailing ESC pending for the next event or timeout.
        let mut p = Decoder::new(DecoderFlags::empty());
        let events = p.parse(b"\x1babc\x1b");
        match events.as_slice() {
            [
                Event::KeyPress(alt_a),
                Event::KeyPress(b),
                Event::KeyPress(c),
            ] => {
                assert_eq!(alt_a.code, KeyCode::Char('a'));
                assert_eq!(alt_a.modifiers, KeyModifiers::ALT);
                assert_eq!(b.code, KeyCode::Char('b'));
                assert!(b.modifiers.is_empty());
                assert_eq!(c.code, KeyCode::Char('c'));
                assert!(c.modifiers.is_empty());
            }
            other => panic!("expected [Alt+a, b, c], got {other:?}"),
        }
        // The trailing ESC resolves on timeout.
        let tail = p.drain();
        match tail.as_slice() {
            [Event::KeyPress(esc)] => {
                assert_eq!(esc.code, KeyCode::Escape);
                assert!(esc.modifiers.is_empty());
            }
            other => panic!("expected trailing Esc, got {other:?}"),
        }
    }

    /// Kitty keyboard event-type sub-parameter (`params[1]:1`) must
    /// be honoured for non-CSI-u keys (cursor keys, function keys
    /// CSI P/Q/S, navigation keys CSI ~). Without it, key release and
    /// repeat lose their event metadata, leading to duplicate
    /// shortcut handling on the host application.
    #[test]
    fn kitty_event_type_release_for_csi_tilde_navigation_key() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // CSI 6;6:3~  =  PageDown, mods=Ctrl+Shift, event-type=release
        let evs = p.parse(b"\x1b[6;6:3~");
        match evs.as_slice() {
            [Event::KeyRelease(k)] => {
                assert_eq!(k.code, KeyCode::PageDown);
                assert_eq!(k.modifiers, KeyModifiers::CTRL | KeyModifiers::SHIFT);
                assert!(!k.repeat);
            }
            other => panic!("expected single KeyRelease, got {other:?}"),
        }
    }

    #[test]
    fn kitty_event_type_repeat_for_csi_tilde_navigation_key() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // CSI 6;6:2~  =  PageDown, mods=Ctrl+Shift, event-type=repeat
        let evs = p.parse(b"\x1b[6;6:2~");
        match evs.as_slice() {
            [Event::KeyPress(k)] => {
                assert_eq!(k.code, KeyCode::PageDown);
                assert_eq!(k.modifiers, KeyModifiers::CTRL | KeyModifiers::SHIFT);
                assert!(k.repeat);
            }
            other => panic!("expected single repeated KeyPress, got {other:?}"),
        }
    }

    #[test]
    fn kitty_event_type_release_for_csi_cursor_key() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // CSI 1;6:3 A  =  Up, mods=Ctrl+Shift, event-type=release
        let evs = p.parse(b"\x1b[1;6:3A");
        match evs.as_slice() {
            [Event::KeyRelease(k)] => {
                assert_eq!(k.code, KeyCode::Up);
                assert_eq!(k.modifiers, KeyModifiers::CTRL | KeyModifiers::SHIFT);
                assert!(!k.repeat);
            }
            other => panic!("expected single KeyRelease, got {other:?}"),
        }
    }

    #[test]
    fn kitty_event_type_repeat_for_csi_cursor_key() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // CSI 1;6:2 A  =  Up, mods=Ctrl+Shift, event-type=repeat
        let evs = p.parse(b"\x1b[1;6:2A");
        match evs.as_slice() {
            [Event::KeyPress(k)] => {
                assert_eq!(k.code, KeyCode::Up);
                assert_eq!(k.modifiers, KeyModifiers::CTRL | KeyModifiers::SHIFT);
                assert!(k.repeat);
            }
            other => panic!("expected single repeated KeyPress, got {other:?}"),
        }
    }

    #[test]
    fn kitty_event_type_release_for_csi_function_key() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // CSI 1;3:3 P  =  F1, mods=Alt, event-type=release
        let evs = p.parse(b"\x1b[1;3:3P");
        match evs.as_slice() {
            [Event::KeyRelease(k)] => {
                assert_eq!(k.code, KeyCode::F(1));
                assert_eq!(k.modifiers, KeyModifiers::ALT);
            }
            other => panic!("expected single KeyRelease, got {other:?}"),
        }
    }

    #[test]
    fn kitty_event_type_release_for_csi_z_shift_tab() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // CSI 1;2:3 Z  =  Shift+Tab, event-type=release
        let evs = p.parse(b"\x1b[1;2:3Z");
        match evs.as_slice() {
            [Event::KeyRelease(k)] => {
                assert_eq!(k.code, KeyCode::Tab);
                assert_eq!(k.modifiers, KeyModifiers::SHIFT);
            }
            other => panic!("expected single KeyRelease, got {other:?}"),
        }
    }

    /// Default phase (no event-type sub-param): keys still decode as
    /// press. Guards against the helper accidentally treating "absent"
    /// as "release".
    #[test]
    fn kitty_event_type_absent_defaults_to_press() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // CSI 6;6~  =  PageDown, mods=Ctrl+Shift, no event-type
        let k = press(p.parse(b"\x1b[6;6~"));
        assert_eq!(k.code, KeyCode::PageDown);
        assert_eq!(k.modifiers, KeyModifiers::CTRL | KeyModifiers::SHIFT);
    }

    // ---------------------------------------------------------------
    // Shifted-input coverage across decoder paths and scripts.
    //
    // Each block exercises one entry point with the same set of
    // codepoints so regressions in case-folding, shifted_key
    // synthesis, and text auto-population surface uniformly.
    // ---------------------------------------------------------------

    // --- Bare-byte path (ASCII) ------------------------------------

    #[test]
    fn bare_ascii_uppercase_letter_canonicalizes() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let k = press(p.parse(b"A"));
        assert_eq!(k.code, KeyCode::Char('a'));
        assert_eq!(k.shifted_key, Some('A'));
        assert!(k.modifiers.contains(KeyModifiers::SHIFT));
        assert_eq!(k.text.as_deref(), Some("A"));
    }

    #[test]
    fn bare_ascii_lowercase_letter_unshifted() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let k = press(p.parse(b"a"));
        assert_eq!(k.code, KeyCode::Char('a'));
        assert_eq!(k.shifted_key, None);
        assert!(k.modifiers.is_empty());
        assert_eq!(k.text.as_deref(), Some("a"));
    }

    #[test]
    fn bare_ascii_digit_no_case_variant() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let k = press(p.parse(b"1"));
        assert_eq!(k.code, KeyCode::Char('1'));
        assert_eq!(k.shifted_key, None);
        assert_eq!(k.text.as_deref(), Some("1"));
    }

    // --- UTF-8 path ------------------------------------------------

    #[test]
    fn utf8_cyrillic_uppercase_canonicalizes() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // Ц = U+0426 = 0xD0 0xA6
        let k = press(p.parse("Ц".as_bytes()));
        assert_eq!(k.code, KeyCode::Char('ц'));
        assert_eq!(k.shifted_key, Some('Ц'));
        assert!(k.modifiers.contains(KeyModifiers::SHIFT));
        assert_eq!(k.text.as_deref(), Some("Ц"));
    }

    #[test]
    fn utf8_cyrillic_lowercase_unshifted() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let k = press(p.parse("ц".as_bytes()));
        assert_eq!(k.code, KeyCode::Char('ц'));
        assert_eq!(k.shifted_key, None);
        assert!(k.modifiers.is_empty());
        assert_eq!(k.text.as_deref(), Some("ц"));
    }

    #[test]
    fn utf8_greek_uppercase_canonicalizes() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let k = press(p.parse("Α".as_bytes()));
        assert_eq!(k.code, KeyCode::Char('α'));
        assert_eq!(k.shifted_key, Some('Α'));
        assert!(k.modifiers.contains(KeyModifiers::SHIFT));
        assert_eq!(k.text.as_deref(), Some("Α"));
    }

    #[test]
    fn utf8_german_eszett_no_uppercase_single_cp() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // 'ß' uppercases to "SS" (multi-cp) — helper leaves it alone,
        // but text auto-populates with the original codepoint.
        let k = press(p.parse("ß".as_bytes()));
        assert_eq!(k.code, KeyCode::Char('ß'));
        assert_eq!(k.shifted_key, None);
        assert!(k.modifiers.is_empty());
        assert_eq!(k.text.as_deref(), Some("ß"));
    }

    #[test]
    fn utf8_turkish_i_with_dot_multi_codepoint_lower() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // 'İ' lowercases to "i\u{307}" (multi-cp); helper bails.
        let k = press(p.parse("İ".as_bytes()));
        assert_eq!(k.code, KeyCode::Char('İ'));
        assert_eq!(k.shifted_key, None);
        assert_eq!(k.text.as_deref(), Some("İ"));
    }

    #[test]
    fn utf8_arabic_no_case_variant() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // Arabic letter alef — no case folding.
        let k = press(p.parse("ا".as_bytes()));
        assert_eq!(k.code, KeyCode::Char('ا'));
        assert_eq!(k.shifted_key, None);
        assert!(k.modifiers.is_empty());
        assert_eq!(k.text.as_deref(), Some("ا"));
    }

    #[test]
    fn utf8_hebrew_no_case_variant() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // Hebrew letter alef — no case folding.
        let k = press(p.parse("א".as_bytes()));
        assert_eq!(k.code, KeyCode::Char('א'));
        assert_eq!(k.shifted_key, None);
        assert!(k.modifiers.is_empty());
        assert_eq!(k.text.as_deref(), Some("א"));
    }

    // --- Kitty CSI u path -----------------------------------------

    #[test]
    fn kitty_csi_u_cyrillic_uppercase() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // 'Ц' = 1062. Bare kitty CSI u with no shifted/base reported.
        let k = press(p.parse(b"\x1b[1062u"));
        assert_eq!(k.code, KeyCode::Char('ц'));
        assert_eq!(k.shifted_key, Some('Ц'));
        assert!(k.modifiers.contains(KeyModifiers::SHIFT));
        assert_eq!(k.text.as_deref(), Some("Ц"));
    }

    #[test]
    fn kitty_csi_u_cyrillic_lowercase_with_shift() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // 'ц' = 1094, modifiers=Shift (mod value 2 = 1<<0 + 1).
        let k = press(p.parse(b"\x1b[1094;2u"));
        assert_eq!(k.code, KeyCode::Char('ц'));
        assert_eq!(k.shifted_key, Some('Ц'));
        assert!(k.modifiers.contains(KeyModifiers::SHIFT));
        assert_eq!(k.text.as_deref(), Some("Ц"));
    }

    #[test]
    fn kitty_csi_u_greek_uppercase() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // 'Α' = 913
        let k = press(p.parse(b"\x1b[913u"));
        assert_eq!(k.code, KeyCode::Char('α'));
        assert_eq!(k.shifted_key, Some('Α'));
        assert!(k.modifiers.contains(KeyModifiers::SHIFT));
        assert_eq!(k.text.as_deref(), Some("Α"));
    }

    #[test]
    fn kitty_csi_u_turkish_multi_cp_lower_passthrough() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // 'İ' = 304, lowercases to "i\u{307}" — helper leaves it alone.
        let k = press(p.parse(b"\x1b[304u"));
        assert_eq!(k.code, KeyCode::Char('İ'));
        assert_eq!(k.shifted_key, None);
        assert_eq!(k.text.as_deref(), Some("İ"));
    }

    #[test]
    fn kitty_csi_u_arabic_with_shift_no_synthesis() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // 'ا' = 1575, modifiers=Shift. No case variant; shifted_key
        // stays None; text still surfaces the typed glyph.
        let k = press(p.parse(b"\x1b[1575;2u"));
        assert_eq!(k.code, KeyCode::Char('ا'));
        assert_eq!(k.shifted_key, None);
        assert!(k.modifiers.contains(KeyModifiers::SHIFT));
        assert_eq!(k.text.as_deref(), Some("ا"));
    }

    // --- modifyOtherKeys-2 path -----------------------------------

    #[test]
    fn mok2_cyrillic_uppercase_letter() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // CSI 27 ; 1 ; 1062 ~  (no modifier, codepoint 'Ц')
        let k = press(p.parse(b"\x1b[27;1;1062~"));
        assert_eq!(k.code, KeyCode::Char('ц'));
        assert_eq!(k.shifted_key, Some('Ц'));
        assert!(k.modifiers.contains(KeyModifiers::SHIFT));
        assert_eq!(k.text.as_deref(), Some("Ц"));
    }

    #[test]
    fn mok2_greek_lowercase_with_shift() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // CSI 27 ; 2 ; 945 ~  (Shift, codepoint 'α'); '2' encodes Shift.
        let k = press(p.parse(b"\x1b[27;2;945~"));
        assert_eq!(k.code, KeyCode::Char('α'));
        assert_eq!(k.shifted_key, Some('Α'));
        assert!(k.modifiers.contains(KeyModifiers::SHIFT));
        assert_eq!(k.text.as_deref(), Some("Α"));
    }

    #[test]
    fn mok2_ctrl_cyrillic_suppresses_text() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // CSI 27 ; 5 ; 1094 ~  (Ctrl, codepoint 'ц')
        let k = press(p.parse(b"\x1b[27;5;1094~"));
        assert_eq!(k.code, KeyCode::Char('ц'));
        assert!(k.modifiers.contains(KeyModifiers::CTRL));
        assert!(k.text.is_none());
    }

    // --- win32 input mode -----------------------------------------

    #[test]
    fn win32_uppercase_letter_with_shift_only() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // 'A' (vk=0x41=65), Shift (cks=0x10=16), key down, repeat 1.
        let evs = p.parse(b"\x1b[65;30;65;1;16;1_");
        let Event::KeyPress(k) = evs.into_iter().next().unwrap() else {
            panic!()
        };
        assert_eq!(k.code, KeyCode::Char('a'));
        assert_eq!(k.shifted_key, Some('A'));
        assert!(k.modifiers.contains(KeyModifiers::SHIFT));
        assert_eq!(k.text.as_deref(), Some("A"));
    }

    #[test]
    fn win32_uppercase_letter_via_caps_lock_no_synthetic_shift() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // 'A' produced by CapsLock alone (cks=0x80=128), key down.
        let evs = p.parse(b"\x1b[65;30;65;1;128;1_");
        let Event::KeyPress(k) = evs.into_iter().next().unwrap() else {
            panic!()
        };
        assert_eq!(k.code, KeyCode::Char('a'));
        assert_eq!(k.shifted_key, Some('A'));
        assert!(k.modifiers.contains(KeyModifiers::CAPS_LOCK));
        assert!(
            !k.modifiers.contains(KeyModifiers::SHIFT),
            "CapsLock alone must not synthesize SHIFT"
        );
        assert_eq!(k.text.as_deref(), Some("A"));
    }

    #[test]
    fn win32_lowercase_letter_via_shift_plus_caps_lock() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // 'a' produced by Shift+CapsLock (cks=0x10|0x80=144), key down.
        let evs = p.parse(b"\x1b[65;30;97;1;144;1_");
        let Event::KeyPress(k) = evs.into_iter().next().unwrap() else {
            panic!()
        };
        assert_eq!(k.code, KeyCode::Char('a'));
        assert_eq!(k.shifted_key, Some('A'));
        assert!(k.modifiers.contains(KeyModifiers::SHIFT));
        assert!(k.modifiers.contains(KeyModifiers::CAPS_LOCK));
        assert_eq!(k.text.as_deref(), Some("a"));
    }

    #[test]
    fn win32_cyrillic_uppercase_letter_with_shift() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // 'Ц' = U+0426 = 1062, vk arbitrary, cks Shift only.
        let evs = p.parse(b"\x1b[65;30;1062;1;16;1_");
        let Event::KeyPress(k) = evs.into_iter().next().unwrap() else {
            panic!()
        };
        assert_eq!(k.code, KeyCode::Char('ц'));
        assert_eq!(k.shifted_key, Some('Ц'));
        assert!(k.modifiers.contains(KeyModifiers::SHIFT));
        assert_eq!(k.text.as_deref(), Some("Ц"));
    }

    // --- Legacy fixterms CSI u shape -----------------------------------
    //
    // Fixterms predates the kitty extension and uses bare
    // `CSI codepoint ; mods u` with no shifted/base subparams. The
    // modifier value follows the same 1-based scheme kitty uses, so
    // these sequences round-trip through the kitty decoder unchanged.

    #[test]
    fn fixterms_bare_uppercase_letter_canonicalizes() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let k = press(p.parse(b"\x1b[65u"));
        assert_eq!(k.code, KeyCode::Char('a'));
        assert_eq!(k.shifted_key, Some('A'));
        assert!(k.modifiers.contains(KeyModifiers::SHIFT));
        assert_eq!(k.text.as_deref(), Some("A"));
    }

    #[test]
    fn fixterms_shift_lowercase_letter_synthesizes_shifted() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // CSI 97;2 u = 'a' + Shift.
        let k = press(p.parse(b"\x1b[97;2u"));
        assert_eq!(k.code, KeyCode::Char('a'));
        assert_eq!(k.shifted_key, Some('A'));
        assert!(k.modifiers.contains(KeyModifiers::SHIFT));
        assert_eq!(k.text.as_deref(), Some("A"));
    }

    #[test]
    fn fixterms_ctrl_letter_suppresses_text() {
        let mut p = Decoder::new(DecoderFlags::empty());
        // CSI 97;5 u = Ctrl+a.
        let k = press(p.parse(b"\x1b[97;5u"));
        assert_eq!(k.code, KeyCode::Char('a'));
        assert!(k.modifiers.contains(KeyModifiers::CTRL));
        assert!(k.text.is_none());
        assert_eq!(k.shifted_key, None);
    }

    // --- Cross-decoder identity ----------------------------------------
    //
    // For a given logical press, every decoder path must produce a Key
    // whose (code, modifiers) match — that pair is the binding identity
    // used by `==` and `Hash`. Informational fields (`text`,
    // `shifted_key`, `base_key`) may legitimately differ depending on
    // which kitty enhancement flags the terminal advertises.

    fn first_press(p: &mut Decoder, bytes: &[u8]) -> Key {
        let evs = p.parse(bytes);
        let Event::KeyPress(k) = evs.into_iter().next().unwrap() else {
            panic!("expected KeyPress, got something else")
        };
        k
    }

    #[test]
    fn cross_decoder_plain_a_matches() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let bare = first_press(&mut p, b"a");
        let mut p = Decoder::new(DecoderFlags::empty());
        let kitty_bare = first_press(&mut p, b"\x1b[97u");
        let mut p = Decoder::new(DecoderFlags::empty());
        // Kitty with associated text (no shifted/base).
        let kitty_text = first_press(&mut p, b"\x1b[97;1;97u");
        let mut p = Decoder::new(DecoderFlags::empty());
        // Kitty with alternate keys.
        let kitty_alt = first_press(&mut p, b"\x1b[97:97:97u");
        let mut p = Decoder::new(DecoderFlags::empty());
        let mok2 = first_press(&mut p, b"\x1b[27;1;97~");
        assert_eq!(bare, kitty_bare);
        assert_eq!(bare, kitty_text);
        assert_eq!(bare, kitty_alt);
        assert_eq!(bare, mok2);
    }

    #[test]
    fn cross_decoder_shift_a_matches() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let bare = first_press(&mut p, b"A");
        let mut p = Decoder::new(DecoderFlags::empty());
        let kitty_bare = first_press(&mut p, b"\x1b[65u");
        let mut p = Decoder::new(DecoderFlags::empty());
        // Kitty all-keys: codepoint stays unshifted (97), modifier=2 (Shift).
        let kitty_all = first_press(&mut p, b"\x1b[97;2u");
        let mut p = Decoder::new(DecoderFlags::empty());
        // Kitty alt-keys: code:shifted:base.
        let kitty_alt = first_press(&mut p, b"\x1b[97:65:97;2u");
        let mut p = Decoder::new(DecoderFlags::empty());
        // Kitty assoc-text: text codepoint 65 ('A').
        let kitty_text = first_press(&mut p, b"\x1b[97;2;65u");
        let mut p = Decoder::new(DecoderFlags::empty());
        let mok2 = first_press(&mut p, b"\x1b[27;2;97~");
        assert_eq!(bare, kitty_bare);
        assert_eq!(bare, kitty_all);
        assert_eq!(bare, kitty_alt);
        assert_eq!(bare, kitty_text);
        assert_eq!(bare, mok2);
    }

    #[test]
    fn cross_decoder_ctrl_a_matches() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let bare = first_press(&mut p, b"\x01");
        let mut p = Decoder::new(DecoderFlags::empty());
        let kitty = first_press(&mut p, b"\x1b[97;5u");
        let mut p = Decoder::new(DecoderFlags::empty());
        let mok2 = first_press(&mut p, b"\x1b[27;5;97~");
        assert_eq!(bare, kitty);
        assert_eq!(bare, mok2);
    }

    #[test]
    fn cross_decoder_alt_a_matches() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let bare = first_press(&mut p, b"\x1ba");
        let mut p = Decoder::new(DecoderFlags::empty());
        let kitty = first_press(&mut p, b"\x1b[97;3u");
        let mut p = Decoder::new(DecoderFlags::empty());
        let mok2 = first_press(&mut p, b"\x1b[27;3;97~");
        assert_eq!(bare, kitty);
        assert_eq!(bare, mok2);
    }

    #[test]
    fn cross_decoder_cyrillic_upper_matches() {
        // 'Ц' = U+0426 = 0xD0 0xA6.
        let mut p = Decoder::new(DecoderFlags::empty());
        let utf8 = first_press(&mut p, "Ц".as_bytes());
        let mut p = Decoder::new(DecoderFlags::empty());
        // Kitty bare codepoint for Ц.
        let kitty_bare = first_press(&mut p, b"\x1b[1062u");
        let mut p = Decoder::new(DecoderFlags::empty());
        // Kitty all-keys for Shift+ц: code stays lowercase, mod=2.
        let kitty_all = first_press(&mut p, b"\x1b[1094;2u");
        let mut p = Decoder::new(DecoderFlags::empty());
        // Kitty alt-keys: code:shifted (Ц).
        let kitty_alt = first_press(&mut p, b"\x1b[1094:1062;2u");
        assert_eq!(utf8, kitty_bare);
        assert_eq!(utf8, kitty_all);
        assert_eq!(utf8, kitty_alt);
    }

    #[test]
    fn cross_decoder_shift_tab_matches() {
        // Bare CSI Z, kitty, and MOK2 all decode Shift+Tab to the
        // same canonical form (Tab + SHIFT).
        let mut p = Decoder::new(DecoderFlags::empty());
        let bare = first_press(&mut p, b"\x1b[Z");
        let mut p = Decoder::new(DecoderFlags::empty());
        let kitty = first_press(&mut p, b"\x1b[9;2u");
        let mut p = Decoder::new(DecoderFlags::empty());
        let mok2 = first_press(&mut p, b"\x1b[27;2;9~");
        assert_eq!(bare, kitty);
        assert_eq!(bare, mok2);
    }

    #[test]
    fn cross_decoder_enter_matches() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let bare = first_press(&mut p, b"\r");
        let mut p = Decoder::new(DecoderFlags::empty());
        let kitty = first_press(&mut p, b"\x1b[13u");
        let mut p = Decoder::new(DecoderFlags::empty());
        let mok2 = first_press(&mut p, b"\x1b[27;1;13~");
        assert_eq!(bare, kitty);
        assert_eq!(bare, mok2);
    }

    #[test]
    fn cross_decoder_escape_matches() {
        let mut p = Decoder::new(DecoderFlags::empty());
        let kitty = first_press(&mut p, b"\x1b[27u");
        let mut p = Decoder::new(DecoderFlags::empty());
        let mok2 = first_press(&mut p, b"\x1b[27;1;27~");
        assert_eq!(kitty, mok2);
        assert_eq!(kitty.code, KeyCode::Escape);
    }

    /// Decode each encoding through a fresh decoder, return all keys
    /// labelled with their source name, and assert they all compare
    /// equal to the first one.
    fn assert_all_equal(cases: &[(&str, &[u8])]) -> Key {
        assert!(!cases.is_empty());
        let mut decoded: Vec<(&str, Key)> = Vec::with_capacity(cases.len());
        for (name, bytes) in cases {
            let mut p = Decoder::new(DecoderFlags::empty());
            decoded.push((name, first_press(&mut p, bytes)));
        }
        let (first_name, first) = &decoded[0];
        for (name, k) in &decoded[1..] {
            assert_eq!(
                first, k,
                "cross-decoder mismatch: {first_name} ({first:?}) != {name} ({k:?})"
            );
        }
        decoded.into_iter().next().unwrap().1
    }

    fn assert_all_hash_equal(cases: &[(&str, &[u8])]) {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hashes: Vec<(&str, u64)> = Vec::new();
        for (name, bytes) in cases {
            let mut p = Decoder::new(DecoderFlags::empty());
            let k = first_press(&mut p, bytes);
            let mut h = DefaultHasher::new();
            k.hash(&mut h);
            hashes.push((name, h.finish()));
        }
        let (first_name, first_hash) = hashes[0];
        for (name, h) in &hashes[1..] {
            assert_eq!(
                first_hash, *h,
                "hash mismatch: {first_name} != {name} ({first_hash:x} vs {h:x})"
            );
        }
    }

    // --- Modifier combinations -----------------------------------------

    #[test]
    fn cross_decoder_ctrl_shift_a_matches() {
        // Bare encoding cannot distinguish Ctrl+Shift+a from Ctrl+a, so
        // it is excluded here intentionally.
        let key = assert_all_equal(&[
            ("kitty all-keys", b"\x1b[97;6u"),
            ("kitty alt-keys", b"\x1b[97:65:97;6u"),
            ("kitty assoc-text", b"\x1b[97;6;65u"),
            ("mok2", b"\x1b[27;6;97~"),
        ]);
        assert_eq!(key.code, KeyCode::Char('a'));
        assert!(key.modifiers.contains(KeyModifiers::CTRL));
        assert!(key.modifiers.contains(KeyModifiers::SHIFT));
    }

    #[test]
    fn cross_decoder_alt_shift_a_matches() {
        let key = assert_all_equal(&[
            ("bare", b"\x1bA"),
            ("kitty all-keys", b"\x1b[97;4u"),
            ("kitty assoc-text", b"\x1b[97;4;65u"),
            ("mok2", b"\x1b[27;4;97~"),
        ]);
        assert_eq!(key.code, KeyCode::Char('a'));
        assert!(key.modifiers.contains(KeyModifiers::ALT));
        assert!(key.modifiers.contains(KeyModifiers::SHIFT));
    }

    #[test]
    fn cross_decoder_ctrl_alt_a_matches() {
        let key = assert_all_equal(&[
            ("bare", b"\x1b\x01"),
            ("kitty", b"\x1b[97;7u"),
            ("mok2", b"\x1b[27;7;97~"),
        ]);
        assert_eq!(key.code, KeyCode::Char('a'));
        assert!(key.modifiers.contains(KeyModifiers::CTRL));
        assert!(key.modifiers.contains(KeyModifiers::ALT));
    }

    #[test]
    fn cross_decoder_ctrl_alt_shift_a_matches() {
        // No bare encoding can express this combo unambiguously.
        let key = assert_all_equal(&[("kitty", b"\x1b[97;8u"), ("mok2", b"\x1b[27;8;97~")]);
        assert!(
            key.modifiers
                .contains(KeyModifiers::CTRL | KeyModifiers::ALT | KeyModifiers::SHIFT)
        );
    }

    #[test]
    fn cross_decoder_super_a_matches() {
        // Super = bit 4 → kitty mod value 9 (1 + 8).
        let key = assert_all_equal(&[
            ("kitty all-keys", b"\x1b[97;9u"),
            ("kitty alt-keys", b"\x1b[97:97:97;9u"),
        ]);
        assert!(key.modifiers.contains(KeyModifiers::SUPER));
    }

    // --- Kitty enhancement-flag variants for the same press -----------

    #[test]
    fn cross_decoder_kitty_shift_a_variants_match() {
        // Same press; every kitty enhancement-flag combo must produce
        // the same binding identity.
        let key = assert_all_equal(&[
            ("plain (mods only)", b"\x1b[97;2u"),
            ("with event-type press", b"\x1b[97;2:1u"),
            ("with alt-keys", b"\x1b[97:65:97;2u"),
            ("with assoc-text", b"\x1b[97;2;65u"),
            ("with alt-keys + assoc-text", b"\x1b[97:65:97;2;65u"),
            ("with alt-keys + event-type press", b"\x1b[97:65:97;2:1u"),
        ]);
        assert_eq!(key.code, KeyCode::Char('a'));
        assert!(key.modifiers.contains(KeyModifiers::SHIFT));
    }

    #[test]
    fn cross_decoder_kitty_repeat_and_release_share_identity() {
        // Event type changes the phase and repeat metadata, but the
        // underlying Key identity must stay stable.
        let mut p = Decoder::new(DecoderFlags::empty());
        let press = first_press(&mut p, b"\x1b[97;1:1u");
        let mut p = Decoder::new(DecoderFlags::empty());
        let repeat = match p.parse(b"\x1b[97;1:2u").into_iter().next().unwrap() {
            Event::KeyPress(k) => k,
            other => panic!("expected KeyPress, got {other:?}"),
        };
        let mut p = Decoder::new(DecoderFlags::empty());
        let release = match p.parse(b"\x1b[97;1:3u").into_iter().next().unwrap() {
            Event::KeyRelease(k) => k,
            other => panic!("expected KeyRelease, got {other:?}"),
        };
        assert_eq!(press, repeat);
        assert_eq!(press, release);
        assert!(!press.repeat);
        assert!(repeat.repeat);
        assert!(!release.repeat);
    }

    // --- Scripts beyond Latin/Cyrillic --------------------------------

    #[test]
    fn cross_decoder_greek_alpha_shift_matches() {
        // Α = U+0391, α = U+03B1.
        let key = assert_all_equal(&[
            ("utf8 uppercase", "Α".as_bytes()),
            ("kitty all-keys", b"\x1b[945;2u"),
            ("kitty alt-keys", b"\x1b[945:913;2u"),
        ]);
        assert_eq!(key.code, KeyCode::Char('α'));
        assert!(key.modifiers.contains(KeyModifiers::SHIFT));
    }

    #[test]
    fn cross_decoder_german_eszett_matches() {
        // ß = U+00DF. No simple uppercase mapping that fits a single
        // codepoint, so normalize leaves the code alone.
        let key = assert_all_equal(&[("utf8", "ß".as_bytes()), ("kitty", b"\x1b[223u")]);
        assert_eq!(key.code, KeyCode::Char('ß'));
        assert!(key.modifiers.is_empty());
    }

    #[test]
    fn cross_decoder_hebrew_alef_matches() {
        // א = U+05D0. No case variant.
        let key = assert_all_equal(&[("utf8", "א".as_bytes()), ("kitty", b"\x1b[1488u")]);
        assert_eq!(key.code, KeyCode::Char('א'));
    }

    #[test]
    fn cross_decoder_arabic_alef_matches() {
        // ا = U+0627. No case variant.
        let key = assert_all_equal(&[("utf8", "ا".as_bytes()), ("kitty", b"\x1b[1575u")]);
        assert_eq!(key.code, KeyCode::Char('ا'));
    }

    #[test]
    fn cross_decoder_turkish_dotted_i_matches() {
        // İ = U+0130. Multi-codepoint lowercase ("i\u{307}"), so
        // normalize leaves the code as-is.
        let key = assert_all_equal(&[("utf8", "İ".as_bytes()), ("kitty", b"\x1b[304u")]);
        assert_eq!(key.code, KeyCode::Char('İ'));
    }

    // --- Special / named keys -----------------------------------------

    #[test]
    fn cross_decoder_up_arrow_matches() {
        let key = assert_all_equal(&[
            ("bare CSI A", b"\x1b[A"),
            ("bare CSI 1;1A", b"\x1b[1;1A"),
            ("kitty functional", b"\x1b[57352u"),
        ]);
        assert_eq!(key.code, KeyCode::Up);
        assert!(key.modifiers.is_empty());
    }

    #[test]
    fn cross_decoder_ctrl_up_arrow_matches() {
        let key = assert_all_equal(&[
            ("bare CSI 1;5A", b"\x1b[1;5A"),
            ("kitty functional", b"\x1b[57352;5u"),
        ]);
        assert_eq!(key.code, KeyCode::Up);
        assert!(key.modifiers.contains(KeyModifiers::CTRL));
    }

    #[test]
    fn cross_decoder_page_up_matches() {
        let key = assert_all_equal(&[
            ("bare CSI 5~", b"\x1b[5~"),
            ("kitty functional", b"\x1b[57354u"),
        ]);
        assert_eq!(key.code, KeyCode::PageUp);
    }

    #[test]
    fn cross_decoder_f1_matches() {
        let key = assert_all_equal(&[("ss3", b"\x1bOP"), ("kitty functional", b"\x1b[57364u")]);
        assert_eq!(key.code, KeyCode::F(1));
    }

    #[test]
    fn cross_decoder_f5_matches() {
        let key = assert_all_equal(&[
            ("bare CSI 15~", b"\x1b[15~"),
            ("kitty functional", b"\x1b[57368u"),
        ]);
        assert_eq!(key.code, KeyCode::F(5));
    }

    #[test]
    fn cross_decoder_backspace_matches() {
        let key = assert_all_equal(&[
            ("bare 0x7f", b"\x7f"),
            ("kitty 127", b"\x1b[127u"),
            ("kitty functional", b"\x1b[57347u"),
            ("mok2", b"\x1b[27;1;127~"),
        ]);
        assert_eq!(key.code, KeyCode::Backspace);
    }

    #[test]
    fn cross_decoder_space_matches() {
        let key = assert_all_equal(&[
            ("bare", b" "),
            ("kitty", b"\x1b[32u"),
            ("mok2", b"\x1b[27;1;32~"),
        ]);
        assert_eq!(key.code, KeyCode::Space);
        assert!(key.modifiers.is_empty());
    }

    #[test]
    fn cross_decoder_ctrl_space_matches() {
        let key = assert_all_equal(&[
            ("bare NUL", b"\x00"),
            ("kitty", b"\x1b[32;5u"),
            ("mok2", b"\x1b[27;5;32~"),
        ]);
        assert_eq!(key.code, KeyCode::Space);
        assert!(key.modifiers.contains(KeyModifiers::CTRL));
    }

    #[test]
    fn cross_decoder_delete_matches() {
        let key = assert_all_equal(&[
            ("bare CSI 3~", b"\x1b[3~"),
            ("kitty functional", b"\x1b[57349u"),
        ]);
        assert_eq!(key.code, KeyCode::Delete);
    }

    #[test]
    fn cross_decoder_insert_matches() {
        let key = assert_all_equal(&[
            ("bare CSI 2~", b"\x1b[2~"),
            ("kitty functional", b"\x1b[57348u"),
        ]);
        assert_eq!(key.code, KeyCode::Insert);
    }

    // --- Hash stability across decoders -------------------------------

    #[test]
    fn cross_decoder_hash_stability() {
        // Same press, multiple encodings — must hash to the same value
        // so HashMap<Key, _> lookups never miss.
        assert_all_hash_equal(&[
            ("bare", b"A"),
            ("kitty all-keys", b"\x1b[97;2u"),
            ("kitty alt-keys", b"\x1b[97:65:97;2u"),
            ("kitty assoc-text", b"\x1b[97;2;65u"),
            ("mok2", b"\x1b[27;2;97~"),
        ]);
    }

    #[test]
    fn cross_decoder_alt_shift_tab_is_alt_shift_tab() {
        // `\x1b\x1b[Z` = ESC + (CSI Z). The CSI decoder yields
        // Shift+Tab; the outer ESC promotes it to Alt+Shift+Tab.
        // Kitty/MOK2 produce the same identity.
        let key = assert_all_equal(&[
            ("bare ESC + CSI Z", b"\x1b\x1b[Z"),
            ("kitty Tab+Alt+Shift", b"\x1b[9;4u"),
            ("mok2 Tab+Alt+Shift", b"\x1b[27;4;9~"),
        ]);
        assert_eq!(key.code, KeyCode::Tab);
        assert_eq!(key.modifiers, KeyModifiers::ALT | KeyModifiers::SHIFT);
    }

    // --- Documented pre-existing divergences --------------------------
    //
    // These cases are NOT cross-decoder equal. They reflect limitations
    // of the underlying terminal encodings — the legacy path loses
    // information that the richer kitty/MOK2 paths preserve. We pin
    // them with tests so the behavior is intentional and any future
    // change is deliberate.

    #[test]
    fn divergence_bare_ctrl_shift_letter_collapses_to_ctrl() {
        // Terminals send the same byte for Ctrl+a and Ctrl+Shift+a, so
        // the bare path cannot recover Shift. Richer encodings can.
        let mut p = Decoder::new(DecoderFlags::empty());
        let bare = first_press(&mut p, b"\x01");
        let mut p = Decoder::new(DecoderFlags::empty());
        let kitty = first_press(&mut p, b"\x1b[97;6u");
        assert_eq!(bare.code, KeyCode::Char('a'));
        assert!(bare.modifiers.contains(KeyModifiers::CTRL));
        assert!(!bare.modifiers.contains(KeyModifiers::SHIFT));
        assert!(
            kitty
                .modifiers
                .contains(KeyModifiers::CTRL | KeyModifiers::SHIFT)
        );
        assert_ne!(bare, kitty);
    }

    #[test]
    fn divergence_bare_shifted_symbol_uses_glyph_not_base() {
        // Bare 'Shift+2' is just '@' from the terminal — no way to
        // recover the underlying '2'. Kitty alt-keys preserves both.
        let mut p = Decoder::new(DecoderFlags::empty());
        let bare = first_press(&mut p, b"@");
        let mut p = Decoder::new(DecoderFlags::empty());
        let kitty_alt = first_press(&mut p, b"\x1b[50:64;2u");
        assert_eq!(bare.code, KeyCode::Char('@'));
        assert!(bare.modifiers.is_empty());
        assert_eq!(kitty_alt.code, KeyCode::Char('2'));
        assert!(kitty_alt.modifiers.contains(KeyModifiers::SHIFT));
        assert_ne!(bare, kitty_alt);
    }
}
