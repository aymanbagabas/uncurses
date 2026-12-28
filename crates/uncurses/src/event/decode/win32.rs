//! Windows console input-mode packet decoder.
//!
//! ## Purpose
//!
//! Windows sources can serialize `INPUT_RECORD` key events as
//! `CSI vk;sc;ch;kd;cks;rep _`. This module turns those packets back into
//! canonical [`Key`](crate::event::Key) events, preserving key-up/key-down,
//! repeat counts, lock states, left/right modifier identity, AltGr text, and
//! UTF-16 surrogate pairs.
//!
//! ## Packet fields
//!
//! `vk` is the virtual-key code, `sc` the scan code, `ch` the Unicode scalar or
//! UTF-16 code unit, `kd` the key-down flag, `cks` the control-key-state bitset,
//! and `rep` the repeat count. Accepted records retain a compact count until
//! the caller reads individual events.
//!
//! ## Gotchas
//!
//! Modifier-key release records can lose their left/right bit; the decoder uses
//! the previous control-key state to recover direction. A packet whose `ch` is a
//! high surrogate consumes bytes without producing an event.
//!
//! The decoder has no keyboard layout. A character-free press of a text key
//! without Ctrl or Alt, or with AltGr (Left Ctrl + Right Alt), is a dead key, so
//! it and its release produce no event; the composed text arrives in a later
//! record. A physical Left Ctrl + Right Alt chord on a key without a character
//! is also dropped, because it has the same record as an AltGr dead key.
//!
//! Scan codes and the enhanced-key flag identify locations before translated
//! text changes the logical code. Generic Shift uses scan codes `0x2a` and
//! `0x36`; ambiguous sides use [`KeyLocation::Standard`].
//! See [Windows key records](https://learn.microsoft.com/en-us/windows/console/key-event-record-str)
//! and [scan codes](https://learn.microsoft.com/en-us/windows/win32/inputdev/about-keyboard-input#scan-codes).
use super::Decoder;
use super::result::ParseResult;
use super::util::Params;
use crate::event::queue::EventRun;
use crate::event::{Event, Key, KeyCode, KeyLocation, KeyModifiers};

#[derive(Clone, Copy, Default)]
pub(super) struct Win32State {
    last_cks: u32,
    /// Surrogate halves are independent for release (0) and press (1).
    high_surrogate: [Option<u16>; 2],
    /// Virtual keys (one bit each) of dead-key presses that produced no
    /// event. Their character-free releases produce no event either.
    dead_vks: [u64; 4],
}

impl Win32State {
    /// Set or clear the dead-key bit of `vk`. Return the old bit.
    fn set_dead(&mut self, vk: u16, dead: bool) -> bool {
        let Some(word) = self.dead_vks.get_mut(usize::from(vk / 64)) else {
            return false;
        };
        let bit = 1u64 << (vk % 64);
        let old = *word & bit != 0;
        if dead {
            *word |= bit;
        } else {
            *word &= !bit;
        }
        old
    }
}

pub(super) struct Win32Input {
    key: Option<Key>,
    down: bool,
    count: u16,
    state: Win32State,
    alt_prefix: bool,
}

impl Win32Input {
    pub(super) fn with_alt_prefix(mut self) -> Option<Self> {
        if self.down
            && !self.alt_prefix
            && self
                .key
                .as_ref()
                .is_some_and(|key| !key.modifiers.contains(KeyModifiers::ALT))
        {
            self.alt_prefix = true;
            Some(self)
        } else {
            None
        }
    }
}

const WIN32_RIGHT_ALT_PRESSED: u32 = 0x0001;
const WIN32_LEFT_ALT_PRESSED: u32 = 0x0002;
const WIN32_RIGHT_CTRL_PRESSED: u32 = 0x0004;
const WIN32_LEFT_CTRL_PRESSED: u32 = 0x0008;
const WIN32_SHIFT_PRESSED: u32 = 0x0010;
const WIN32_NUMLOCK_ON: u32 = 0x0020;
const WIN32_SCROLLLOCK_ON: u32 = 0x0040;
const WIN32_CAPSLOCK_ON: u32 = 0x0080;
const WIN32_ENHANCED_KEY: u32 = 0x0100;

// Windows scan-code set 1 make codes identify physical modifier keys.
// Right Ctrl and Alt add an E0 prefix to their base code.
const WIN32_SCAN_LEFT_SHIFT: u16 = 0x2a;
const WIN32_SCAN_RIGHT_SHIFT: u16 = 0x36;
const WIN32_SCAN_CTRL: u16 = 0x1d;
const WIN32_SCAN_ALT: u16 = 0x38;

