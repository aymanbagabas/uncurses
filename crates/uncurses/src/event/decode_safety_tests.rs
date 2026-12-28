//! Decode refactor safety tests.
//!
//! ## Purpose
//!
//! These tests feed representative byte sequences through several chunking
//! strategies and assert the same normalized event stream. They protect the
//! decoder's buffering contract while allowing paste chunk boundaries to differ
//! by input split.
//!
//! ## Strategies
//!
//! * whole input in one [`Decoder::parse`](crate::event::Decoder::parse) call;
//! * byte-by-byte input;
//! * every possible two-part split.
//!
//! ## Gotchas
//!
//! Adjacent paste, clipboard, or string chunks are merged before comparison because
//! chunk granularity is not semantic; reassembled bytes are.
#![cfg(test)]

use super::Event;
use super::decode::{Decoder, DecoderFlags};

/// Feed all bytes at once.
fn parse_whole(data: &[u8]) -> Vec<Event> {
    let mut p = Decoder::new(DecoderFlags::empty());
    p.parse(data)
}

/// Feed one byte at a time.
fn parse_byte_by_byte(data: &[u8]) -> Vec<Event> {
    let mut p = Decoder::new(DecoderFlags::empty());
    let mut events = Vec::new();
    for b in data {
        events.extend(p.parse(std::slice::from_ref(b)));
    }
    events
}

/// Feed `data[..i]` then `data[i..]`.
fn parse_split_at(data: &[u8], i: usize) -> Vec<Event> {
    let mut p = Decoder::new(DecoderFlags::empty());
    let mut events = p.parse(&data[..i]);
    events.extend(p.parse(&data[i..]));
    events
}

/// Merge adjacent chunks so comparisons depend on content, not input splits.
pub(super) fn normalize(events: Vec<Event>) -> Vec<Event> {
    let mut out: Vec<Event> = Vec::with_capacity(events.len());
    for ev in events {
        match (out.last_mut(), ev) {
            (Some(Event::PasteChunk(prev)), Event::PasteChunk(bytes))
            | (Some(Event::ClipboardChunk(prev)), Event::ClipboardChunk(bytes))
            | (Some(Event::StringChunk(prev)), Event::StringChunk(bytes)) => {
                prev.extend(bytes);
            }
            (_, ev) => out.push(ev),
        }
    }
    out
}

/// Single canonical input — given a label and its bytes, the three
/// feeding strategies must all agree.
fn assert_split_invariant(label: &str, data: &[u8]) {
    let whole = normalize(parse_whole(data));
    let bbb = normalize(parse_byte_by_byte(data));
    assert_eq!(
        whole, bbb,
        "{label}: byte-by-byte feed disagrees with whole-buffer feed\n  whole = {whole:?}\n  b-by-b = {bbb:?}",
    );
    assert_eq!(repeat_flags(&whole), repeat_flags(&bbb), "{label}");
    for i in 0..=data.len() {
        let split = normalize(parse_split_at(data, i));
        assert_eq!(
            whole, split,
            "{label}: split at offset {i} disagrees with whole-buffer feed\n  whole = {whole:?}\n  split = {split:?}",
        );
        assert_eq!(repeat_flags(&whole), repeat_flags(&split), "{label}, {i}");
    }
}

fn repeat_flags(events: &[Event]) -> Vec<bool> {
    events
        .iter()
        .filter_map(Event::as_key)
        .map(|key| key.repeat)
        .collect()
}

