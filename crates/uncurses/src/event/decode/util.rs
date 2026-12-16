//! Shared helpers for per-sequence decoders.
//!
//! ## Purpose
//!
//! This module contains stateless parsing utilities used by CSI, DCS, OSC, APC,
//! SS3, and Windows-input decoders: hex decoding, string terminator search,
//! modifier decoding, legacy-key lookup, and small key/event construction
//! helpers.
//!
//! ## Key helpers
//!
//! * [`Params`] is re-exported for lazy CSI-style parameter access.
//! * [`is_c1_introducer`] identifies the 8-bit C1 bytes that begin string or
//!   control sequences.
//! * [`lookup_legacy_key`] covers older terminal key encodings that do not fit
//!   the modern CSI parameter grammar.
//!
//! ## Gotchas
//!
//! These helpers deliberately do not inspect [`Decoder`](super::Decoder) state.
//! Functions that need paste mode, UTF-8 mouse mode, pending event queues, or
//! Windows surrogate state live on the decoder impls instead.
use super::result::ParseResult;
use crate::event::{Event, Key, KeyCode, KeyModifiers, SequenceKind, decode::DecoderFlags};

pub(super) use crate::ansi::params::{ControlSequence, Params};

/// Decode an ASCII hex byte string (e.g. `"61"` → `b"a"`). Returns `None` if
/// the input has an odd length or contains a non-hex byte.
pub(super) fn hex_decode(data: &[u8]) -> Option<Vec<u8>> {
    if !data.len().is_multiple_of(2) {
        return None;
    }
    let nib = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(data.len() / 2);
    for pair in data.as_chunks::<2>().0 {
        out.push((nib(pair[0])? << 4) | nib(pair[1])?);
    }
    Some(out)
}

/// Decode an XTGETTCAP payload: a `;`-separated list of `cap_hex=value_hex`
/// pairs (value may be omitted). Pairs whose name or value fails to decode
/// are skipped. Raw bytes are preserved via lossy UTF-8 conversion.
///
/// The pairs are returned separately rather than rejoined into one string.
/// Only the hex form is delimiter-safe: decoded values routinely contain `;`
/// and `=` themselves (`kf13` is `\E[1;2P`), so rejoining them would be
/// ambiguous and any later split would invent capabilities that were never
/// reported.
pub(super) fn decode_termcap_payload(data: &[u8]) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    for entry in data.split(|&b| b == b';') {
        let mut parts = entry.splitn(2, |&b| b == b'=');
        let name_hex = parts.next().unwrap_or(&[]);
        let value_hex = parts.next();
        let name = match hex_decode(name_hex) {
            Some(bytes) if !bytes.is_empty() => String::from_utf8_lossy(&bytes).into_owned(),
            _ => continue,
        };
        let value = match value_hex {
            Some(v) => match hex_decode(v) {
                Some(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
                None => continue,
            },
            None => None,
        };
        out.push((name, value));
    }
    out
}

/// Number of bytes that the introducer at `b0` occupies.
///
/// Returns 2 for the 7-bit `ESC X` form and 1 for the 8-bit C1 single-byte
/// form. Callers pass the first byte of a sequence they have already classified
/// as a 7-bit or 8-bit introducer.
pub(super) fn intro_prefix_len(b0: u8) -> usize {
    if b0 == 0x1b { 2 } else { 1 }
}

/// Returns `true` if `b` is one of the 8-bit C1 control bytes that
/// introduces a string or control sequence (SS3, DCS, SOS, CSI, OSC, PM, APC).
pub(crate) fn is_c1_introducer(b: u8) -> bool {
    matches!(b, 0x8f | 0x90 | 0x98 | 0x9b | 0x9d | 0x9e | 0x9f)
}

/// Recover a sequence prefix without consuming the next Escape.
/// A bare two-byte introducer also represents an Alt-modified key.
pub(super) fn sequence_fallback(data: &[u8], consumed: usize) -> ParseResult {
    let event = if data[0] == 0x1b && consumed == 2 {
        Event::KeyPress(Key::new(KeyCode::Char(data[1] as char), KeyModifiers::ALT).normalized())
    } else {
        Event::Unknown {
            kind: SequenceKind::Raw,
            bytes: data[..consumed].to_vec(),
        }
    };
    ParseResult::Event(event, consumed)
}

/// Longest unrecognized string body that arrives as one [`Event::Unknown`].
pub(super) const UNKNOWN_STRING_LEN: usize = 4096;