// Packed extended scan codes place the E0 prefix in the high byte.
const WIN32_SCAN_E0_PREFIX: u16 = 0xe000;

// These keypad positions report navigation virtual keys when Num Lock is off.
const WIN32_SCAN_KEYPAD_7: u16 = 0x47;
const WIN32_SCAN_KEYPAD_8: u16 = 0x48;
const WIN32_SCAN_KEYPAD_9: u16 = 0x49;
const WIN32_SCAN_KEYPAD_4: u16 = 0x4b;
const WIN32_SCAN_KEYPAD_5: u16 = 0x4c;
const WIN32_SCAN_KEYPAD_6: u16 = 0x4d;
const WIN32_SCAN_KEYPAD_1: u16 = 0x4f;
const WIN32_SCAN_KEYPAD_2: u16 = 0x50;
const WIN32_SCAN_KEYPAD_3: u16 = 0x51;
const WIN32_SCAN_KEYPAD_0: u16 = 0x52;
const WIN32_SCAN_KEYPAD_DECIMAL: u16 = 0x53;

impl Decoder {
    /// Discard pending surrogate halves after an input discontinuity.
    #[cfg(any(windows, test))]
    pub(crate) fn reset_win32_pairing(&mut self) {
        self.win32.high_surrogate = [None, None];
        self.win32.dead_vks = [0; 4];
    }