#[test]
fn external_buffer_preserves_escape_prefixes_across_every_split() {
    for data in [
        b"\x1b\x1b[20~".as_slice(),
        b"\x1b\x1b\x1b[A",
        b"\x1b\x1b[200~hello\x1b[201~",
        b"\x1b\x1b[I",
        b"\x1b\x1b]q\x1b\\",
        b"\x1b\x1b[65;30;97;1;0;3_",
    ] {
        let expected = normalize(parse_whole(data));
        for split in 0..=data.len() {
            let mut decoder = Decoder::new(DecoderFlags::empty());
            let mut pending = Vec::new();
            let mut events = Vec::new();
            for chunk in [&data[..split], &data[split..]] {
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
            assert!(pending.is_empty(), "{data:?}, split {split}: {pending:?}");
            let actual = normalize(events);
            assert_eq!(actual, expected, "{data:?}, split {split}");
            assert_eq!(
                repeat_flags(&actual),
                repeat_flags(&expected),
                "{data:?}, split {split}"
            );
        }
    }
}

/// Representative terminal input cases. Each entry is
/// fed through `assert_split_invariant`.
fn corpus() -> Vec<(&'static str, &'static [u8])> {
    vec![
        // ----- ASCII / control / UTF-8 ---------------------------------
        ("plain ascii", b"hello"),
        ("ctrl-c", b"\x03"),
        ("ctrl-a", b"\x01"),
        ("tab", b"\t"),
        ("enter cr", b"\r"),
        ("enter lf", b"\n"),
        ("backspace 0x7f", b"\x7f"),
        ("bare esc (alt none after timeout)", b"\x1b"),
        ("utf-8 two-byte (£)", "£".as_bytes()),
        ("utf-8 three-byte (€)", "€".as_bytes()),
        ("utf-8 four-byte (𝄞)", "𝄞".as_bytes()),
        ("utf-8 mixed run", "aÅ€𝄞z".as_bytes()),
        ("alt-letter", b"\x1ba"),
        ("alt-shift-letter", b"\x1bA"),
        ("alt-utf-8 four-byte (𝄞)", "\x1b𝄞".as_bytes()),
        // ----- SS3 -----------------------------------------------------
        ("ss3 F1", b"\x1bOP"),
        ("ss3 F4", b"\x1bOS"),
        // ----- CSI keys ------------------------------------------------
        ("csi arrow up", b"\x1b[A"),
        ("csi arrow up ctrl", b"\x1b[1;5A"),
        ("csi arrow up shift", b"\x1b[1;2A"),
        ("csi backtab", b"\x1b[Z"),
        ("csi home (CSI H)", b"\x1b[H"),
        ("csi end  (CSI F)", b"\x1b[F"),
        ("csi delete tilde", b"\x1b[3~"),
        ("csi pgup tilde", b"\x1b[5~"),
        ("csi f5 tilde", b"\x1b[15~"),
        ("csi f12 tilde with mods", b"\x1b[24;5~"),
        // ----- CSI focus / cursor / DECRPM / pixel / cell --------------
        ("csi focus in", b"\x1b[I"),
        ("csi focus out", b"\x1b[O"),
        ("csi cursor pos report", b"\x1b[10;42R"),
        ("csi decrpm 1004", b"\x1b[?1004;1$y"),
        ("csi pixel size", b"\x1b[4;480;640t"),
        ("csi cell size", b"\x1b[6;16;8t"),
        // ----- CSI mouse ----------------------------------------------
        ("csi sgr mouse press", b"\x1b[<0;10;5M"),
        ("csi sgr mouse release", b"\x1b[<0;10;5m"),
        ("csi sgr pixel mouse", b"\x1b[<35;200;100M"),
        ("csi urxvt mouse", b"\x1b[32;10;5M"),
        // X10 mouse is 6 raw bytes (CSI M + 3 bytes)
        ("csi x10 mouse", b"\x1b[M !!"),
        // ----- Multiple events in one stream --------------------------
        (
            "burst: text + arrow + mouse + focus",
            b"ab\x1b[Ac\x1b[<0;3;3M\x1b[I",
        ),
        // ----- OSC ----------------------------------------------------
        (
            "osc fg color ST-terminated",
            b"\x1b]10;rgb:abcd/ef01/2345\x1b\\",
        ),
        (
            "osc fg color BEL-terminated",
            b"\x1b]10;rgb:abcd/ef01/2345\x07",
        ),
        ("osc clipboard query", b"\x1b]52;c;?\x07"),
        ("osc clipboard payload", b"\x1b]52;c;YWJjZA==\x1b\\"),
        ("escape before clipboard", b"\x1b\x1b]52;c;YWJjZA==\x07"),
        (
            "clipboard inside paste",
            b"\x1b[200~\x1b]52;c;YWJjZA==\x07\x1b[201~",
        ),
        // ----- DCS ----------------------------------------------------
        ("dcs xtversion", b"\x1bP>|uncurses 0.1.0\x1b\\"),
        ("dcs tertiary DA", b"\x1bP!|00000000\x1b\\"),
        ("dcs xtgettcap", b"\x1bP1+r626365=31\x1b\\"),
        ("dcs bel does NOT terminate", b"\x1bP1+r\x07more\x1b\\"),
        // ----- APC (kitty graphics) -----------------------------------
        ("apc kitty graphics", b"\x1b_Gf=24,s=4,v=4;AAAA\x1b\\"),
        // ----- SOS / PM ----------------------------------------------
        ("sos payload", b"\x1bXpayload\x1b\\"),
        ("pm payload", b"\x1b^payload\x1b\\"),
        // ----- Bracketed paste ----------------------------------------
        ("paste empty", b"\x1b[200~\x1b[201~"),
        ("paste hello", b"\x1b[200~hello\x1b[201~"),
        ("paste with newline", b"\x1b[200~ab\ncd\x1b[201~"),
        ("paste with escape inside", b"\x1b[200~a\x1bb\x1b[201~"),
        (
            "paste preserves control codes",
            b"\x1b[200~a\x01b\x07c\x1b[201~",
        ),
        // ----- Kitty keyboard protocol --------------------------------
        ("kitty key press u-event", b"\x1b[97;1u"),
        ("kitty key repeat", b"\x1b[97;1:2u"),
        ("kitty key release", b"\x1b[97;1:3u"),
        ("escape before kitty repeat", b"\x1b\x1b[97;1:2u"),
        ("kitty key with alternates", b"\x1b[97:65;1u"),
        ("kitty key astral codepoint", b"\x1b[119070;1u"),
        // ----- Recovery / edge ----------------------------------------
        ("two bare ESCs in a row", b"\x1b\x1b"),
        ("esc then printable", b"\x1bx"),
        ("incomplete csi then ascii", b"\x1b[ab"),
    ]
}

#[test]
fn corpus_round_trips_under_every_split() {
    for (label, data) in corpus() {
        assert_split_invariant(label, data);
    }
}

#[test]
fn corpus_concatenated_round_trips_byte_by_byte() {
    // Concatenate the whole corpus and verify that feeding the giant
    // buffer at once produces the same event stream as feeding it
    // one byte at a time. This catches cross-sequence boundary bugs
    // that per-entry tests cannot.
    let mut joined: Vec<u8> = Vec::new();
    for (_, data) in corpus() {
        joined.extend_from_slice(data);
    }
    let whole = normalize(parse_whole(&joined));
    let bbb = normalize(parse_byte_by_byte(&joined));
    assert_eq!(whole, bbb, "concatenated corpus byte-by-byte mismatch");
    assert_eq!(repeat_flags(&whole), repeat_flags(&bbb));
}

#[test]
fn corpus_concatenated_round_trips_under_random_chunking() {
    // Deterministic pseudo-random chunking: feed the corpus in chunks
    // of sizes 1,3,7,2,11,5,13,4,9,6 cycling, and verify the result
    // matches a whole-buffer feed.
    let mut joined: Vec<u8> = Vec::new();
    for (_, data) in corpus() {
        joined.extend_from_slice(data);
    }
    let chunk_sizes = [1usize, 3, 7, 2, 11, 5, 13, 4, 9, 6];
    let whole = normalize(parse_whole(&joined));

    let mut p = Decoder::new(DecoderFlags::empty());
    let mut chunked = Vec::new();
    let mut i = 0;
    let mut ci = 0;
    while i < joined.len() {
        let n = chunk_sizes[ci % chunk_sizes.len()].min(joined.len() - i);
        chunked.extend(p.parse(&joined[i..i + n]));
        i += n;
        ci += 1;
    }
    let chunked = normalize(chunked);
    assert_eq!(whole, chunked, "chunked feed disagrees with whole feed");
    assert_eq!(repeat_flags(&whole), repeat_flags(&chunked));
}

#[test]
fn empty_input_yields_no_events() {
    assert!(parse_whole(b"").is_empty());
}

fn parse_one_chunks<'a>(chunks: impl IntoIterator<Item = &'a [u8]>) -> Vec<Event> {
    let mut decoder = Decoder::default();
    let mut pending = Vec::new();
    let mut events = Vec::new();
    for chunk in chunks {
        pending.extend_from_slice(chunk);
        loop {
            let (consumed, event) = decoder.parse_one(&pending);
            if consumed == 0 && event.is_none() {
                break;
            }
            pending.drain(..consumed);
            events.extend(event);
        }
    }
    assert!(pending.is_empty());
    normalize(events)
}