/// Space that a known control string can use in the source buffer.
pub(crate) const STRING_BUFFER_LEN: usize = 8192;

/// Longest introducer and body that a known string can wait for.
///
/// A full buffer can end with at most three bytes that `scan_string` keeps
/// out of the safe body: a partial UTF-8 character. So when the buffer is
/// full, the introducer and the safe body are always longer than this limit,
/// and the string streams instead of overflowing the buffer.
const KNOWN_STRING_LEN: usize = STRING_BUFFER_LEN - 4;

/// Frame a control string and pass its complete body to `recognize`.
///
/// Recognizes `ESC \` and standalone `0x9C`. Only OSC enables BEL.
/// Another Escape sequence interrupts the string and stays unconsumed.
/// A trailing Escape waits for the next byte to distinguish these cases.
/// Complete UTF-8 characters stay in the payload; incomplete characters wait
/// for more input. Invalid bytes advance one byte at a time.
///
/// A body that `recognize` rejects becomes [`Event::Unknown`]. A body longer
/// than [`UNKNOWN_STRING_LEN`] that has no typed event returns
/// [`Event::StringStart`] and consumes only the introducer. The decoder then
/// streams the body. `known` selects the headers that can wait for more
/// bytes, up to [`KNOWN_STRING_LEN`]. Every decision depends only on the
/// introducer and the safe body, so input splits give the same events.
pub(super) fn parse_string(
    data: &[u8],
    kind: SequenceKind,
    known: fn(&[u8]) -> bool,
    recognize: impl FnOnce(&[u8]) -> Option<Event>,
) -> ParseResult {
    let prefix_len = intro_prefix_len(data[0]);
    if data.len() == prefix_len {
        return ParseResult::Incomplete;
    }
    let body = &data[prefix_len..];
    let (len, end) = scan_string(body, kind == SequenceKind::Osc);
    let stream = ParseResult::Event(Event::StringStart { kind }, prefix_len);
    let long = len > UNKNOWN_STRING_LEN;
    if long && (prefix_len + len > KNOWN_STRING_LEN || !known(body)) {
        return stream;
    }
    match end {
        StringEnd::Terminator(n) => match recognize(&body[..len]) {
            Some(event) => ParseResult::Event(event, prefix_len + len + n),
            None if long => stream,
            None => ParseResult::Event(
                Event::Unknown {
                    kind,
                    bytes: body[..len].to_vec(),
                },
                prefix_len + len + n,
            ),
        },
        StringEnd::Escape if long => stream,
        StringEnd::Escape => sequence_fallback(data, prefix_len + len),
        StringEnd::Incomplete => ParseResult::IncompleteString,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum StringEnd {
    Terminator(usize),
    Escape,
    Incomplete,
}

/// Return the safe payload prefix and the boundary that follows it.
pub(super) fn scan_string(data: &[u8], allow_bel: bool) -> (usize, StringEnd) {
    let mut i = 0;
    while i < data.len() {
        // Bound the lookahead because a standalone C1 ST can end the string
        // before any ASCII control. UTF-8 validation finds it as an error.
        let remaining = &data[i..];
        let window = &remaining[..remaining.len().min(256)];
        let control = if allow_bel {
            memchr::memchr2(0x1b, 0x07, window)
        } else {
            memchr::memchr(0x1b, window)
        };
        let end = control.unwrap_or(window.len());
        match std::str::from_utf8(&window[..end]) {
            Ok(_) => {
                i += end;
                if control.is_some() {
                    break;
                }
            }
            Err(err) => {
                i += err.valid_up_to();
                // Retry a character split by the window, not by the input
                // or an ASCII control. Handle other errors one byte at a time.
                if err.error_len().is_some() || control.is_some() || window.len() == remaining.len()
                {
                    break;
                }
            }
        }
    }
    while i < data.len() {
        let b = data[i];
        if b == 0x9c || (allow_bel && b == 0x07) {
            return (i, StringEnd::Terminator(1));
        }
        if b == 0x1b {
            return match data.get(i + 1) {
                Some(b'\\') => (i, StringEnd::Terminator(2)),
                Some(_) => (i, StringEnd::Escape),
                None => (i, StringEnd::Incomplete),
            };
        }
        let width = match b {
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => 1,
        };
        if width > 1 {
            let end = (i + width).min(data.len());
            match std::str::from_utf8(&data[i..end]) {
                Ok(_) => {
                    i = end;
                    continue;
                }
                Err(err) if err.error_len().is_none() => return (i, StringEnd::Incomplete),
                Err(_) => {}
            }
        }
        i += 1;
    }
    (i, StringEnd::Incomplete)
}

/// Parse a Kitty Graphics options string like `a=T,f=32,s=10,v=5`.
pub(super) fn parse_kitty_options(s: &[u8]) -> Vec<(String, String)> {
    let s = match std::str::from_utf8(s) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    if s.is_empty() {
        return Vec::new();
    }
    s.split(',')
        .filter_map(|kv| {
            let mut it = kv.splitn(2, '=');
            let k = it.next()?.to_string();
            let v = it.next().unwrap_or("").to_string();
            if k.is_empty() { None } else { Some((k, v)) }
        })
        .collect()
}

pub(super) fn csi_modifiers(params: Params<'_>) -> KeyModifiers {
    // Modifier param defaults to 1 (= no modifiers) per the xterm protocol.
    key_modifiers(params.get_or(1, 1))
}

/// Read the Kitty keyboard-protocol event-type sub-parameter from the
/// modifiers group (`params[1]:1`). Defaults to 1 (press) when absent
/// or when the host terminal isn't reporting event types.
///
/// Encoding: `1` = press, `2` = repeat, `3` = release.
pub(super) fn csi_kitty_phase(params: Params<'_>) -> u32 {
    params.group(1).and_then(|g| g.nth(1)).unwrap_or(1)
}

/// Set [`Key::repeat`] and wrap the key into [`Event::KeyPress`] or
/// [`Event::KeyRelease`] based on a Kitty event-type code.
/// Unknown phases collapse to press (see [`csi_kitty_phase`]).
pub(super) fn key_event_for_phase(mut key: Key, phase: u32) -> Event {
    key.repeat = phase == 2;
    match phase {
        3 => Event::KeyRelease(key),
        _ => Event::KeyPress(key),
    }
}

/// Look up a legacy escape sequence (URxvt-style modifier suffixes, lowercase
/// arrows, etc.) and return the corresponding `Key`. Returns `None` if the
/// sequence isn't in the legacy table.
pub(super) fn lookup_legacy_key(seq: &[u8], flags: DecoderFlags) -> Option<Key> {
    use KeyCode::*;
    // URxvt lowercase shift+arrows: ESC [ a/b/c/d
    if seq.len() == 3 && seq[0] == 0x1b && seq[1] == b'[' {
        let code = match seq[2] {
            b'a' => Some(Up),
            b'b' => Some(Down),
            b'c' => Some(Right),
            b'd' => Some(Left),
            _ => None,
        };
        if let Some(c) = code {
            return Some(Key::new(c, KeyModifiers::SHIFT).normalized());
        }
    }
    // URxvt ctrl+arrows: ESC O a/b/c/d
    if seq.len() == 3 && seq[0] == 0x1b && seq[1] == b'O' {
        let code = match seq[2] {
            b'a' => Some(Up),
            b'b' => Some(Down),
            b'c' => Some(Right),
            b'd' => Some(Left),
            _ => None,
        };
        if let Some(c) = code {
            return Some(Key::new(c, KeyModifiers::CTRL).normalized());
        }
    }
    // URxvt modifier-suffix CSI ~ keys: ESC [ N <suffix>
    //   $ → Shift, ^ → Ctrl, @ → Shift+Ctrl
    if seq.len() >= 4 && seq[0] == 0x1b && seq[1] == b'[' {
        let suffix = *seq.last().unwrap();
        let mods = match suffix {
            b'$' => Some(KeyModifiers::SHIFT),
            b'^' => Some(KeyModifiers::CTRL),
            b'@' => Some(KeyModifiers::SHIFT | KeyModifiers::CTRL),
            _ => None,
        };
        if let Some(m) = mods {
            // Numeric portion is between `[` and the suffix.
            let num = std::str::from_utf8(&seq[2..seq.len() - 1]).ok()?;
            let n: u16 = num.parse().ok()?;
            let code = tilde_code_to_keycode(n).map(|kc| remap_tilde(n, kc, flags))?;
            return Some(Key::new(code, m).normalized());
        }
    }
    None
}

pub(super) fn tilde_code_to_keycode(n: u16) -> Option<KeyCode> {
    use KeyCode::*;
    Some(match n {
        1 | 7 => Home,
        2 => Insert,
        3 => Delete,
        4 | 8 => End,
        5 => PageUp,
        6 => PageDown,
        11 => F(1),
        12 => F(2),
        13 => F(3),
        14 => F(4),
        15 => F(5),
        17 => F(6),
        18 => F(7),
        19 => F(8),
        20 => F(9),
        21 => F(10),
        23 => F(11),
        24 => F(12),
        25 => F(13),
        26 => F(14),
        28 => F(15),
        29 => F(16),
        31 => F(17),
        32 => F(18),
        33 => F(19),
        34 => F(20),
        _ => return None,
    })
}

/// Apply [`DecoderFlags::FIND_KEY`] / [`DecoderFlags::SELECT_KEY`] swaps to a
/// keycode resolved from a tilde-numeric code. Codes 1 and 4 only — the
/// aliases 7 and 8 always resolve to plain Home/End.
pub(super) fn remap_tilde(n: u16, code: KeyCode, flags: DecoderFlags) -> KeyCode {
    match (n, code) {
        (1, KeyCode::Home) if flags.contains(DecoderFlags::FIND_KEY) => KeyCode::Find,
        (4, KeyCode::End) if flags.contains(DecoderFlags::SELECT_KEY) => KeyCode::Select,
        _ => code,
    }
}

pub(super) fn key_modifiers(parameter: u32) -> KeyModifiers {
    // Use Kitty's ordering for all CSI key forms. Xterm assigns bit 8 to Meta;
    // we intentionally interpret it as Super instead of guessing the terminal.
    // Only the protocol's low eight bits apply; Scroll Lock is a local flag.
    KeyModifiers::from_bits_truncate((parameter.saturating_sub(1) & 0xff) as u16)
}

pub(super) fn key_with_mods(code: KeyCode, mods: KeyModifiers) -> Key {
    Key::new(code, mods).normalized()
}

#[cfg(test)]
mod string_scan_tests {
    use super::{StringEnd, scan_string};

    fn scan_string_scalar(data: &[u8], allow_bel: bool) -> (usize, StringEnd) {
        let mut i = 0;
        while i < data.len() {
            let b = data[i];
            if b == 0x9c || (allow_bel && b == 0x07) {
                return (i, StringEnd::Terminator(1));
            }
            if b == 0x1b {
                return match data.get(i + 1) {
                    Some(b'\\') => (i, StringEnd::Terminator(2)),
                    Some(_) => (i, StringEnd::Escape),
                    None => (i, StringEnd::Incomplete),
                };
            }
            let width = match b {
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => 1,
            };
            if width > 1 {
                let end = (i + width).min(data.len());
                match std::str::from_utf8(&data[i..end]) {
                    Ok(_) => {
                        i = end;
                        continue;
                    }
                    Err(err) if err.error_len().is_none() => {
                        return (i, StringEnd::Incomplete);
                    }
                    Err(_) => {}
                }
            }
            i += 1;
        }
        (i, StringEnd::Incomplete)
    }

    #[test]
    fn simd_scan_matches_scalar_for_control_and_utf8_edges() {
        let alphabet = [b'a', 0x07, 0x1b, 0x5c, 0x80, 0x9c, 0xc2, 0xe2, 0xf0];
        let mut cases = vec![Vec::new()];
        for len in 1..=4 {
            let count = alphabet.len().pow(len as u32);
            for mut value in 0..count {
                let mut bytes = vec![0; len];
                for byte in &mut bytes {
                    *byte = alphabet[value % alphabet.len()];
                    value /= alphabet.len();
                }
                cases.push(bytes);
            }
        }
        cases.extend([
            "✅".as_bytes().to_vec(),
            [b"valid ".as_slice(), "✅".as_bytes(), b"\x1b\\"].concat(),
            b"broken \xc2\x1b\\".to_vec(),
            b"broken \xe2\x9c".to_vec(),
            vec![b'a'; 8192],
            [vec![0xff; 4096].as_slice(), b"\xc2\x9c\x9c\x1b\\"].concat(),
        ]);
        for data in cases {
            for allow_bel in [false, true] {
                assert_eq!(
                    scan_string(&data, allow_bel),
                    scan_string_scalar(&data, allow_bel),
                    "data={data:?}, allow_bel={allow_bel}"
                );
            }
        }
    }

    #[test]
    fn scan_resumes_at_utf8_characters_that_cross_a_window() {
        for offset in 253..=256 {
            let mut data = vec![b'a'; offset];
            data.extend_from_slice(b"\xf0\x9c\x80\x80\x9c\x1b\\");
            for len in offset..=data.len() {
                assert_eq!(
                    scan_string(&data[..len], false),
                    scan_string_scalar(&data[..len], false),
                    "UTF-8 starts at {offset}, input ends at {len}"
                );
            }
        }
    }
}