    /// Convert a single win32-input-mode CSI sequence
    /// (`CSI vk;sc;ch;kd;cks;rep _`) into a `KeyPress` /
    /// `KeyRelease` run. Recognition leaves the decoder unchanged, including
    /// during Escape lookahead and paste scanning.
    ///
    /// `vk == 0` denotes a synthesized text-only event. Any packet's `ch`
    /// can be a UTF-16 surrogate half; high surrogates are buffered keyed
    /// by `bKeyDown` and combined with the matching low surrogate before
    /// emission.
    pub(super) fn dispatch_win32_input(&self, params: Params<'_>, consumed: usize) -> ParseResult {
        let vk = params.get_or(0, 0) as u16;
        let sc = params.get_or(1, 0) as u16;
        let ch = params.get_or(2, 0);
        let kd = params.get_or(3, 0) != 0;
        let cks = params.get_or(4, 0);
        let rep = params.get_or(5, 1) as u16;
        let mut state = self.win32;
        let result = |key, state| {
            ParseResult::Win32(
                Win32Input {
                    key,
                    down: kd,
                    count: rep,
                    state,
                    alt_prefix: false,
                },
                consumed,
            )
        };

        let mods = win32_translate_mods(cks);

        // Any record can carry half of a UTF-16 surrogate pair: text-only
        // `vk == 0` records, `VK_PACKET` records, and Alt-code releases. A high
        // half is consumed without an event and combined with the next low
        // half of the same direction. Character-free records, such as Alt-code
        // numpad keys, keep a pending half.
        let high = &mut state.high_surrogate[usize::from(kd)];
        let text_char = match ch {
            0 => None,
            0xd800..=0xdbff => {
                *high = Some(ch as u16);
                if vk != 0 {
                    state.last_cks = cks;
                }
                return result(None, state);
            }
            0xdc00..=0xdfff => Some(
                high.take()
                    .and_then(|hi| char::decode_utf16([hi, ch as u16]).next()?.ok())
                    .unwrap_or('\u{fffd}'),
            ),
            _ => {
                *high = None;
                Some(char::from_u32(ch).unwrap_or('\u{fffd}'))
            }
        };

        // vk == 0: text-only record.
        if vk == 0 {
            let Some(code) = text_char else {
                return result(None, state);
            };

            // Apply the same printable/AltGr rules as the vk!=0 path:
            // surface `text` only when held modifiers are consistent
            // with the codepoint actually being typed (no Ctrl/Alt/etc.
            // outside the AltGr combination), and strip Ctrl+Alt when
            // the codepoint comes from AltGr on a non-US layout.
            let altgr_mask = WIN32_LEFT_CTRL_PRESSED | WIN32_RIGHT_ALT_PRESSED;
            let alt_gr = (cks & altgr_mask) == altgr_mask;
            let cks_no_locks = cks & !(WIN32_NUMLOCK_ON | WIN32_SCROLLLOCK_ON);
            let mut effective_mods = mods;
            let printable = !code.is_control()
                && (cks_no_locks == 0
                    || cks_no_locks == WIN32_SHIFT_PRESSED
                    || cks_no_locks == WIN32_CAPSLOCK_ON
                    || cks_no_locks == (WIN32_SHIFT_PRESSED | WIN32_CAPSLOCK_ON)
                    || alt_gr);
            if printable && alt_gr {
                effective_mods.remove(KeyModifiers::CTRL);
                effective_mods.remove(KeyModifiers::ALT);
            }
            let key_code = if code == ' ' {
                KeyCode::Space
            } else {
                KeyCode::Char(code)
            };
            let mut key = Key::new(key_code, effective_mods);
            if printable {
                key.text = Some(code.to_string());
            }
            key.normalize();
            return result(Some(key), state);
        }

        // Modifier keys can lose their direction bit on release; fall back
        // to the previously-recorded control-key state to recover it.
        let prev_cks = state.last_cks;
        state.last_cks = cks;
        // An IME sends VK_PROCESSKEY for keys it consumes; its text arrives in
        // later records.
        if vk == vk_consts::PROCESSKEY {
            return result(None, state);
        }
        let location = win32_key_location(vk, sc, kd, cks, prev_cks);
        let mut base_code = win32_vk_to_keycode(vk);
        // A dead key press has no character; the next record carries the composed text. The
        // decoder cannot ask the keyboard layout, so a character-free press of a text key without
        // Ctrl or Alt, or with AltGr, produces no event. Its release produces no event either.
        // Ctrl and Alt shortcuts can lack a character and still decode.
        let altgr_mask = WIN32_LEFT_CTRL_PRESSED | WIN32_RIGHT_ALT_PRESSED;
        let alt_gr = (cks & altgr_mask) == altgr_mask;
        if text_char.is_none() && matches!(base_code, Some(KeyCode::Char(_))) {
            if kd && (alt_gr || !mods.intersects(KeyModifiers::CTRL | KeyModifiers::ALT)) {
                state.set_dead(vk, true);
                return result(None, state);
            }
            if !kd && state.set_dead(vk, false) {
                return result(None, state);
            }
        }
        if kd {
            state.set_dead(vk, false);
        }
        let mut text: Option<String> = None;

        // AltGr (left ctrl + right alt) on non-US layouts produces printable
        // text — strip the Ctrl/Alt modifiers and surface the composed glyph.
        let mut effective_mods = mods;
        // NumLock, ScrollLock, and the enhanced-key flag do not suppress text.
        let cks_no_locks = cks & !(WIN32_NUMLOCK_ON | WIN32_SCROLLLOCK_ON | WIN32_ENHANCED_KEY);

        let print_code = text_char.unwrap_or('\0');
        if !print_code.is_control() {
            // Promote alpha vk codes into their typed character so callers
            // that match on `KeyCode::Char` get the actual glyph. A typed
            // space is `KeyCode::Space` to match other decoder paths, also
            // for keys without a code, such as VK_PACKET.
            base_code = Some(if print_code == ' ' {
                KeyCode::Space
            } else {
                KeyCode::Char(print_code)
            });
            let printable = cks_no_locks == 0
                || cks_no_locks == WIN32_SHIFT_PRESSED
                || cks_no_locks == WIN32_CAPSLOCK_ON
                || cks_no_locks == (WIN32_SHIFT_PRESSED | WIN32_CAPSLOCK_ON)
                || alt_gr;
            if printable {
                text = Some(print_code.to_string());
                if alt_gr {
                    effective_mods.remove(KeyModifiers::CTRL);
                    effective_mods.remove(KeyModifiers::ALT);
                }
            }
        }

        // A key without a known code or text has nothing to report.
        let Some(base_code) = base_code else {
            return result(None, state);
        };
        let mut key = Key::new(base_code, effective_mods);
        key.location = location;
        if let Some(t) = text {
            key.text = Some(t);
        }
        key.normalize();
        result(Some(key), state)
    }

    pub(super) fn accept_win32(&mut self, input: Win32Input) -> Option<EventRun> {
        self.win32 = input.state;
        let mut key = input.key?;
        if input.alt_prefix {
            // The prefix applies to the first occurrence, not the remaining run.
            if input.count > 1 {
                let mut repeat = key.clone();
                repeat.repeat = true;
                self.pending
                    .push_run(EventRun::new(Event::KeyPress(repeat), input.count - 1));
            }
            key.modifiers |= KeyModifiers::ALT;
            key.text = None;
            return Some(EventRun::new(Event::KeyPress(key.normalized()), 1));
        }
        let event = if input.down {
            Event::KeyPress(key)
        } else {
            Event::KeyRelease(key)
        };
        Some(EventRun::new(event, input.count))
    }
}