#[test]
fn printable_runs_match_general_dispatch_across_splits() {
    let every_printable: Vec<u8> = (0x20..=0x7e).collect();
    let inputs: [&[u8]; 9] = [
        &every_printable,
        b"abc\x1b",
        b"abc\x1bdef\x1b[Aghi",
        b"run\x7f\x7fAB C\x08",
        b"caf\xc3",
        b"caf\xc3\xa9 ok\xe2\x9c",
        b"pre\x1b[200~in paste\x1b[201~post",
        b"\x1b\x1b[Aab",
        b"ab\x9b1;5Ccd\x9dx",
    ];
    let state = |d: &Decoder| {
        (
            d.escape_timeout_pending(),
            d.lone_escape_pending(),
            d.escape_before_sequence(),
            d.waiting_for_terminator(),
            d.in_paste(),
        )
    };
    let render = |events: Vec<Event>| format!("{:?}", normalize(events));
    for flags in [DecoderFlags::empty(), DecoderFlags::all()] {
        for data in inputs {
            // `parse` decodes every byte through `try_parse`.
            let expected = render(Decoder::new(flags).parse(data));
            for split in 0..=data.len() {
                let chunks = [&data[..split], &data[split..]];
                let mut runs = (Decoder::new(flags), Vec::new(), Vec::new());
                let mut bytes = (Decoder::new(flags), Vec::new(), Vec::new());
                for chunk in chunks {
                    for (decoder, pending, events, step) in [
                        (&mut runs.0, &mut runs.1, &mut runs.2, chunk.len().max(1)),
                        (&mut bytes.0, &mut bytes.1, &mut bytes.2, 1),
                    ] {
                        for part in chunk.chunks(step) {
                            pending.extend_from_slice(part);
                            loop {
                                let (consumed, event) = decoder.parse_one(pending);
                                if consumed == 0 && event.is_none() {
                                    break;
                                }
                                pending.drain(..consumed);
                                events.extend(event);
                            }
                        }
                    }
                    assert_eq!(runs.1, bytes.1, "{data:?}, split {split}");
                    assert_eq!(state(&runs.0), state(&bytes.0), "{data:?}, split {split}");
                }
                assert_eq!(render(runs.2), expected, "{data:?}, split {split}");
                assert_eq!(render(bytes.2), expected, "{data:?}, split {split}");
            }
        }
    }
}

