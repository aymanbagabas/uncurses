//! Kitty-style CSI `u` keyboard decoder.
//!
//! ## Purpose
//!
//! This module decodes CSI `u` keyboard packets into canonical [`Key`] events,
//! including optional event type (press/repeat/release), alternate shifted/base
//! key codepoints, associated text, high modifier bits, and lock-state bits.
//!
//! ```text
//! CSI code:shifted:base ; mods:phase ; text... u
//!      │                    │             │
//!      ├─ KeyCode           ├─ KeyModifiers + phase/repeat
//!      └─ shifted/base      └─ produced text metadata
//! ```
//!
//! ## Gotchas
//!
//! Modifier values are one-based on the wire, so `1` means no modifiers. After
//! protocol fields are copied into [`Key`], [`Key::normalize`] applies the same
//! canonical identity rules used by every other decoder path. Unknown codepoints
//! or malformed parameter groups return `None` so CSI fallback can preserve the
//! raw sequence as unknown.
use crate::ansi::params::{Group, Params};
use crate::event::decode::util::{csi_kitty_phase, key_event_for_phase, key_modifiers};
use crate::event::{Event, Key, KeyCode, KeyLocation};

/// Decode a Kitty keyboard CSI u sequence into an [`Event`].
///
/// `params` is the raw parameter body; each `;`-separated group may
/// carry colon-separated sub-parameters.
pub fn decode_kitty_key(params: Params<'_>, _intermediates: &[u8]) -> Option<Event> {
    let code_sub = params.group(0)?;
    if code_sub.is_empty() {
        return None;
    }

    let mod_sub = params.group(1).unwrap_or(Group::EMPTY);
    let text_sub = params.group(2).unwrap_or(Group::EMPTY);

    let keycode = code_sub.first()?;
    let shifted = code_sub.nth(1).filter(|&c| c != 0);
    let base = code_sub.nth(2).filter(|&c| c != 0);

    let modifiers = key_modifiers(mod_sub.first().unwrap_or(1));
    let phase = csi_kitty_phase(params);

    let (code, location) = kitty_key_identity(keycode)?;

    let protocol_text: Option<String> = if !text_sub.is_empty() {
        let s: String = text_sub
            .iter()
            .filter_map(|cp| cp.and_then(char::from_u32))
            .collect();
        if s.is_empty() { None } else { Some(s) }
    } else {
        None
    };

    let mut key = Key::new(code, modifiers).with_location(location);
    if let Some(c) = shifted.and_then(char::from_u32) {
        key.shifted_key = Some(c);
    }
    if let Some(c) = base.and_then(char::from_u32) {
        key.base_key = Some(c);
    }
    if let Some(t) = protocol_text {
        key.text = Some(t);
    }
    // Apply the canonical identity rules (case folding, printable
    // text auto-population) once after all protocol-supplied fields
    // have been set, so the shifted glyph can back-fill `text` for
    // inputs without a case variant (e.g. Shift+2 producing '@').
    key.normalize();

    Some(key_event_for_phase(key, phase))
}