fn win32_translate_mods(cks: u32) -> KeyModifiers {
    let mut m = KeyModifiers::empty();
    if cks & (WIN32_LEFT_CTRL_PRESSED | WIN32_RIGHT_CTRL_PRESSED) != 0 {
        m |= KeyModifiers::CTRL;
    }
    if cks & (WIN32_LEFT_ALT_PRESSED | WIN32_RIGHT_ALT_PRESSED) != 0 {
        m |= KeyModifiers::ALT;
    }
    if cks & WIN32_SHIFT_PRESSED != 0 {
        m |= KeyModifiers::SHIFT;
    }
    if cks & WIN32_CAPSLOCK_ON != 0 {
        m |= KeyModifiers::CAPS_LOCK;
    }
    if cks & WIN32_NUMLOCK_ON != 0 {
        m |= KeyModifiers::NUM_LOCK;
    }
    if cks & WIN32_SCROLLLOCK_ON != 0 {
        m |= KeyModifiers::SCROLL_LOCK;
    }
    m
}

#[allow(dead_code, non_upper_case_globals)]
mod vk_consts {
    pub const BACK: u16 = 0x08;
    pub const TAB: u16 = 0x09;
    pub const CLEAR: u16 = 0x0c;
    pub const RETURN: u16 = 0x0d;
    pub const SHIFT: u16 = 0x10;
    pub const CONTROL: u16 = 0x11;
    pub const MENU: u16 = 0x12;
    pub const PAUSE: u16 = 0x13;
    pub const CAPITAL: u16 = 0x14;
    pub const ESCAPE: u16 = 0x1b;
    pub const SPACE: u16 = 0x20;
    pub const PRIOR: u16 = 0x21;
    pub const NEXT: u16 = 0x22;
    pub const END: u16 = 0x23;
    pub const HOME: u16 = 0x24;
    pub const LEFT: u16 = 0x25;
    pub const UP: u16 = 0x26;
    pub const RIGHT: u16 = 0x27;
    pub const DOWN: u16 = 0x28;
    pub const SELECT: u16 = 0x29;
    pub const SNAPSHOT: u16 = 0x2c;
    pub const INSERT: u16 = 0x2d;
    pub const DELETE: u16 = 0x2e;
    pub const LWIN: u16 = 0x5b;
    pub const RWIN: u16 = 0x5c;
    pub const APPS: u16 = 0x5d;
    pub const NUMPAD0: u16 = 0x60;
    pub const NUMPAD9: u16 = 0x69;
    pub const MULTIPLY: u16 = 0x6a;
    pub const ADD: u16 = 0x6b;
    pub const SEPARATOR: u16 = 0x6c;
    pub const SUBTRACT: u16 = 0x6d;
    pub const DECIMAL: u16 = 0x6e;
    pub const DIVIDE: u16 = 0x6f;
    pub const F1: u16 = 0x70;
    pub const F24: u16 = 0x87;
    pub const NUMLOCK: u16 = 0x90;
    pub const SCROLL: u16 = 0x91;
    pub const LSHIFT: u16 = 0xa0;
    pub const RSHIFT: u16 = 0xa1;
    pub const LCONTROL: u16 = 0xa2;
    pub const RCONTROL: u16 = 0xa3;
    pub const LMENU: u16 = 0xa4;
    pub const RMENU: u16 = 0xa5;
    pub const VOLUME_MUTE: u16 = 0xad;
    pub const VOLUME_DOWN: u16 = 0xae;
    pub const VOLUME_UP: u16 = 0xaf;
    pub const MEDIA_NEXT_TRACK: u16 = 0xb0;
    pub const MEDIA_PREV_TRACK: u16 = 0xb1;
    pub const MEDIA_STOP: u16 = 0xb2;
    pub const MEDIA_PLAY_PAUSE: u16 = 0xb3;
    pub const OEM_1: u16 = 0xba;
    pub const OEM_PLUS: u16 = 0xbb;
    pub const OEM_COMMA: u16 = 0xbc;
    pub const OEM_MINUS: u16 = 0xbd;
    pub const OEM_PERIOD: u16 = 0xbe;
    pub const OEM_2: u16 = 0xbf;
    pub const OEM_3: u16 = 0xc0;
    pub const OEM_4: u16 = 0xdb;
    pub const OEM_5: u16 = 0xdc;
    pub const OEM_6: u16 = 0xdd;
    pub const OEM_7: u16 = 0xde;
    pub const PROCESSKEY: u16 = 0xe5;
}