#[test]
fn paste_scan_preserves_literal_escapes_across_input_splits() {
    let payload = [
        &[b'a'; 128][..],
        b"\x1b[A\xff\xc2\x9c\xd1\x9b201~",
        b"after",
    ]
    .concat();
    let wire = [b"\x1b[200~".as_slice(), &payload, b"\x1b[201~"].concat();
    let expected = [
        Event::PasteStart,
        Event::PasteChunk(payload),
        Event::PasteEnd { complete: true },
    ];
    for split in 0..=wire.len() {
        assert_eq!(
            parse_one_chunks([&wire[..split], &wire[split..]]),
            expected,
            "split {split}"
        );
    }
}

fn assert_key_decoding(data: &[u8], expected: &[Event]) {
    for split in 0..=data.len() {
        for events in [
            normalize(parse_split_at(data, split)),
            parse_one_chunks([&data[..split], &data[split..]]),
        ] {
            assert_eq!(events, expected, "split {split}, data {data:?}");
            assert_eq!(
                repeat_flags(&events),
                repeat_flags(expected),
                "split {split}"
            );
            for (actual, expected) in events.iter().zip(expected) {
                if let (Some(actual), Some(expected)) = (actual.as_key(), expected.as_key()) {
                    assert_eq!(actual.modifiers, expected.modifiers, "split {split}");
                    assert_eq!(actual.text, expected.text, "split {split}");
                    assert_eq!(actual.shifted_key, expected.shifted_key, "split {split}");
                    assert_eq!(actual.base_key, expected.base_key, "split {split}");
                }
            }
        }
    }
    let events = parse_one_chunks(data.chunks(1));
    assert_eq!(events, expected);
    assert_eq!(repeat_flags(&events), repeat_flags(expected));
}