fn kitty_key_identity(code: u32) -> Option<(KeyCode, KeyLocation)> {
    // Special-case codepoints that have dedicated KeyCode variants.
    match code {
        9 => return Some((KeyCode::Tab, KeyLocation::Standard)),
        13 => return Some((KeyCode::Enter, KeyLocation::Standard)),
        27 => return Some((KeyCode::Escape, KeyLocation::Standard)),
        32 => return Some((KeyCode::Space, KeyLocation::Standard)),
        127 => return Some((KeyCode::Backspace, KeyLocation::Standard)),
        _ => {}
    }

    // Functional/modifier/keypad block (Kitty private use range).
    if let Some(kc) = match code {
        57344 => Some(KeyCode::Escape),
        57345 => Some(KeyCode::Enter),
        57346 => Some(KeyCode::Tab),
        57347 => Some(KeyCode::Backspace),
        57348 => Some(KeyCode::Insert),
        57349 => Some(KeyCode::Delete),
        57350 => Some(KeyCode::Left),
        57351 => Some(KeyCode::Right),
        57352 => Some(KeyCode::Up),
        57353 => Some(KeyCode::Down),
        57354 => Some(KeyCode::PageUp),
        57355 => Some(KeyCode::PageDown),
        57356 => Some(KeyCode::Home),
        57357 => Some(KeyCode::End),
        57358 => Some(KeyCode::CapsLock),
        57359 => Some(KeyCode::ScrollLock),
        57360 => Some(KeyCode::NumLock),
        57361 => Some(KeyCode::PrintScreen),
        57362 => Some(KeyCode::Pause),
        57363 => Some(KeyCode::Menu),
        // F1..F35: 57364..=57398
        57364..=57398 => Some(KeyCode::F((code - 57364 + 1) as u8)),
        // Keypad numeric/operators: 57399..=57427
        57399..=57408 => Some(KeyCode::Char((b'0' + (code - 57399) as u8) as char)),
        57409 => Some(KeyCode::Char('.')),
        57410 => Some(KeyCode::Char('/')),
        57411 => Some(KeyCode::Char('*')),
        57412 => Some(KeyCode::Char('-')),
        57413 => Some(KeyCode::Char('+')),
        57414 => Some(KeyCode::Enter),
        57415 => Some(KeyCode::Char('=')),
        57416 => Some(KeyCode::Char(',')),
        57417 => Some(KeyCode::Left),
        57418 => Some(KeyCode::Right),
        57419 => Some(KeyCode::Up),
        57420 => Some(KeyCode::Down),
        57421 => Some(KeyCode::PageUp),
        57422 => Some(KeyCode::PageDown),
        57423 => Some(KeyCode::Home),
        57424 => Some(KeyCode::End),
        57425 => Some(KeyCode::Insert),
        57426 => Some(KeyCode::Delete),
        57427 => Some(KeyCode::Begin),
        // Media keys: 57428..=57440
        57428 => Some(KeyCode::MediaPlay),
        57429 => Some(KeyCode::MediaPause),
        57430 => Some(KeyCode::MediaPlayPause),
        57431 => Some(KeyCode::MediaReverse),
        57432 => Some(KeyCode::MediaStop),
        57433 => Some(KeyCode::MediaFastForward),
        57434 => Some(KeyCode::MediaRewind),
        57435 => Some(KeyCode::MediaNext),
        57436 => Some(KeyCode::MediaPrev),
        57437 => Some(KeyCode::MediaRecord),
        57438 => Some(KeyCode::VolumeDown),
        57439 => Some(KeyCode::VolumeUp),
        57440 => Some(KeyCode::VolumeMute),
        // Modifier keys: 57441..=57454
        57441 | 57447 => Some(KeyCode::Shift),
        57442 | 57448 => Some(KeyCode::Ctrl),
        57443 | 57449 => Some(KeyCode::Alt),
        57444 | 57450 => Some(KeyCode::Super),
        57445 | 57451 => Some(KeyCode::Hyper),
        57446 | 57452 => Some(KeyCode::Meta),
        57453 => Some(KeyCode::IsoLevel3Shift),
        57454 => Some(KeyCode::IsoLevel5Shift),
        _ => None,
    } {
        let location = match code {
            57399..=57427 => KeyLocation::Keypad,
            57441..=57446 => KeyLocation::Left,
            57447..=57452 => KeyLocation::Right,
            _ => KeyLocation::Standard,
        };
        return Some((kc, location));
    }

    // Printable Unicode codepoints map to Char.
    char::from_u32(code).map(|c| (KeyCode::Char(c), KeyLocation::Standard))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::KeyModifiers;

    /// Build a raw parameter body from groups of u32 values.
    /// `&[&[97]]` → `b"97"`; `&[&[97, 65, 97], &[2]]` → `b"97:65:97;2"`.
    fn raw(groups: &[&[u32]]) -> Vec<u8> {
        let mut out = Vec::new();
        for (gi, g) in groups.iter().enumerate() {
            if gi > 0 {
                out.push(b';');
            }
            for (si, v) in g.iter().enumerate() {
                if si > 0 {
                    out.push(b':');
                }
                out.extend_from_slice(v.to_string().as_bytes());
            }
        }
        out
    }

    fn decode(groups: &[&[u32]]) -> Event {
        let body = raw(groups);
        decode_kitty_key(Params::from_raw(&body), &[]).unwrap()
    }

    #[test]
    fn test_decode_release() {
        let ev = decode(&[&[97], &[1, 3]]);
        assert!(matches!(ev, Event::KeyRelease(Key { repeat: false, .. })));
    }

    #[test]
    fn test_decode_repeat() {
        let ev = decode(&[&[97], &[1, 2]]);
        assert!(matches!(ev, Event::KeyPress(Key { repeat: true, .. })));
    }

    #[test]
    fn test_decode_with_shifted_and_base() {
        let ev = decode(&[&[97, 65, 97], &[2]]);
        let key = ev.as_key().unwrap();
        assert_eq!(key.shifted_key, Some('A'));
        assert_eq!(key.base_key, Some('a'));
    }

    #[test]
    fn test_decode_with_text_codepoints() {
        let ev = decode(&[&[97], &[1], &[72, 105]]);
        let key = ev.as_key().unwrap();
        assert_eq!(key.text.as_deref(), Some("Hi"));
    }

    #[test]
    fn test_decode_plain_lowercase_populates_text() {
        // No REPORT_ASSOCIATED_TEXT param group, no shifted/base —
        // text still surfaces the typed glyph for printable input.
        let ev = decode(&[&[97]]);
        let key = ev.as_key().unwrap();
        assert_eq!(key.code, KeyCode::Char('a'));
        assert_eq!(key.modifiers, KeyModifiers::empty());
        assert_eq!(key.text.as_deref(), Some("a"));
    }

    #[test]
    fn test_decode_shift_digit_uses_reported_shifted_glyph_for_text() {
        // Shift+2 on US: keycode 50 ('2'), shifted 64 ('@'), mods Shift.
        // Without the terminal-reported shifted glyph we couldn't know
        // text should be "@" because '2' has no case variant.
        let ev = decode(&[&[50, 64], &[2]]);
        let key = ev.as_key().unwrap();
        assert_eq!(key.code, KeyCode::Char('2'));
        assert_eq!(key.shifted_key, Some('@'));
        assert_eq!(key.text.as_deref(), Some("@"));
    }

    #[test]
    fn test_decode_ctrl_letter_no_text() {
        // Ctrl+a: text must stay None (Ctrl suppresses typed input).
        let ev = decode(&[&[97], &[5]]);
        let key = ev.as_key().unwrap();
        assert_eq!(key.code, KeyCode::Char('a'));
        assert!(key.modifiers.contains(KeyModifiers::CTRL));
        assert!(key.text.is_none());
    }

    #[test]
    fn test_decode_f1() {
        let ev = decode(&[&[57364]]);
        assert_eq!(ev.as_key().unwrap().code, KeyCode::F(1));
    }

    #[test]
    fn test_decode_f12() {
        let ev = decode(&[&[57375]]);
        assert_eq!(ev.as_key().unwrap().code, KeyCode::F(12));
    }

    #[test]
    fn test_decode_enter() {
        let ev = decode(&[&[13]]);
        assert_eq!(ev.as_key().unwrap().code, KeyCode::Enter);
    }

    #[test]
    fn functional_codes_keep_logical_code_and_location_in_every_phase() {
        use KeyCode::*;
        use KeyLocation::{Keypad, Left as LeftSide, Right as RightSide, Standard};

        let keypad = [
            Char('0'),
            Char('1'),
            Char('2'),
            Char('3'),
            Char('4'),
            Char('5'),
            Char('6'),
            Char('7'),
            Char('8'),
            Char('9'),
            Char('.'),
            Char('/'),
            Char('*'),
            Char('-'),
            Char('+'),
            Enter,
            Char('='),
            Char(','),
            Left,
            Right,
            Up,
            Down,
            PageUp,
            PageDown,
            Home,
            End,
            Insert,
            Delete,
            Begin,
        ];
        let modifiers = [Shift, Ctrl, Alt, Super, Hyper, Meta];
        let cases = keypad
            .into_iter()
            .enumerate()
            .map(|(i, code)| (57399 + i as u32, code, Keypad))
            .chain(
                modifiers
                    .into_iter()
                    .enumerate()
                    .map(|(i, code)| (57441 + i as u32, code, LeftSide)),
            )
            .chain(
                modifiers
                    .into_iter()
                    .enumerate()
                    .map(|(i, code)| (57447 + i as u32, code, RightSide)),
            )
            .chain([
                (13, Enter, Standard),
                (57364, F(1), Standard),
                (57453, IsoLevel3Shift, Standard),
                (57454, IsoLevel5Shift, Standard),
            ]);
        for (wire, code, location) in cases {
            for phase in 1..=3 {
                let event = decode(&[&[wire], &[5, phase]]);
                let key = event.as_key().unwrap();
                assert_eq!(key.code(), code, "{wire}");
                assert_eq!(key.location(), location, "{wire}");
                assert_eq!(key.modifiers(), KeyModifiers::CTRL, "{wire}");
                assert_eq!(key.is_repeat(), phase == 2, "{wire}");
                assert_eq!(matches!(event, Event::KeyRelease(_)), phase == 3, "{wire}");
            }
        }
    }

    #[test]
    fn keypad_text_uses_normal_printable_rules_and_preserves_protocol_metadata() {
        let digit = decode(&[&[57400], &[129]]);
        let key = digit.as_key().unwrap();
        assert_eq!(key.code(), KeyCode::Char('1'));
        assert_eq!(key.location(), KeyLocation::Keypad);
        assert_eq!(key.modifiers(), KeyModifiers::NUM_LOCK);
        assert_eq!(key.text(), Some("1"));

        for phase in 1..=3 {
            let event = decode(&[&[57409, 44, 46], &[130, phase], &[233]]);
            let key = event.as_key().unwrap();
            assert_eq!(key.code(), KeyCode::Char('.'));
            assert_eq!(key.location(), KeyLocation::Keypad);
            assert_eq!(
                key.modifiers(),
                KeyModifiers::SHIFT | KeyModifiers::NUM_LOCK
            );
            assert_eq!(key.text(), Some("é"));
            assert_eq!(key.shifted_key(), Some(','));
            assert_eq!(key.base_key(), Some('.'));
            assert_eq!(key.is_repeat(), phase == 2);
            assert_eq!(matches!(event, Event::KeyRelease(_)), phase == 3);
        }
    }

    #[test]
    fn test_decode_escape() {
        let ev = decode(&[&[27]]);
        assert_eq!(ev.as_key().unwrap().code, KeyCode::Escape);
    }
}