fn win32_key_location(vk: u16, sc: u16, down: bool, cks: u32, last_cks: u32) -> KeyLocation {
    use KeyLocation::{Keypad, Left, Right, Standard};
    use vk_consts as v;
    let enhanced = cks & WIN32_ENHANCED_KEY != 0;
    match vk {
        v::LSHIFT | v::LCONTROL | v::LMENU | v::LWIN => Left,
        v::RSHIFT | v::RCONTROL | v::RMENU | v::RWIN => Right,
        // Shift has separate scan codes, not an enhanced-key side bit.
        v::SHIFT => match sc {
            WIN32_SCAN_LEFT_SHIFT => Left,
            WIN32_SCAN_RIGHT_SHIFT => Right,
            _ => Standard,
        },
        v::CONTROL | v::MENU => {
            let (left, right, scan) = if vk == v::CONTROL {
                (
                    WIN32_LEFT_CTRL_PRESSED,
                    WIN32_RIGHT_CTRL_PRESSED,
                    WIN32_SCAN_CTRL,
                )
            } else {
                (
                    WIN32_LEFT_ALT_PRESSED,
                    WIN32_RIGHT_ALT_PRESSED,
                    WIN32_SCAN_ALT,
                )
            };
            if enhanced || sc == (WIN32_SCAN_E0_PREFIX | scan) {
                return Right;
            }
            // Only added bits identify presses; only removed bits identify releases.
            let changed = if down {
                cks & !last_cks
            } else {
                last_cks & !cks
            } & (left | right);
            if changed == left {
                Left
            } else if changed == right {
                Right
            } else if sc == scan {
                Left
            } else {
                let held = if down { cks } else { last_cks };
                match held & (left | right) {
                    bits if bits == left => Left,
                    bits if bits == right => Right,
                    _ => Standard,
                }
            }
        }
        v::RETURN if enhanced => Keypad,
        v::NUMPAD0..=v::NUMPAD9
        | v::MULTIPLY
        | v::ADD
        | v::SEPARATOR
        | v::SUBTRACT
        | v::DECIMAL
        | v::DIVIDE => Keypad,
        // Dedicated navigation keys use the enhanced flag. The same scan
        // codes without that flag identify the numeric keypad.
        v::HOME if !enhanced && sc == WIN32_SCAN_KEYPAD_7 => Keypad,
        v::UP if !enhanced && sc == WIN32_SCAN_KEYPAD_8 => Keypad,
        v::PRIOR if !enhanced && sc == WIN32_SCAN_KEYPAD_9 => Keypad,
        v::LEFT if !enhanced && sc == WIN32_SCAN_KEYPAD_4 => Keypad,
        v::CLEAR if !enhanced && sc == WIN32_SCAN_KEYPAD_5 => Keypad,
        v::RIGHT if !enhanced && sc == WIN32_SCAN_KEYPAD_6 => Keypad,
        v::END if !enhanced && sc == WIN32_SCAN_KEYPAD_1 => Keypad,
        v::DOWN if !enhanced && sc == WIN32_SCAN_KEYPAD_2 => Keypad,
        v::NEXT if !enhanced && sc == WIN32_SCAN_KEYPAD_3 => Keypad,
        v::INSERT if !enhanced && sc == WIN32_SCAN_KEYPAD_0 => Keypad,
        v::DELETE if !enhanced && sc == WIN32_SCAN_KEYPAD_DECIMAL => Keypad,
        _ => Standard,
    }
}

