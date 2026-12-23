//! Probe query output and capability record behavior.

use std::io;

use super::*;
use crate::event::SettingReport;
use crate::layout::Position;

/// Build a probe that writes only the selected optional queries.
pub(crate) fn probe_without_queries(env: &dyn crate::terminal::Env) -> Probe {
    let mut probe = Probe::new(env);
    probe.modes.clear();
    probe.kitty_keyboard = false;
    probe.terminal_name = false;
    probe.modify_other_keys = false;
    probe.termcap = Some(Vec::new());
    probe
}

#[test]
fn explicit_baseline_queries_keep_their_order_and_configuration() {
    use crate::ansi::mode::Mode;

    let mut probe = Probe::new(&crate::terminal::EnvList::from_pairs([
        ("TERM", "xterm-256color"),
        ("COLORTERM", "truecolor"),
    ]));
    probe.eaw_width = true;
    probe.kitty_keyboard = true;
    probe.modes = vec![
        Mode::SYNCHRONIZED_OUTPUT,
        Mode::UNICODE_CORE,
        Mode::IN_BAND_RESIZE,
    ];
    probe.terminal_name = true;
    probe.modify_other_keys = true;
    probe.termcap = Some(vec!["RGB".into(), "Tc".into(), "RGB".into()]);
    probe.foreground_color = true;
    probe.background_color = true;
    probe.cursor_color = true;
    probe.palette_colors = vec![255, 0, 15, 3, 5, 6, 9, 2, 15, 4];
    probe.program_status = true;
    let before = format!("{probe:?}");
    let mut output = Vec::new();
    let caps = probe.query_capabilities(&mut output, true).unwrap();
    assert_eq!(
        output,
        concat!(
            "\r\u{2026}\x1b[6n\r\x1b[2X",
            "\x1b[?u",
            "\x1b[?2026$p\x1b[?2027$p\x1b[?2048$p",
            "\x1b[>q\x1b[?4m",
            "\x1bP+q524742\x1b\\\x1bP+q5463\x1b\\\x1bP+q524742\x1b\\",
            "\x1b]10;?\x07\x1b]11;?\x07\x1b]12;?\x07",
            "\x1b]4;255;?;0;?;15;?;3;?;5;?;6;?;9;?;2;?\x07",
            "\x1b]4;15;?;4;?\x07",
            "\x1b]7501;?\x1b\\\x1b[c",
        )
        .as_bytes()
    );
    assert_eq!(caps.queried_modes(), probe.modes);
    assert_eq!(format!("{probe:?}"), before);
    let expected = output.clone();
    output.clear();
    probe.query_capabilities(&mut output, true).unwrap();
    assert_eq!(output, expected);
    assert_eq!(format!("{probe:?}"), before);
}

#[test]
fn new_probe_queries_session_capabilities_using_the_supplied_environment() {
    use crate::terminal::EnvList;

    for (terminal, colorterm, expected) in [
        ("Apple_Terminal", "", "\x1b[?u\x1b[c"),
        (
            "xterm",
            "",
            concat!(
                "\x1b[?u",
                "\x1b[?2026$p\x1b[?2027$p\x1b[?2048$p\x1b[?69$p",
                "\x1b[>q\x1b[?4m",
                "\x1bP+q524742\x1b\\\x1bP+q5463\x1b\\",
                "\x1b[c",
            ),
        ),
        (
            "xterm",
            "truecolor",
            concat!(
                "\x1b[?u",
                "\x1b[?2026$p\x1b[?2027$p\x1b[?2048$p\x1b[?69$p",
                "\x1b[>q\x1b[?4m",
                "\x1b[c",
            ),
        ),
    ] {
        let env = EnvList::from_pairs([
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", terminal),
            ("COLORTERM", colorterm),
        ]);
        let mut output = Vec::new();
        Probe::new(&env)
            .query_capabilities(&mut output, true)
            .unwrap();
        assert_eq!(output, expected.as_bytes());
    }
}