#[test]
fn win32_repeat_phases_and_escape_prefixes_preserve_occurrences() {
    use super::{Key, KeyCode, KeyLocation, KeyModifiers};

    for (vk, scan, ch, state, code, location, locks) in [
        (
            65,
            30,
            97,
            0,
            KeyCode::Char('a'),
            KeyLocation::Standard,
            KeyModifiers::empty(),
        ),
        (
            13,
            28,
            13,
            256,
            KeyCode::Enter,
            KeyLocation::Keypad,
            KeyModifiers::empty(),
        ),
        (
            110,
            83,
            44,
            32,
            KeyCode::Char(','),
            KeyLocation::Keypad,
            KeyModifiers::NUM_LOCK,
        ),
    ] {
        for count in [0u16, 1, 3] {
            for down in [false, true] {
                for escape in [false, true] {
                    let mut wire = if escape { vec![0x1b] } else { Vec::new() };
                    wire.extend_from_slice(
                        format!("\x1b[{vk};{scan};{ch};{};{state};{count}_", u8::from(down))
                            .as_bytes(),
                    );
                    let mut expected = Vec::new();
                    if escape && !down {
                        expected.push(Event::KeyPress(
                            Key::new(KeyCode::Escape, KeyModifiers::empty()).normalized(),
                        ));
                    }
                    for index in 0..count.max(1) {
                        let modifiers = if escape && down && index == 0 {
                            KeyModifiers::ALT
                        } else {
                            KeyModifiers::empty()
                        };
                        let mut key = Key {
                            location,
                            ..Key::new(code, modifiers | locks)
                        }
                        .normalized();
                        key.repeat = down && index != 0;
                        expected.push(if down {
                            Event::KeyPress(key)
                        } else {
                            Event::KeyRelease(key)
                        });
                    }
                    assert_key_decoding(&wire, &expected);
                }
            }
        }
    }
}

#[test]
fn win32_packets_in_paste_preserve_literal_bytes_and_decoder_state() {
    use super::{Key, KeyCode, KeyLocation, KeyModifiers};

    for (before, inside, after, last) in [
        (
            b"".as_slice(),
            b"\x1b[65;30;97;1;0;3_".as_slice(),
            b"z".as_slice(),
            Event::KeyPress(Key::new(KeyCode::Char('z'), KeyModifiers::empty()).normalized()),
        ),
        (
            b"",
            b"\x1b[0;0;55357;1;0;1_",
            b"\x1b[0;0;56832;1;0;1_",
            Event::KeyPress(
                Key::new(KeyCode::Char('\u{fffd}'), KeyModifiers::empty()).normalized(),
            ),
        ),
        (
            b"\x1b[17;29;0;1;4;1_",
            b"\x1b[17;29;0;1;8;1_",
            b"\x1b[17;29;0;0;0;1_",
            Event::KeyRelease(
                Key {
                    location: KeyLocation::Right,
                    ..Key::new(KeyCode::Ctrl, KeyModifiers::empty())
                }
                .normalized(),
            ),
        ),
    ] {
        let wire = [before, b"\x1b[200~", inside, b"\x1b[201~", after].concat();
        let mut expected = Vec::new();
        if !before.is_empty() {
            expected.push(Event::KeyPress(
                Key {
                    location: KeyLocation::Right,
                    ..Key::new(KeyCode::Ctrl, KeyModifiers::CTRL)
                }
                .normalized(),
            ));
        }
        expected.extend([
            Event::PasteStart,
            Event::PasteChunk(inside.to_vec()),
            Event::PasteEnd { complete: true },
            last,
        ]);
        assert_key_decoding(&wire, &expected);
    }
}