fn win32_vk_to_keycode(vk: u16) -> Option<KeyCode> {
    use vk_consts as v;
    Some(match vk {
        v::BACK => KeyCode::Backspace,
        v::TAB => KeyCode::Tab,
        v::RETURN => KeyCode::Enter,
        v::SHIFT | v::LSHIFT | v::RSHIFT => KeyCode::Shift,
        v::CONTROL | v::LCONTROL | v::RCONTROL => KeyCode::Ctrl,
        v::MENU | v::LMENU | v::RMENU => KeyCode::Alt,
        v::PAUSE => KeyCode::Pause,
        v::CAPITAL => KeyCode::CapsLock,
        v::ESCAPE => KeyCode::Escape,
        v::SPACE => KeyCode::Space,
        v::CLEAR => KeyCode::Begin,
        v::PRIOR => KeyCode::PageUp,
        v::NEXT => KeyCode::PageDown,
        v::END => KeyCode::End,
        v::HOME => KeyCode::Home,
        v::LEFT => KeyCode::Left,
        v::UP => KeyCode::Up,
        v::RIGHT => KeyCode::Right,
        v::DOWN => KeyCode::Down,
        v::SNAPSHOT => KeyCode::PrintScreen,
        v::INSERT => KeyCode::Insert,
        v::DELETE => KeyCode::Delete,
        v::LWIN | v::RWIN => KeyCode::Super,
        v::APPS => KeyCode::Menu,
        v::NUMLOCK => KeyCode::NumLock,
        v::SCROLL => KeyCode::ScrollLock,
        v::VOLUME_MUTE => KeyCode::VolumeMute,
        v::VOLUME_DOWN => KeyCode::VolumeDown,
        v::VOLUME_UP => KeyCode::VolumeUp,
        v::MEDIA_NEXT_TRACK => KeyCode::MediaNext,
        v::MEDIA_PREV_TRACK => KeyCode::MediaPrev,
        v::MEDIA_STOP => KeyCode::MediaStop,
        v::MEDIA_PLAY_PAUSE => KeyCode::MediaPlayPause,
        v::MULTIPLY => KeyCode::Char('*'),
        v::ADD => KeyCode::Char('+'),
        v::SEPARATOR => KeyCode::Char(','),
        v::SUBTRACT => KeyCode::Char('-'),
        v::DECIMAL => KeyCode::Char('.'),
        v::DIVIDE => KeyCode::Char('/'),
        v::OEM_1 => KeyCode::Char(';'),
        v::OEM_PLUS => KeyCode::Char('+'),
        v::OEM_COMMA => KeyCode::Char(','),
        v::OEM_MINUS => KeyCode::Char('-'),
        v::OEM_PERIOD => KeyCode::Char('.'),
        v::OEM_2 => KeyCode::Char('/'),
        v::OEM_3 => KeyCode::Char('`'),
        v::OEM_4 => KeyCode::Char('['),
        v::OEM_5 => KeyCode::Char('\\'),
        v::OEM_6 => KeyCode::Char(']'),
        v::OEM_7 => KeyCode::Char('\''),
        x if (v::F1..=v::F24).contains(&x) => KeyCode::F((x - v::F1 + 1) as u8),
        x if (v::NUMPAD0..=v::NUMPAD9).contains(&x) => {
            KeyCode::Char((b'0' + (x - v::NUMPAD0) as u8) as char)
        }
        x if (b'0' as u16..=b'9' as u16).contains(&x) => KeyCode::Char(x as u8 as char),
        x if (b'A' as u16..=b'Z' as u16).contains(&x) => {
            // Lowercase the alpha key — Shift/Caps adjustment happens in
            // the caller via the unicode `ch` field.
            KeyCode::Char((x as u8 + 32) as char)
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_keep_location_independent_of_logical_code_and_text() {
        use KeyLocation::{Keypad, Left, Right, Standard};
        use vk_consts as v;

        // Literal packet values keep these fixtures independent of the decoder constants.
        for (vk, scan, control, ch, code, location) in [
            (v::LSHIFT, 0, 0, 0, KeyCode::Shift, Left),
            (v::RSHIFT, 0, 0, 0, KeyCode::Shift, Right),
            (v::LCONTROL, 0, 0, 0, KeyCode::Ctrl, Left),
            (v::RCONTROL, 0, 0, 0, KeyCode::Ctrl, Right),
            (v::LMENU, 0, 0, 0, KeyCode::Alt, Left),
            (v::RMENU, 0, 0, 0, KeyCode::Alt, Right),
            (v::LWIN, 0, 0, 0, KeyCode::Super, Left),
            (v::RWIN, 0, 0, 0, KeyCode::Super, Right),
            (v::SHIFT, 0x2a, 16, 0, KeyCode::Shift, Left),
            (v::SHIFT, 0x36, 16, 0, KeyCode::Shift, Right),
            (v::SHIFT, 0, 272, 0, KeyCode::Shift, Standard),
            (v::CONTROL, 0x1d, 0, 0, KeyCode::Ctrl, Left),
            (v::CONTROL, 0x1d, 256, 0, KeyCode::Ctrl, Right),
            (v::CONTROL, 0, 0, 0, KeyCode::Ctrl, Standard),
            (v::CONTROL, 0, 12, 0, KeyCode::Ctrl, Standard),
            (v::MENU, 0x38, 0, 0, KeyCode::Alt, Left),
            (v::MENU, 0x38, 256, 0, KeyCode::Alt, Right),
            (v::MENU, 0, 0, 0, KeyCode::Alt, Standard),
            (v::RETURN, 0x1c, 0, 13, KeyCode::Enter, Standard),
            (v::RETURN, 0x1c, 256, 13, KeyCode::Enter, Keypad),
            (v::HOME, 0x47, 0, 0, KeyCode::Home, Keypad),
            (v::UP, 0x48, 0, 0, KeyCode::Up, Keypad),
            (v::PRIOR, 0x49, 0, 0, KeyCode::PageUp, Keypad),
            (v::LEFT, 0x4b, 0, 0, KeyCode::Left, Keypad),
            (v::CLEAR, 0x4c, 0, 0, KeyCode::Begin, Keypad),
            (v::RIGHT, 0x4d, 0, 0, KeyCode::Right, Keypad),
            (v::END, 0x4f, 0, 0, KeyCode::End, Keypad),
            (v::DOWN, 0x50, 0, 0, KeyCode::Down, Keypad),
            (v::NEXT, 0x51, 0, 0, KeyCode::PageDown, Keypad),
            (v::INSERT, 0x52, 0, 0, KeyCode::Insert, Keypad),
            (v::DELETE, 0x53, 0, 0, KeyCode::Delete, Keypad),
            (v::UP, 0x48, 256, 0, KeyCode::Up, Standard),
            (v::UP, 0, 0, 0, KeyCode::Up, Standard),
            (v::NUMPAD0, 0x52, 32, 48, KeyCode::Char('0'), Keypad),
            (v::NUMPAD9, 0x49, 32, 57, KeyCode::Char('9'), Keypad),
            (v::DECIMAL, 0x53, 32, 44, KeyCode::Char(','), Keypad),
            (v::DIVIDE, 0x35, 256, 47, KeyCode::Char('/'), Keypad),
            (v::MULTIPLY, 0x37, 0, 42, KeyCode::Char('*'), Keypad),
            (v::ADD, 0x4e, 0, 43, KeyCode::Char('+'), Keypad),
            (v::SEPARATOR, 0x7e, 0, 44, KeyCode::Char(','), Keypad),
            (v::SUBTRACT, 0x4a, 0, 45, KeyCode::Char('-'), Keypad),
            (v::NUMPAD0 + 1, 0x4f, 32, 233, KeyCode::Char('é'), Keypad),
        ] {
            for down in [false, true] {
                let body = format!("{vk};{scan};{ch};{};{control};1", u8::from(down));
                let decoder = Decoder::default();
                let ParseResult::Win32(input, _) =
                    decoder.dispatch_win32_input(Params::from_raw(body.as_bytes()), body.len() + 3)
                else {
                    panic!("expected Win32 input for {body}");
                };
                assert_eq!(input.down, down);
                let key = input.key.unwrap();
                assert_eq!(key.code, code, "{body}");
                assert_eq!(key.location, location, "{body}");
                if let KeyCode::Char(c) = code {
                    assert_eq!(key.text.as_deref(), Some(c.to_string().as_str()), "{body}");
                }
            }
        }
    }

    #[test]
    fn surrogate_halves_combine_across_packets_with_a_virtual_key() {
        // VK_PACKET (231) records carry U+1F680 as D83D DE80. Halves pair only within one
        // direction, so interleaved press and release halves still combine.
        let mut decoder = Decoder::default();
        let events = decoder.parse(
            b"\x1b[231;0;55357;1;0;1_\x1b[231;0;55357;0;0;1_\
              \x1b[231;0;56960;1;0;1_\x1b[231;0;56960;0;0;1_",
        );
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(matches!(events[0], Event::KeyPress(_)), "{events:?}");
        assert!(matches!(events[1], Event::KeyRelease(_)), "{events:?}");
        for event in &events {
            let key = event.as_key().unwrap();
            assert_eq!(key.code, KeyCode::Char('🚀'));
            assert_eq!(key.text.as_deref(), Some("🚀"));
        }
    }

    #[test]
    fn dead_key_press_and_release_produce_no_event_before_composed_text() {
        // VK_OEM_7 (222) is a dead key on US-International, plain and shifted. VK 0x32 with
        // AltGr (Left Ctrl + Right Alt) is the caron dead key on Czech and Polish layouts.
        for (press, release) in [
            (
                b"\x1b[222;40;0;1;0;1_".as_slice(),
                b"\x1b[222;40;0;0;0;1_".as_slice(),
            ),
            (b"\x1b[222;40;0;1;16;1_", b"\x1b[222;40;0;0;16;1_"),
            (b"\x1b[50;3;0;1;9;1_", b"\x1b[50;3;0;0;9;1_"),
        ] {
            let mut decoder = Decoder::default();
            let mut events = decoder.parse(press);
            events.extend(decoder.parse(release));
            events.extend(decoder.parse(b"\x1b[69;18;233;1;0;1_\x1b[69;18;233;0;0;1_"));
            assert_eq!(events.len(), 2, "{events:?}");
            assert!(matches!(events[0], Event::KeyPress(_)), "{events:?}");
            assert!(matches!(events[1], Event::KeyRelease(_)), "{events:?}");
            for event in &events {
                let key = event.as_key().unwrap();
                assert_eq!(key.code, KeyCode::Char('é'));
                assert_eq!(key.text.as_deref(), Some("é"));
            }
        }
    }

    #[test]
    fn overlapping_dead_keys_drop_both_releases() {
        // VK_OEM_7 and VK_OEM_6 pressed together, then released in press order.
        let mut decoder = Decoder::default();
        let events = decoder.parse(
            b"\x1b[222;40;0;1;0;1_\x1b[221;27;0;1;0;1_\
              \x1b[222;40;0;0;0;1_\x1b[221;27;0;0;0;1_",
        );
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn character_free_shortcuts_still_decode() {
        for (vk, sc, ch, cks, code, modifiers) in [
            // Ctrl+' has no control character; Ctrl+A reports SOH.
            (222, 40, 0, 8, KeyCode::Char('\''), KeyModifiers::CTRL),
            (65, 30, 1, 8, KeyCode::Char('a'), KeyModifiers::CTRL),
            (221, 27, 0, 2, KeyCode::Char(']'), KeyModifiers::ALT),
            // Ctrl + Left Alt is a shortcut, not AltGr.
            (
                50,
                3,
                0,
                10,
                KeyCode::Char('2'),
                KeyModifiers::CTRL.union(KeyModifiers::ALT),
            ),
            // Ctrl+@ is Ctrl+Shift+2 on a US layout.
            (
                50,
                3,
                0,
                24,
                KeyCode::Char('2'),
                KeyModifiers::CTRL.union(KeyModifiers::SHIFT),
            ),
        ] {
            let mut decoder = Decoder::default();
            for kd in [1, 0] {
                let wire = format!("\x1b[{vk};{sc};{ch};{kd};{cks};1_");
                let events = decoder.parse(wire.as_bytes());
                let [event] = events.as_slice() else {
                    panic!("expected one event for {wire:?}: {events:?}");
                };
                assert_eq!(matches!(event, Event::KeyPress(_)), kd == 1, "{wire:?}");
                let key = event.as_key().unwrap();
                assert_eq!(key.code, code, "{wire:?}");
                assert_eq!(key.modifiers, modifiers, "{wire:?}");
                assert_eq!(key.text, None, "{wire:?}");
            }
        }
    }

    #[test]
    fn committed_text_packets_report_the_typed_key() {
        for (wire, code) in [
            // VK_PACKET (231) carries committed text, such as IME output.
            (b"\x1b[231;0;32;1;0;1_".as_slice(), KeyCode::Space),
            (b"\x1b[231;0;233;1;0;1_", KeyCode::Char('é')),
            (b"\x1b[231;0;26085;1;0;1_", KeyCode::Char('日')),
            (b"\x1b[0;0;32;1;0;1_", KeyCode::Space),
        ] {
            let events = Decoder::default().parse(wire);
            let [Event::KeyPress(key)] = events.as_slice() else {
                panic!("expected one press for {wire:?}: {events:?}");
            };
            assert_eq!(key.code, code, "{wire:?}");
            let text = key.char().map(String::from);
            assert_eq!(key.text, text, "{wire:?}");
        }
    }

    #[test]
    fn packets_without_a_key_or_text_produce_no_event() {
        for wire in [
            // Unmapped vk 0xFF and text-only vk 0, without a character.
            b"\x1b[255;0;0;1;0;1_".as_slice(),
            b"\x1b[255;0;0;0;0;1_",
            b"\x1b[0;0;0;1;0;1_",
            // VK_PROCESSKEY (229) for a key that an IME consumes.
            b"\x1b[229;30;0;1;0;1_",
            b"\x1b[229;30;97;1;0;1_",
        ] {
            let events = Decoder::default().parse(wire);
            assert!(events.is_empty(), "{wire:?}: {events:?}");
        }
    }

    #[test]
    fn generic_modifier_packets_keep_side_across_accepted_records() {
        for (vk, mask, code, location) in [
            (
                17,
                WIN32_LEFT_CTRL_PRESSED,
                KeyCode::Ctrl,
                KeyLocation::Left,
            ),
            (
                17,
                WIN32_RIGHT_CTRL_PRESSED,
                KeyCode::Ctrl,
                KeyLocation::Right,
            ),
            (18, WIN32_LEFT_ALT_PRESSED, KeyCode::Alt, KeyLocation::Left),
            (
                18,
                WIN32_RIGHT_ALT_PRESSED,
                KeyCode::Alt,
                KeyLocation::Right,
            ),
        ] {
            let mut decoder = Decoder::default();
            for (down, control) in [(true, mask), (true, mask), (false, 0)] {
                let bytes = format!("\x1b[{vk};0;0;{};{control};1_", u8::from(down));
                let events = decoder.parse(bytes.as_bytes());
                assert_eq!(events.len(), 1);
                let key = events[0].as_key().unwrap();
                assert_eq!(key.code, code);
                assert_eq!(key.location, location, "{bytes:?}");
            }
        }
    }
}