#[test]
fn empty_probes_write_only_an_optional_terminator_without_flushing() {
    #[derive(Default)]
    struct CountedWriter {
        bytes: Vec<u8>,
        flushes: usize,
    }

    impl Write for CountedWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    let mut probe = probe_without_queries(&crate::terminal::EnvList::new());
    let mut writer = CountedWriter::default();
    let caps = probe.query_capabilities(&mut writer, false).unwrap();
    assert_eq!(caps, Capabilities::default());
    assert!(writer.bytes.is_empty());
    probe.query_capabilities(&mut writer, true).unwrap();
    assert_eq!(writer.bytes, b"\x1b[c");
    assert_eq!(writer.flushes, 0);
    writer.bytes.clear();
    probe.background_color = true;
    probe.query_capabilities(&mut writer, false).unwrap();
    probe.query_capabilities(&mut writer, true).unwrap();
    assert_eq!(writer.bytes, b"\x1b]11;?\x07\x1b]11;?\x07\x1b[c");
    assert_eq!(writer.flushes, 0);
    writer.flush().unwrap();
    assert_eq!(writer.flushes, 1);
}

#[test]
fn probe_propagates_writer_errors_after_partial_output() {
    let mut probe = probe_without_queries(&crate::terminal::EnvList::new());
    probe.kitty_keyboard = true;
    probe.background_color = true;
    let before = format!("{probe:?}");
    let mut bytes = [0; 5];
    let error = probe
        .query_capabilities(&mut &mut bytes[..], true)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WriteZero);
    assert_eq!(&bytes, b"\x1b[?u\x1b");
    assert_eq!(format!("{probe:?}"), before);

    let error = Probe::new(&crate::terminal::EnvList::new())
        .query_capabilities(&mut &mut [][..], true)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WriteZero);
}

#[test]
fn probe_selects_mode_queries_and_kitty_keyboard() {
    use crate::ansi::mode::Mode;
    use crate::terminal::EnvList;

    for apple in [false, true] {
        for kitty_keyboard in [false, true] {
            for modes in [
                vec![],
                vec![Mode::BACKARROW_KEY, Mode::INSERT, Mode::BACKARROW_KEY],
            ] {
                let mut probe = Probe::new(&EnvList::from_pairs([(
                    "TERM_PROGRAM",
                    if apple { "Apple_Terminal" } else { "xterm" },
                )]));
                probe.modes = modes.clone();
                probe.kitty_keyboard = kitty_keyboard;
                probe.terminal_name = true;
                probe.modify_other_keys = true;
                probe.termcap = Some(vec!["RGB".into(), "Tc".into()]);
                let mut output = Vec::new();
                let mut caps = probe.query_capabilities(&mut output, true).unwrap();
                let keyboard = if kitty_keyboard { "\x1b[?u" } else { "" };
                let mode_queries = if !apple && !modes.is_empty() {
                    "\x1b[?67$p\x1b[4$p\x1b[?67$p"
                } else {
                    ""
                };
                let other_queries = if apple {
                    ""
                } else {
                    "\x1b[>q\x1b[?4m\x1bP+q524742\x1b\\\x1bP+q5463\x1b\\"
                };
                assert_eq!(
                    output,
                    format!("{keyboard}{mode_queries}{other_queries}\x1b[c").as_bytes()
                );
                assert_eq!(probe.modes, modes);
                assert_eq!(probe.kitty_keyboard, kitty_keyboard);
                let queried = if apple { &[][..] } else { modes.as_slice() };
                assert_eq!(caps.queried_modes(), queried);
                probe.modes.push(Mode::FOCUS);
                caps.record(&Event::ModeReport {
                    mode: Mode::FOCUS,
                    setting: crate::ansi::mode::ModeSetting::Set,
                });
                assert_eq!(
                    caps.mode(Mode::FOCUS),
                    Some(crate::ansi::mode::ModeSetting::Set)
                );
                caps.record(&Event::PrimaryDeviceAttributes(vec![]));
                assert_eq!(caps.queried_modes(), queried);
            }
        }
    }
}