#[test]
fn keyboard_protocols_preserve_reported_locations_across_front_doors() {
    use super::{Key, KeyCode, KeyLocation, KeyModifiers};

    for (wire, code, location) in [
        (b"\x1bOM".as_slice(), KeyCode::Enter, KeyLocation::Keypad),
        (b"\x8fq", KeyCode::Char('1'), KeyLocation::Keypad),
        (b"\x1bOX", KeyCode::Char('='), KeyLocation::Keypad),
        (b"\x8fl", KeyCode::Char(','), KeyLocation::Keypad),
        (b"\x1bO ", KeyCode::Space, KeyLocation::Keypad),
        (b"\x8fI", KeyCode::Tab, KeyLocation::Keypad),
        (b"\x1bOA", KeyCode::Up, KeyLocation::Standard),
        (b"\x1b[A", KeyCode::Up, KeyLocation::Standard),
        (b"\r", KeyCode::Enter, KeyLocation::Standard),
        (b"\x1b[E", KeyCode::Begin, KeyLocation::Standard),
    ] {
        assert_key_decoding(
            wire,
            &[Event::KeyPress(
                Key {
                    location,
                    ..Key::new(code, KeyModifiers::empty())
                }
                .normalized(),
            )],
        );
    }
    for phase in 1..=3 {
        let wire = format!("\x1b[57409:44:46;130:{phase};233u");
        let key = Key {
            location: KeyLocation::Keypad,
            repeat: phase == 2,
            text: Some("é".into()),
            shifted_key: Some(','),
            base_key: Some('.'),
            ..Key::new(
                KeyCode::Char('.'),
                KeyModifiers::SHIFT | KeyModifiers::NUM_LOCK,
            )
        }
        .normalized();
        let event = if phase == 3 {
            Event::KeyRelease(key)
        } else {
            Event::KeyPress(key)
        };
        assert_key_decoding(wire.as_bytes(), &[event]);
    }
    let altgr = Key {
        location: KeyLocation::Keypad,
        text: Some("€".into()),
        ..Key::new(KeyCode::Char('€'), KeyModifiers::NUM_LOCK)
    }
    .normalized();
    assert_key_decoding(b"\x1b[110;83;8364;1;41;1_", &[Event::KeyPress(altgr)]);
}

#[test]
fn win32_keypad_shortcuts_do_not_fabricate_text() {
    use super::{Key, KeyCode, KeyLocation, KeyModifiers};

    for (vk, scan, ch, control, code, modifiers) in [
        (
            97,
            79,
            0,
            40,
            '1',
            KeyModifiers::CTRL | KeyModifiers::NUM_LOCK,
        ),
        (107, 78, 43, 8, '+', KeyModifiers::CTRL),
        (
            110,
            83,
            0,
            34,
            '.',
            KeyModifiers::ALT | KeyModifiers::NUM_LOCK,
        ),
    ] {
        for down in [false, true] {
            let wire = format!("\x1b[{vk};{scan};{ch};{};{control};1_", u8::from(down));
            let key = Key {
                location: KeyLocation::Keypad,
                ..Key::new(KeyCode::Char(code), modifiers)
            }
            .normalized();
            let event = if down {
                Event::KeyPress(key)
            } else {
                Event::KeyRelease(key)
            };
            assert_key_decoding(wire.as_bytes(), &[event]);
        }
    }
}

#[test]
fn win32_ctrl_release_uses_scan_code_without_prior_state() {
    use super::{Key, KeyCode, KeyLocation, KeyModifiers};

    for (scan, location) in [(29, KeyLocation::Left), (0, KeyLocation::Standard)] {
        let wire = format!("\x1b[17;{scan};0;0;4;1_");
        assert_key_decoding(
            wire.as_bytes(),
            &[Event::KeyRelease(Key {
                location,
                ..Key::new(KeyCode::Ctrl, KeyModifiers::CTRL)
            })],
        );
    }
}

#[test]
fn win32_alt_release_uses_scan_code_without_prior_state() {
    use super::{Key, KeyCode, KeyLocation, KeyModifiers};

    for (scan, location) in [(56, KeyLocation::Left), (0, KeyLocation::Standard)] {
        let wire = format!("\x1b[18;{scan};0;0;1;1_");
        assert_key_decoding(
            wire.as_bytes(),
            &[Event::KeyRelease(Key {
                location,
                ..Key::new(KeyCode::Alt, KeyModifiers::ALT)
            })],
        );
    }
}

#[test]
fn win32_generic_modifier_releases_keep_the_changed_side() {
    use super::{Key, KeyCode, KeyLocation, KeyModifiers};

    let press = |location| {
        Event::KeyPress(Key {
            location,
            ..Key::new(KeyCode::Ctrl, KeyModifiers::CTRL)
        })
    };
    let release = |location, modifiers| {
        Event::KeyRelease(Key {
            location,
            ..Key::new(KeyCode::Ctrl, modifiers)
        })
    };
    assert_key_decoding(
        b"\x1b[17;29;0;1;8;1_\x1b[17;29;0;1;268;1_\x1b[17;0;0;0;8;1_\x1b[17;0;0;0;0;1_",
        &[
            press(KeyLocation::Left),
            press(KeyLocation::Right),
            release(KeyLocation::Right, KeyModifiers::CTRL),
            release(KeyLocation::Left, KeyModifiers::empty()),
        ],
    );
}