#[test]
fn capabilities_keep_the_reported_mode_setting_not_just_availability() {
    use crate::ansi::mode::{Mode, ModeSetting};
    let mut caps = Capabilities::default();
    for (mode, setting) in [
        (Mode::SYNCHRONIZED_OUTPUT, ModeSetting::PermanentlySet),
        (Mode::MOUSE_SGR_PIXEL, ModeSetting::Reset),
        (Mode::COLUMN_132, ModeSetting::NotRecognized),
    ] {
        caps.record(&Event::ModeReport { mode, setting });
    }

    // The exact reply survives, so "permanently set" stays distinguishable
    // from "currently set".
    assert_eq!(
        caps.mode(Mode::SYNCHRONIZED_OUTPUT),
        Some(ModeSetting::PermanentlySet)
    );
    assert_eq!(caps.mode(Mode::MOUSE_SGR_PIXEL), Some(ModeSetting::Reset));
    // A definite "no" is recorded, and is not the same as silence.
    assert_eq!(
        caps.mode(Mode::COLUMN_132),
        Some(ModeSetting::NotRecognized)
    );
    assert_eq!(caps.mode(Mode::AUTO_WRAP), None);

    assert!(caps.supports(Mode::SYNCHRONIZED_OUTPUT));
    assert!(caps.supports(Mode::MOUSE_SGR_PIXEL));
    assert!(!caps.supports(Mode::COLUMN_132));
    assert!(!caps.supports(Mode::AUTO_WRAP));
}

#[test]
fn capabilities_record_a_mode_the_program_does_not_act_on() {
    use crate::ansi::mode::{Mode, ModeSetting};

    let mut caps = Capabilities::default();
    // Nothing in the library special-cases DECCKM; it is still recorded, so
    // an app can query any mode it asked about.
    caps.record(&Event::ModeReport {
        mode: Mode::CURSOR_KEYS,
        setting: ModeSetting::Set,
    });

    assert_eq!(caps.mode(Mode::CURSOR_KEYS), Some(ModeSetting::Set));
}

#[test]
fn capabilities_keep_the_raw_primary_da_attributes() {
    let mut caps = Capabilities::default();
    caps.record(&Event::PrimaryDeviceAttributes(vec![
        Some(62),
        Some(4),
        None,
        Some(52),
    ]));

    // 62 is the VT220 service class; 4 and 52 are the capabilities.
    assert_eq!(
        caps.primary_device_attributes(),
        Some([Some(62), Some(4), None, Some(52)].as_slice())
    );
}

#[test]
fn primary_device_attributes_are_none_until_the_terminal_answers() {
    let caps = Capabilities::default();
    assert!(caps.queried_modes().is_empty());
    assert_eq!(caps.primary_device_attributes(), None);
    assert!(!caps.clipboard_write());
    assert_eq!(caps.kitty_keyboard(), None);
    assert_eq!(caps.modify_other_keys(), None);
    assert_eq!(caps.terminal_name(), None);
    assert!(caps.termcap_reports().is_empty());
}

#[test]
fn da1_clipboard_support_uses_modern_attribute_lists_and_keeps_later_reports() {
    let mut caps = Capabilities::default();
    for (attributes, clipboard) in [
        (vec![], false),
        (vec![None, Some(4), Some(52)], false),
        (vec![Some(1), Some(4), Some(52)], false),
        (vec![Some(4), Some(52)], false),
        (vec![Some(52), Some(4)], false),
        (vec![Some(61), None, Some(52)], true),
        (vec![Some(62), Some(4), None, Some(52)], true),
        (vec![Some(64), Some(22)], false),
    ] {
        caps.record(&Event::PrimaryDeviceAttributes(attributes));
        assert_eq!(caps.clipboard_write(), clipboard);
    }
}

#[test]
fn capabilities_keep_the_reported_kitty_flags_and_modify_other_keys() {
    use crate::ansi::kitty::KittyKeyboardFlags;
    let mut caps = Capabilities::default();
    let flags =
        KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES | KittyKeyboardFlags::REPORT_EVENT_TYPES;
    caps.record(&Event::KittyKeyboardEnhancements(flags));
    caps.record(&Event::ModifyOtherKeys(
        crate::event::ModifyOtherKeysMode::Mode2,
    ));

    // The reported value, not merely "it answered".
    assert_eq!(caps.kitty_keyboard(), Some(flags));
    assert_eq!(
        caps.modify_other_keys(),
        Some(crate::event::ModifyOtherKeysMode::Mode2)
    );
}

#[test]
fn an_empty_kitty_reply_still_proves_support() {
    use crate::ansi::kitty::KittyKeyboardFlags;
    let mut caps = Capabilities::default();
    caps.record(&Event::KittyKeyboardEnhancements(
        KittyKeyboardFlags::empty(),
    ));

    // Some(empty) means "supported, nothing enabled"; None would mean silence.
    assert_eq!(caps.kitty_keyboard(), Some(KittyKeyboardFlags::empty()));
}

#[test]
fn a_disabled_modify_other_keys_reply_still_proves_support() {
    use crate::event::ModifyOtherKeysMode;
    let mut caps = Capabilities::default();
    caps.record(&Event::ModifyOtherKeys(ModifyOtherKeysMode::Disabled));

    // The old bool could not say this: answering "disabled" proves the
    // terminal knows the feature, which is not the same as never answering.
    assert_eq!(
        caps.modify_other_keys(),
        Some(ModifyOtherKeysMode::Disabled)
    );
}

#[test]
fn a_later_mode_report_replaces_an_earlier_one() {
    use crate::ansi::mode::{Mode, ModeSetting};
    let mut caps = Capabilities::default();
    for setting in [ModeSetting::Reset, ModeSetting::Set] {
        caps.record(&Event::ModeReport {
            mode: Mode::MOUSE_ANY,
            setting,
        });
    }

    assert_eq!(caps.mode(Mode::MOUSE_ANY), Some(ModeSetting::Set));
    assert_eq!(caps.modes().len(), 1);
}

#[test]
fn capabilities_keep_the_raw_secondary_and_tertiary_device_attributes() {
    let mut caps = Capabilities::default();

    caps.record(&Event::SecondaryDeviceAttributes(vec![
        Some(0),
        Some(95),
        None,
    ]));
    caps.record(&Event::TertiaryDeviceAttributes("00000000".to_string()));

    assert_eq!(
        caps.secondary_device_attributes(),
        Some(&[Some(0), Some(95), None][..]),
        "DA2 is reported unparsed, empty parameters included"
    );
    assert_eq!(caps.tertiary_device_attributes(), Some("00000000"));
}

#[test]
fn capabilities_track_the_latest_color_scheme() {
    let mut caps = Capabilities::default();

    assert_eq!(caps.color_scheme(), None);
    caps.record(&Event::ColorScheme(crate::event::ColorScheme::Dark));
    assert_eq!(caps.color_scheme(), Some(crate::event::ColorScheme::Dark));
    // Mode 2031 keeps reporting as the user toggles the scheme.
    caps.record(&Event::ColorScheme(crate::event::ColorScheme::Light));
    assert_eq!(caps.color_scheme(), Some(crate::event::ColorScheme::Light));
}

#[test]
fn capabilities_keep_termcap_values_and_distinguish_a_no_from_silence() {
    let mut caps = Capabilities::default();
    caps.record(&Event::Termcap {
        recognized: true,
        entries: vec![
            ("TN".to_string(), Some("xterm".to_string())),
            ("Co".to_string(), Some("256".to_string())),
            ("kb".to_string(), None),
            // A value carrying the wire delimiters, which is ordinary:
            // xterm-256color's kf13 is "\E[1;2P".
            ("kf13".to_string(), Some("\x1b[1;2P".to_string())),
        ],
    });
    caps.record(&Event::Termcap {
        recognized: false,
        entries: vec![("RGB".to_string(), None)],
    });

    assert_eq!(caps.termcap("TN"), Some("xterm"));
    assert_eq!(caps.termcap("Co"), Some("256"));
    // A boolean capability arrives with no value but is still supported.
    assert_eq!(caps.termcap("kb"), Some(""));
    assert!(caps.supports_termcap("kb"));
    // Reported unsupported: recorded as a definite no, not as silence.
    assert!(!caps.supports_termcap("RGB"));
    assert_eq!(caps.termcap_reports().get("RGB"), Some(&None));
    assert_eq!(caps.termcap_reports().get("Tc"), None);
    // A value containing `;` and `=` stays one capability.
    assert_eq!(caps.termcap("kf13"), Some("\x1b[1;2P"));
    assert_eq!(caps.termcap_reports().len(), 5);
}

#[test]
fn a_decrqss_setting_report_is_not_recorded() {
    let mut caps = Capabilities::default();
    let before = caps.clone();

    for report in [
        SettingReport::Sgr(crate::ansi::sgr::Sgr {
            params: vec![vec![0], vec![1]],
        }),
        SettingReport::Raw(">4;2m".into()),
        SettingReport::Unrecognized,
    ] {
        caps.record(&Event::SettingReport(report));
    }

    // Current settings belong to the caller, not the capability record.
    assert_eq!(caps, before);
}

#[test]
fn capabilities_ignore_extension_and_unrelated_events() {
    use crate::event::{GlyphReply, GlyphSupport};

    let mut caps = Capabilities::default();
    caps.record(&Event::TerminalName("test terminal".into()));
    let before = caps.clone();
    for event in [
        Event::KittyGraphics {
            options: vec![("i".into(), "1".into())],
            payload: b"OK".to_vec(),
        },
        Event::Glyph(GlyphReply::Support(GlyphSupport {
            formats: vec!["vg".into()],
            capabilities: vec![],
        })),
        Event::DragDrop {
            options: vec![("t".into(), "q".into())],
            payload: vec![],
        },
        Event::PasteStart,
        Event::CursorPosition {
            position: Position::new(2, 0),
            page: 0,
        },
    ] {
        caps.record(&event);
        assert_eq!(caps, before, "{event:?}");
    }
}

/// Visibility support comes from a mode report, like any other mode.
#[test]
fn visibility_support_comes_from_the_generic_mode_report() {
    use crate::ansi::mode::{Mode, ModeSetting};
    let mut caps = Capabilities::default();
    assert!(!caps.supports(Mode::VISIBILITY_REPORTS));

    caps.record(&Event::ModeReport {
        mode: Mode::VISIBILITY_REPORTS,
        setting: ModeSetting::Reset,
    });
    assert!(caps.supports(Mode::VISIBILITY_REPORTS));

    // A DECRPM Ps of 0 or 4 means the terminal does not have the mode.
    for setting in [ModeSetting::NotRecognized, ModeSetting::PermanentlyReset] {
        caps.record(&Event::ModeReport {
            mode: Mode::VISIBILITY_REPORTS,
            setting,
        });
        assert!(
            !caps.supports(Mode::VISIBILITY_REPORTS),
            "{setting:?} must not count as support"
        );
    }
}

#[test]
fn png_capability_needs_its_own_complete_reply_and_handles_short_writes() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let env =
        crate::terminal::EnvList::from_pairs([("TERM", "xterm-kitty"), ("SSH_TTY", "/dev/pts/0")]);
    let mut probe = probe_without_queries(&env);
    probe.kitty_png = NonZeroU32::new(71);
    let mut out = Vec::new();
    let mut caps = probe.query_capabilities(&mut out, true).unwrap();
    let query = String::from_utf8(out).unwrap();
    let (header, rest) = query.split_once(';').unwrap();
    assert_eq!(header, "\x1b_Ga=q,i=71,f=100");
    let (image, after) = rest.split_once("\x1b\\").unwrap();
    assert!(
        STANDARD
            .decode(image)
            .unwrap()
            .starts_with(b"\x89PNG\r\n\x1a\n")
    );
    assert_eq!(after, "\x1b[c");
    caps.record(&Event::KittyKeyboardEnhancements(
        KittyKeyboardFlags::empty(),
    ));
    assert!(caps.kitty_png().is_none());
    let reply = |fields: &str, payload: &[u8]| Event::KittyGraphics {
        options: fields
            .split(',')
            .map(|s| {
                let (k, v) = s.split_once('=').unwrap();
                (k.into(), v.into())
            })
            .collect(),
        payload: payload.to_vec(),
    };
    for (fields, msg) in [
        ("i=72", "OK"),
        ("i=71", "ENOTSUPPORTED:no PNG"),
        ("i=71,i=72", "OK"),
        ("p=71", "OK"),
    ] {
        let mut rejected = caps.clone();
        rejected.record(&reply(fields, msg.as_bytes()));
        assert!(rejected.kitty_png().is_none());
    }
    caps.record(&Event::PrimaryDeviceAttributes(vec![]));
    assert!(caps.kitty_png().is_none());
    caps.record(&reply("i=71", b"OK"));
    let token = caps.kitty_png().unwrap();
    struct Short(Vec<u8>);
    impl Write for Short {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let n = bytes.len().min(7);
            self.0.extend_from_slice(&bytes[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    assert!(token.write(&mut Vec::new(), &[]).is_err());
    for len in [1, 2, 3071, 3072, 3073, 6144, 6145] {
        let bytes = vec![0xa7; len];
        let mut short = Short(Vec::new());
        token.write(&mut short, &bytes).unwrap();
        let text = String::from_utf8(short.0).unwrap();
        let mut decoded = Vec::new();
        let commands: Vec<_> = text.split_terminator("\x1b\\").collect();
        assert_eq!(commands.len(), len.div_ceil(3072));
        for (i, command) in commands.iter().enumerate() {
            let (header, data) = command.split_once(';').unwrap();
            let last = i + 1 == commands.len();
            assert_eq!(header.starts_with("\x1b_Ga=T,f=100,C=1,q=2"), i == 0);
            // Only a chunk with more to come says so; a lone one says nothing.
            let expected = match (i == 0, last) {
                (true, true) => "\x1b_Ga=T,f=100,C=1,q=2",
                (true, false) => "\x1b_Ga=T,f=100,C=1,q=2,m=1",
                (false, true) => "\x1b_Gm=0",
                (false, false) => "\x1b_Gm=1",
            };
            assert_eq!(header, expected);
            assert!(data.len() <= 4096);
            decoded.extend(STANDARD.decode(data).unwrap());
        }
        assert_eq!(decoded, bytes);
    }
}

#[test]
fn ssh_without_replies_needs_no_extended_terminal_features() {
    use crate::renderer::{Optimizations, Renderer};
    for key in ["SSH_CLIENT", "SSH_CONNECTION", "SSH_TTY", "STY", "TMUX"] {
        let env = crate::terminal::EnvList::from_pairs([("TERM", "xterm-kitty"), (key, "1")]);
        let mut f = Renderer::new();
        f.configure_terminal(&env, true);
        assert!(!f.optimizations().intersects(
            Optimizations::BCE | Optimizations::REP | Optimizations::CHT | Optimizations::CBT
        ));
        assert!(!f.synchronized_output());
        assert!(!Optimizations::supports_decst8c(&env));
    }
    let env = crate::terminal::EnvList::from_pairs([("SSH_TTY", "/dev/pts/0")]);
    assert_eq!(Optimizations::from_env(&env), Optimizations::none());
}
