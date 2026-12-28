//! Integration-style tests for [`Program`] — terminal/input mode toggles,
//! save/restore round-trips, capability records and adoption, origin requests, and
//! lifecycle over a real pty.
//!
//! Most build a [`Program`] over an in-memory buffer via
//! [`Program::for_test`]. The writer is `&RefCell<Vec<u8>>` rather than
//! `&mut Vec<u8>` because a [`Program`] hands its [`Screen`] a copy of the
//! output handle, so the handle has to be [`Copy`]; read the emitted bytes
//! back with [`out`].

use std::cell::RefCell;
use std::sync::{Arc, Mutex};

use super::*;
use crate::event::ProgramStatusCapabilities;
use crate::event::SettingReport;
use crate::layout::Position;
use crate::probe::Probe as _;
use crate::text::TextSurface;

#[cfg(any(unix, windows))]
fn null_input() -> std::io::PipeReader {
    // A pipe read end is epoll/kqueue-registerable (unlike /dev/null), which
    // EventSource::new requires. The write end is dropped; tests never read.
    let (reader, _writer) = std::io::pipe().unwrap();
    reader
}

/// A [`Copy`] writer that appends into a borrowed buffer, so the same handle
/// can sit in both the [`Terminal`](crate::terminal::Terminal) and the
/// [`Screen`] the way a real `Stdout` does.
#[derive(Clone, Copy)]
struct TestOut<'a>(&'a RefCell<Vec<u8>>);

impl Write for TestOut<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Everything written to `buf` so far, as a string.
fn written(buf: &RefCell<Vec<u8>>) -> String {
    String::from_utf8_lossy(&buf.borrow()).into_owned()
}

#[test]
fn extended_cursor_position_request_flushes() {
    let out = RefCell::new(Vec::new());
    let mut program = Program::for_test(&out, (80, 24));
    program.request_extended_cursor_position().unwrap();
    assert_eq!(written(&out), "\x1b[?6n\x1b[c");
    program.request_cursor_position().unwrap();
    assert_eq!(written(&out), "\x1b[?6n\x1b[c\x1b[6n");
}

impl<'a> Program<std::io::PipeReader, TestOut<'a>> {
    /// Build a program over `buf` and a null input, with a managed area of
    /// `size`. Bypasses [`new`](Program::new) so no fds are needed: nothing
    /// here enters raw mode or measures a window.
    fn for_test(buf: &'a RefCell<Vec<u8>>, size: (u16, u16)) -> Self {
        Self::for_test_with_input(buf, size, null_input())
    }

    /// Like [`for_test`](Self::for_test) but the event source reads from
    /// `input`, so a test can feed terminal replies through the normal
    /// input path.
    fn for_test_with_input(
        buf: &'a RefCell<Vec<u8>>,
        size: (u16, u16),
        input: std::io::PipeReader,
    ) -> Self {
        let env = crate::terminal::EnvList::from_process();
        let writer = TestOut(buf);
        let terminal = crate::terminal::Terminal::from_parts(null_input(), writer, env);
        let color_profile = crate::color::Profile::detect_from(terminal.env(), true);
        let optimizations = Optimizations::from_env(terminal.env());
        let mut screen = Screen::new(writer, size);
        screen.set_color_profile(color_profile);
        screen.set_optimizations(optimizations);
        let source = Arc::new(Mutex::new(crate::event::EventSource::new(input).unwrap()));
        let source_waker = source.lock().unwrap().waker();
        Self {
            terminal,
            screen,
            source,
            source_waker,
            state: state::State::default(),
            options: ProgramOptions::default(),
            origin: Position::ORIGIN,
        }
    }
}

#[test]
fn decoder_flags_delegate_without_changing_terminal_modes() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    program
        .event_source()
        .lock()
        .unwrap()
        .set_decoder_flags(DecoderFlags::CTRL_M);
    assert_eq!(program.decoder_flags(), DecoderFlags::CTRL_M);

    for flags in [
        DecoderFlags::CTRL_I | DecoderFlags::LF_IS_ENTER,
        DecoderFlags::empty(),
        DecoderFlags::all(),
    ] {
        program.set_decoder_flags(flags);
        assert_eq!(program.decoder_flags(), flags);
        assert_eq!(program.source.lock().unwrap().decoder_flags(), flags);
        assert!(program.state.chosen.is_empty());
        assert!(!program.backspace_mode());
        program.screen.flush().unwrap();
        assert!(buf.borrow().is_empty());
    }
}

#[test]
fn synchronized_output_setting_survives_capability_adoption() {
    use crate::ansi::mode::{Mode, ModeSetting};

    let mut caps = Capabilities::default();
    caps.record(&Event::ModeReport {
        mode: Mode::SYNCHRONIZED_OUTPUT,
        setting: ModeSetting::Reset,
    });

    for enabled in [false, true] {
        let buf = RefCell::new(Vec::new());
        let mut program = Program::for_test(&buf, (20, 1));
        program.options.prefer_synchronized_output = !enabled;
        program.set_synchronized_output(enabled);
        assert_eq!(program.screen().synchronized_output(), enabled);
        program.apply_defaults(&caps).unwrap();
        assert_eq!(program.screen().synchronized_output(), enabled);
        assert_eq!(program.options.prefer_synchronized_output, !enabled);
        program.screen_mut().flush().unwrap();
        assert!(buf.borrow().is_empty());
    }
}

#[test]
fn session_state_is_available_as_a_read_only_snapshot() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    let initial = program.state().clone();
    assert!(initial.cursor_visible());

    program.disable_mouse().unwrap();
    assert_eq!(program.state().mouse(), Some(None));
    assert_eq!(initial.mouse(), None);
    let _state: &super::State = program.state();
}

#[cfg(unix)]
#[test]
fn with_event_source_reuses_the_shared_queue() {
    use crate::terminal::{EnvList, Terminal};
    use crate::testutil::open_pty_pair;

    let Some((master, slave)) = open_pty_pair() else {
        return;
    };
    let source = Arc::new(Mutex::new(EventSource::new(&slave).unwrap()));
    let terminal = Terminal::new(&slave, &slave, EnvList::new());
    let options = ProgramOptions {
        legacy_keys: DecoderFlags::CTRL_M,
        ..ProgramOptions::new()
    };
    let mut program = Program::with_event_source(terminal, Arc::clone(&source), options).unwrap();
    assert!(crate::testutil::drain(&master).is_empty());
    assert!(source.lock().unwrap().decoder_flags().is_empty());

    program.unread_event(Event::PasteStart);
    program.init().unwrap();
    assert_eq!(program.decoder_flags(), DecoderFlags::CTRL_M);
    assert_eq!(source.lock().unwrap().try_read(), Some(Event::PasteStart),);
    program.finish().unwrap();
}

#[cfg(unix)]
#[test]
fn shared_source_paste_timeout_can_change_during_a_paste() {
    let buf = RefCell::new(Vec::new());
    let (reader, mut writer) = std::io::pipe().unwrap();
    let mut program = Program::for_test_with_input(&buf, (20, 1), reader);
    let source = program.event_source();
    source
        .lock()
        .unwrap()
        .set_paste_idle_timeout(Some(Duration::ZERO));
    assert!(!program.poll_event(Some(Duration::ZERO)).unwrap());
    writer.write_all(b"\x1b[200~hello\x1b[20").unwrap();
    assert_eq!(program.read_event().unwrap(), Event::PasteStart);
    assert_eq!(
        program.read_event().unwrap(),
        Event::PasteChunk(b"hello".to_vec()),
    );

    source.lock().unwrap().set_paste_idle_timeout(None);
    assert!(!program.poll_event(Some(Duration::ZERO)).unwrap());
    source
        .lock()
        .unwrap()
        .set_paste_idle_timeout(Some(Duration::from_secs(60)));
    assert!(!program.poll_event(Some(Duration::ZERO)).unwrap());
    source
        .lock()
        .unwrap()
        .set_paste_idle_timeout(Some(Duration::ZERO));
    assert_eq!(
        program.read_event().unwrap(),
        Event::PasteChunk(b"\x1b[20".to_vec()),
    );
    assert_eq!(
        program.read_event().unwrap(),
        Event::PasteEnd { complete: false }
    );

    writer.write_all(b"x").unwrap();
    assert!(matches!(
        program.read_event().unwrap(),
        Event::KeyPress(key) if key.code == crate::event::KeyCode::Char('x')
    ));
}

#[cfg(unix)]
#[test]
fn shared_source_preserves_a_partial_paste_marker_when_a_program_finishes() {
    let Some((mut keyboard, tty)) = crate::testutil::open_pty_pair() else {
        return;
    };
    let terminal = || crate::terminal::Terminal::new(&tty, &tty, crate::terminal::EnvList::new());
    let mut main = Program::new(terminal()).unwrap();
    main.init().unwrap();
    main.pause().unwrap();

    let mut dialog =
        Program::with_event_source(terminal(), main.event_source(), ProgramOptions::default())
            .unwrap();
    dialog.init().unwrap();
    keyboard.write_all(b"/\x1b[20").unwrap();
    assert!(matches!(
        dialog.read_event().unwrap(),
        Event::KeyPress(key) if key.code == crate::event::KeyCode::Char('/')
    ));
    dialog.finish().unwrap();
    main.resume().unwrap();
    keyboard.write_all(b"0~one\ntwo\x1b[201~").unwrap();

    let mut next = || {
        assert!(main.poll_event(Some(Duration::from_secs(1))).unwrap());
        main.try_read_event().unwrap().unwrap()
    };
    assert_eq!(next(), Event::PasteStart);
    assert_eq!(next(), Event::PasteChunk(b"one\ntwo".to_vec()));
    assert_eq!(next(), Event::PasteEnd { complete: true });
    main.finish().unwrap();
}

#[cfg(unix)]
#[test]
fn shared_source_restores_signal_resizes_for_a_new_program() {
    let Some((_keyboard, tty)) = crate::testutil::open_pty_pair() else {
        return;
    };
    let terminal = || crate::terminal::Terminal::new(&tty, &tty, crate::terminal::EnvList::new());
    let mut main = Program::new(terminal()).unwrap();
    main.init().unwrap();
    main.enable_in_band_resize().unwrap();
    assert!(!main.event_source().lock().unwrap().handle_resize());
    main.pause().unwrap();

    let mut dialog =
        Program::with_event_source(terminal(), main.event_source(), ProgramOptions::default())
            .unwrap();
    dialog.init().unwrap();
    assert!(dialog.event_source().lock().unwrap().handle_resize());
    dialog.finish().unwrap();
    main.resume().unwrap();
    assert!(!main.event_source().lock().unwrap().handle_resize());
    main.finish().unwrap();
}

#[cfg(unix)]
#[test]
fn shared_source_restores_signal_resizes_when_the_original_program_resumes() {
    let Some((_keyboard, tty)) = crate::testutil::open_pty_pair() else {
        return;
    };
    let terminal = || crate::terminal::Terminal::new(&tty, &tty, crate::terminal::EnvList::new());
    let mut main = Program::new(terminal()).unwrap();
    main.init().unwrap();
    assert!(main.event_source().lock().unwrap().handle_resize());
    main.pause().unwrap();

    let mut dialog =
        Program::with_event_source(terminal(), main.event_source(), ProgramOptions::default())
            .unwrap();
    dialog.init().unwrap();
    dialog.enable_in_band_resize().unwrap();
    assert!(!dialog.event_source().lock().unwrap().handle_resize());
    dialog.finish().unwrap();
    main.resume().unwrap();
    assert!(main.event_source().lock().unwrap().handle_resize());
    main.finish().unwrap();
}

#[cfg(unix)]
#[test]
fn runtime_decoder_flags_apply_only_to_future_decoding() {
    use crate::event::KeyCode;

    let buf = RefCell::new(Vec::new());
    let (reader, mut writer) = std::io::pipe().unwrap();
    let mut program = Program::for_test_with_input(&buf, (20, 1), reader);
    writer.write_all(b"\t\t").unwrap();
    assert!(program.poll_event(Some(Duration::from_secs(1))).unwrap());
    let tab = program.read_event().unwrap();
    assert!(matches!(&tab, Event::KeyPress(key) if key.code == KeyCode::Tab));
    program.unread_event(tab.clone());

    program.set_decoder_flags(DecoderFlags::CTRL_I);
    assert_eq!(program.try_read_event().unwrap(), Some(tab.clone()));
    assert_eq!(program.try_read_event().unwrap(), Some(tab.clone()));
    assert_eq!(program.try_read_event().unwrap(), None);

    writer.write_all(b"\t").unwrap();
    assert!(matches!(program.read_event().unwrap(), Event::KeyPress(key) if key.matches("ctrl+i")));

    program.set_decoder_flags(DecoderFlags::empty());
    writer.write_all(b"\t").unwrap();
    assert_eq!(program.read_event().unwrap(), tab);
    assert!(buf.borrow().is_empty());
}

#[test]
fn backspace_mode_setter_and_lifecycle() {
    use crate::ansi::mode::Mode;

    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    assert!(!program.backspace_mode());
    for enabled in [true, false] {
        buf.borrow_mut().clear();
        program.set_backspace_mode(enabled).unwrap();
        assert_eq!(program.backspace_mode(), enabled);
        assert_eq!(
            written(&buf),
            if enabled { "\x1b[?67h" } else { "\x1b[?67l" }
        );
        assert_eq!(program.state.backspace_mode, enabled);
        assert!(program.state.chosen.contains(&Mode::BACKARROW_KEY));

        buf.borrow_mut().clear();
        program.reset().unwrap();
        program.screen.flush().unwrap();
        assert!(written(&buf).contains("\x1b[?67l"));
        assert!(!program.backspace_mode());
        assert_eq!(program.state.backspace_mode, enabled);

        buf.borrow_mut().clear();
        program.restore().unwrap();
        program.screen.flush().unwrap();
        assert!(written(&buf).contains(if enabled { "\x1b[?67h" } else { "\x1b[?67l" }));
        assert_eq!(program.backspace_mode(), enabled);
    }
}

#[test]
fn eaw_width_query_is_optional_and_erases_the_probe() {
    use crate::terminal::EnvList;

    for apple in [false, true] {
        for enabled in [false, true] {
            let buf = RefCell::new(Vec::new());
            let input = null_input();
            let terminal = Terminal::from_parts(
                &input,
                TestOut(&buf),
                EnvList::from_pairs([(
                    "TERM_PROGRAM",
                    if apple { "Apple_Terminal" } else { "xterm" },
                )]),
            );
            let mut program =
                Program::with_render(terminal, (20, 1), ProgramOptions::default()).unwrap();
            let mut probe = probe_without_queries(program.env());
            probe.eaw_width = enabled;
            let caps = probe
                .query_capabilities(program.screen_mut(), Terminator::PrimaryDa)
                .unwrap();
            program.screen_mut().flush().unwrap();

            let output = written(&buf);
            let marker = "\r\u{2026}\x1b[6n\r\x1b[2X";
            assert_eq!(output.matches(marker).count(), usize::from(enabled));
            assert!(!output.contains("\x1b7"));
            assert!(!output.contains("\x1b8"));
            assert_eq!(
                output,
                format!("{}\x1b[c", if enabled { marker } else { "" })
            );
            assert_eq!(caps.eaw_width(), None);
        }
    }
}

#[test]
fn caller_selects_eaw_width_only_with_room_for_the_cursor_advance() {
    for width in [1, 2, 3] {
        let buf = RefCell::new(Vec::new());
        let input = null_input();
        let terminal = Terminal::from_parts(&input, TestOut(&buf), crate::terminal::EnvList::new());
        let mut program =
            Program::with_render(terminal, (width, 1), ProgramOptions::default()).unwrap();
        let mut probe = Probe::new(program.env());
        probe.eaw_width = program.screen().size().width >= 3;
        probe
            .query_capabilities(program.screen_mut(), Terminator::PrimaryDa)
            .unwrap();
        program.screen_mut().flush().unwrap();
        assert_eq!(written(&buf).contains('\u{2026}'), width >= 3);
    }
}

#[test]
fn eaw_width_probe_repaints_erased_content_even_when_width_is_unchanged() {
    let buf = RefCell::new(Vec::new());
    let input = null_input();
    let terminal = Terminal::from_parts(&input, TestOut(&buf), crate::terminal::EnvList::new());
    let mut program = Program::with_render(terminal, (20, 3), ProgramOptions::default()).unwrap();
    let mut probe = Probe::new(program.env());
    probe.eaw_width = true;
    program
        .screen_mut()
        .set_str((0, 0), "hello", crate::style::Style::default());
    program.screen_mut().set_cursor_position((7, 1));
    program.screen_mut().render().unwrap();
    assert_eq!(program.screen().tracked_cursor(), Some(Position::new(7, 1)));
    probe
        .query_capabilities(program.screen_mut(), Terminator::PrimaryDa)
        .unwrap();
    assert_eq!(program.screen().tracked_cursor(), Some(Position::new(7, 1)));
    program.screen_mut().set_tracked_cursor((0, 1));
    program.screen_mut().invalidate();
    assert_eq!(program.screen().tracked_cursor(), Some(Position::new(0, 1)));
    program.screen_mut().flush().unwrap();
    buf.borrow_mut().clear();
    program.screen_mut().render().unwrap();
    assert!(written(&buf).contains("hello"));
    assert_eq!(program.screen().tracked_cursor(), Some(Position::new(7, 1)));
    buf.borrow_mut().clear();
    program.screen_mut().render().unwrap();
    assert!(
        buf.borrow().is_empty(),
        "the repaired frame remains current"
    );
}

#[cfg(unix)]
#[test]
fn eaw_width_replies_update_measurement_and_remain_visible_to_the_caller() {
    use crate::event::{Key, KeyCode, KeyModifiers};

    for (width, f3_mods) in [(1, KeyModifiers::SHIFT), (2, KeyModifiers::ALT)] {
        let buf = RefCell::new(Vec::new());
        let (input, mut replies) = std::io::pipe().unwrap();
        let terminal = Terminal::from_parts(&input, TestOut(&buf), crate::terminal::EnvList::new());
        let mut program =
            Program::with_render(terminal, (20, 1), ProgramOptions::default()).unwrap();
        let mut probe = Probe::new(program.env());
        probe.eaw_width = true;
        program.screen_mut().set_ambiguous_wide(width == 1);
        let mut caps = probe
            .query_capabilities(program.screen_mut(), Terminator::PrimaryDa)
            .unwrap();
        program.screen_mut().set_tracked_cursor((0, 0));
        program.screen_mut().invalidate();
        program.screen_mut().flush().unwrap();
        buf.borrow_mut().clear();
        write!(replies, "\x1b\x1b[1;{}R\x1b[?1;2c\x1b[1;9R", width + 1).unwrap();

        // The row-1 width reply also spells modified F3, so the key arrives
        // first. The record ignores it and keeps the report.
        for expected in [
            Event::KeyPress(Key::new(KeyCode::Escape, KeyModifiers::empty())),
            Event::KeyPress(Key::new(KeyCode::F(3), f3_mods)),
            Event::CursorPosition {
                position: Position::new(width, 0),
                page: 0,
            },
            Event::PrimaryDeviceAttributes(vec![Some(1), Some(2)]),
            Event::KeyPress(Key::new(KeyCode::F(3), KeyModifiers::SUPER)),
            Event::CursorPosition {
                position: Position::new(8, 0),
                page: 0,
            },
        ] {
            let event = program.read_event().unwrap();
            assert_eq!(event, expected);
            caps.record(&event);
        }
        assert_eq!(caps.eaw_width(), Some(width as u8));
        assert_eq!(program.screen().str_width("\u{2026}"), 3 - width);
        program.apply_defaults(&caps).unwrap();
        assert_eq!(program.screen().str_width("\u{2026}"), width);
        assert!(buf.borrow().is_empty());
    }
}

#[test]
fn query_capabilities_records_and_consumes_events_through_primary_da() {
    use crate::color::Color;
    use crate::event::{Key, KeyCode, KeyModifiers};

    /// Keep every event that the helper passes, beside the core record.
    struct Keep {
        core: Capabilities,
        events: Vec<Event>,
        first_event_delay: Duration,
    }

    impl Record for Keep {
        fn record(&mut self, event: &Event) {
            self.core.record(event);
            self.events.push(event.clone());
            if self.events.len() == 1 && !self.first_event_delay.is_zero() {
                std::thread::sleep(self.first_event_delay);
            }
        }
    }

    struct KeepProbe {
        core: Probe,
        first_event_delay: Duration,
    }

    impl probe::Probe for KeepProbe {
        type Capabilities = Keep;

        fn query_capabilities<W: Write>(
            &self,
            writer: &mut W,
            terminator: Terminator,
        ) -> io::Result<Keep> {
            Ok(Keep {
                core: self.core.query_capabilities(writer, terminator)?,
                events: Vec::new(),
                first_event_delay: self.first_event_delay,
            })
        }
    }

    let key = |c| Event::KeyPress(Key::new(KeyCode::Char(c), KeyModifiers::empty()));
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    let mut core = probe_without_queries(program.env());
    core.background_color = true;
    let mut probe = KeepProbe {
        core,
        first_event_delay: Duration::ZERO,
    };

    // Use decoded events so the fixture needs no native console input.
    let da = Event::PrimaryDeviceAttributes(vec![Some(62)]);
    let events = [
        key('a'),
        Event::BackgroundColor(Color::Rgb(255, 0, 0)),
        key('b'),
        da.clone(),
    ];
    program.unread_event(key('z'));
    for event in events.iter().rev() {
        program.unread_event(event.clone());
    }
    let caps = program
        .query_capabilities(&probe, Duration::from_secs(5))
        .unwrap();

    assert_eq!(written(&buf), "\x1b]11;?\x07\x1b[c");
    assert_eq!(caps.core.background_color(), Some(Color::Rgb(255, 0, 0)));
    assert_eq!(caps.events, events);
    assert_eq!(program.try_read_event().unwrap(), Some(key('z')));
    assert_eq!(program.try_read_event().unwrap(), None);

    // Recording the first reply uses up the deadline. DA1 stays queued.
    let timeout = Duration::from_millis(250);
    probe.first_event_delay = timeout;
    let background = Event::BackgroundColor(Color::Rgb(0, 0, 255));
    program.unread_event(da.clone());
    program.unread_event(background.clone());
    let caps = program.query_capabilities(&probe, timeout).unwrap();
    assert_eq!(caps.core.background_color(), Some(Color::Rgb(0, 0, 255)));
    assert_eq!(caps.core.primary_device_attributes(), None);
    assert_eq!(caps.events, [background]);
    assert_eq!(program.try_read_event().unwrap(), Some(da));
}

#[cfg(unix)]
#[test]
fn query_capabilities_waits_for_terminal_replies() {
    use crate::color::Color;

    let buf = RefCell::new(Vec::new());
    let (reader, mut writer) = std::io::pipe().unwrap();
    let mut program = Program::for_test_with_input(&buf, (20, 1), reader);
    let mut probe = probe_without_queries(program.env());
    probe.background_color = true;

    assert_eq!(program.try_read_event().unwrap(), None);
    let caps = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(20));
            writer.write_all(b"\x1b[?62c").unwrap();
        });
        program.query_capabilities(&probe, Duration::from_secs(5))
    });
    assert_eq!(
        caps.unwrap().primary_device_attributes(),
        Some(&[Some(62)][..])
    );

    // Keep the pipe open without DA1 so the helper must wait after the reply.
    writer.write_all(b"\x1b]11;rgb:00/00/ff\x07").unwrap();
    let timeout = Duration::from_millis(250);
    let start = Instant::now();
    let caps = program.query_capabilities(&probe, timeout).unwrap();
    assert!(start.elapsed() >= timeout);
    assert_eq!(caps.background_color(), Some(Color::Rgb(0, 0, 255)));
    assert_eq!(caps.primary_device_attributes(), None);
}

#[test]
fn invalid_or_missing_eaw_replies_do_not_capture_later_cursor_reports() {
    for width in [None, Some(0), Some(3)] {
        let buf = RefCell::new(Vec::new());
        let input = null_input();
        let terminal = Terminal::from_parts(&input, TestOut(&buf), crate::terminal::EnvList::new());
        let mut program =
            Program::with_render(terminal, (20, 1), ProgramOptions::default()).unwrap();
        let mut probe = Probe::new(program.env());
        probe.eaw_width = true;
        program.screen_mut().set_ambiguous_wide(true);
        let mut caps = probe
            .query_capabilities(program.screen_mut(), Terminator::PrimaryDa)
            .unwrap();
        if let Some(width) = width {
            caps.record(&Event::CursorPosition {
                position: Position::new(width, 0),
                page: 0,
            });
        }
        let da = Event::PrimaryDeviceAttributes(vec![]);
        caps.record(&da);
        caps.record(&da);
        caps.record(&Event::CursorPosition {
            position: Position::new(1, 5),
            page: 0,
        });
        program.apply_defaults(&caps).unwrap();
        assert_eq!(caps.eaw_width(), None);
        assert!(program.screen().eaw_wide());
    }
}

#[test]
fn explicit_termcap_names_replace_automatic_queries() {
    let env = crate::terminal::EnvList::from_pairs([("TERM", "xterm-256color")]);
    let mut probe = probe_without_queries(&env);
    probe.termcap = Some(vec!["Co".into()]);
    let mut output = Vec::new();
    probe
        .query_capabilities(&mut output, Terminator::PrimaryDa)
        .unwrap();
    assert_eq!(output, b"\x1bP+q436F\x1b\\\x1b[c");
}

#[cfg(all(unix, not(target_os = "l4re")))]
#[test]
fn init_sends_neither_capability_queries_nor_preferred_modes() {
    use crate::terminal::{EnvList, Terminal};
    use crate::testutil::{drain, open_pty_pair};

    let Some((master, slave)) = open_pty_pair() else {
        return;
    };
    let terminal = Terminal::new(&slave, &slave, EnvList::new());
    let mut program = Program::with_options(
        terminal,
        ProgramOptions {
            legacy_keys: DecoderFlags::CTRL_BACKSPACE,
            ..ProgramOptions::default()
        },
    )
    .unwrap();
    program.init().unwrap();
    assert!(!program.backspace_mode());
    let output = drain(&master);
    let output = String::from_utf8_lossy(&output);
    for query in [
        "\u{2026}",
        "\x1b[?67",
        "\x1b]10;?",
        "\x1b]11;?",
        "\x1b]12;?",
        "\x1b]4;",
        "\x1b]7501;",
        "\x1b[?2027h",
        "\x1b[?2048h",
        "\x1b[?2026h",
    ] {
        assert!(!output.contains(query));
    }
    assert!(!program.screen().grapheme_clusters());
    assert!(!program.state.in_band_resize);
    assert!(!program.screen().synchronized_output());
    program.finish().unwrap();
}

#[cfg(all(unix, not(target_os = "l4re")))]
#[test]
fn new_program_options_leave_optional_modes_disabled() {
    use crate::terminal::{EnvList, Terminal};
    use crate::testutil::{drain, open_pty_pair};

    let Some((master, slave)) = open_pty_pair() else {
        return;
    };
    let terminal = Terminal::new(&slave, &slave, EnvList::new());
    let mut program = Program::with_options(terminal, ProgramOptions::new()).unwrap();
    program.init().unwrap();
    let output = String::from_utf8(drain(&master)).unwrap();
    assert!(!output.contains("\x1b[?2004h"), "{output:?}");
    assert!(!output.contains("\x1b[?1000h"), "{output:?}");
    assert!(program.source.lock().unwrap().decoder_flags().is_empty());
    program.finish().unwrap();
}

#[test]
fn color_queries_are_optional() {
    use crate::terminal::{EnvList, Terminal};

    for apple in [false, true] {
        for mask in 0..8 {
            for (indices, palette_query) in [
                (vec![], ""),
                (vec![255, 0, 15, 15], "\x1b]4;255;?;0;?;15;?;15;?\x07"),
            ] {
                let buf = RefCell::new(Vec::new());
                let input = null_input();
                let terminal = Terminal::from_parts(
                    &input,
                    TestOut(&buf),
                    EnvList::from_pairs([(
                        "TERM_PROGRAM",
                        if apple { "Apple_Terminal" } else { "xterm" },
                    )]),
                );
                let mut program =
                    Program::with_render(terminal, (20, 1), ProgramOptions::default()).unwrap();
                let mut probe = probe_without_queries(program.env());
                probe.foreground_color = mask & 1 != 0;
                probe.background_color = mask & 2 != 0;
                probe.cursor_color = mask & 4 != 0;
                probe.palette_colors = indices;
                probe
                    .query_capabilities(program.screen_mut(), Terminator::PrimaryDa)
                    .unwrap();
                program.screen_mut().flush().unwrap();
                let output = written(&buf);
                let mut expected = String::new();
                for (enabled, query) in [
                    (mask & 1 != 0, "\x1b]10;?\x07"),
                    (mask & 2 != 0, "\x1b]11;?\x07"),
                    (mask & 4 != 0, "\x1b]12;?\x07"),
                ] {
                    assert_eq!(output.matches(query).count(), usize::from(enabled));
                    if enabled {
                        expected.push_str(query);
                    }
                }
                assert_eq!(output, format!("{expected}{palette_query}\x1b[c"));
            }
        }
    }
}

#[test]
fn palette_color_requests_send_batches_and_flush() {
    let out = RefCell::new(Vec::new());
    let mut program = Program::for_test(&out, (20, 1));
    program.screen_mut().write_all(b"pending").unwrap();
    program.request_palette_colors(&[]).unwrap();
    assert!(out.borrow().is_empty());

    program
        .request_palette_colors(&[0, 1, 2, 3, 4, 5, 6, 7, 255])
        .unwrap();
    assert_eq!(
        written(&out),
        "pending\x1b]4;0;?;1;?;2;?;3;?;4;?;5;?;6;?;7;?\x07\x1b]4;255;?\x07"
    );
}

#[test]
fn palette_cleanup_resets_only_owned_entries() {
    use crate::color::Color;

    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    program.set_palette_color(255, Color::Rgb(1, 2, 3)).unwrap();
    buf.borrow_mut().clear();
    program.reset().unwrap();
    program.screen.flush().unwrap();
    let output = written(&buf);
    assert!(output.contains("\x1b]104;255\x07"), "{output:?}");
    assert!(!output.contains("\x1b]104\x07"), "{output:?}");

    buf.borrow_mut().clear();
    program.restore().unwrap();
    program.screen.flush().unwrap();
    assert!(written(&buf).contains("\x1b]4;255;rgb:0101/0202/0303\x07"));

    buf.borrow_mut().clear();
    program.reset_palette_colors().unwrap();
    assert_eq!(written(&buf), "\x1b]104\x07");
    buf.borrow_mut().clear();
    program.reset().unwrap();
    program.restore().unwrap();
    program.screen.flush().unwrap();
    assert!(!written(&buf).contains("\x1b]104"));
    assert!(!written(&buf).contains("\x1b]4;"));
}

#[test]
fn palette_batch_uses_one_sequence_and_tracks_each_entry() {
    use crate::color::Color;

    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    program
        .set_palette_colors(&[(1, Color::Rgb(1, 2, 3)), (200, Color::Rgb(4, 5, 6))])
        .unwrap();
    assert_eq!(
        written(&buf),
        "\x1b]4;1;rgb:0101/0202/0303;200;rgb:0404/0505/0606\x07"
    );

    buf.borrow_mut().clear();
    program.reset().unwrap();
    program.screen.flush().unwrap();
    let output = written(&buf);
    assert!(output.contains("\x1b]104;1\x07"), "{output:?}");
    assert!(output.contains("\x1b]104;200\x07"), "{output:?}");
}

#[cfg(all(unix, not(target_os = "l4re")))]
#[test]
fn palette_pause_resume_and_finish_preserve_unowned_entries() {
    use crate::color::Color;
    use crate::terminal::{EnvList, Terminal};
    use crate::testutil::{drain, open_pty_pair};

    let Some((master, slave)) = open_pty_pair() else {
        return;
    };
    let terminal = Terminal::new(&slave, &slave, EnvList::new());
    let mut program = Program::new(terminal).unwrap();
    program.init().unwrap();
    program.set_palette_color(0, Color::Rgb(1, 2, 3)).unwrap();
    drain(&master);
    program.pause().unwrap();
    let output = String::from_utf8(drain(&master)).unwrap();
    assert!(output.contains("\x1b]104;0\x07"), "{output:?}");
    assert!(!output.contains("\x1b]104\x07"), "{output:?}");
    program.resume().unwrap();
    let output = String::from_utf8(drain(&master)).unwrap();
    assert!(
        output.contains("\x1b]4;0;rgb:0101/0202/0303\x07"),
        "{output:?}"
    );
    program.finish().unwrap();
    let output = String::from_utf8(drain(&master)).unwrap();
    assert!(output.contains("\x1b]104;0\x07"), "{output:?}");
    assert!(!output.contains("\x1b]104\x07"), "{output:?}");
}

#[cfg(unix)]
#[test]
fn backspace_mode_reports_do_not_rewind_or_own_the_mode() {
    use crate::ansi::mode::{Mode, ModeSetting};
    use crate::event::KeyCode;

    let buf = RefCell::new(Vec::new());
    let (reader, mut writer) = std::io::pipe().unwrap();
    let mut program = Program::for_test_with_input(&buf, (20, 1), reader);
    let mut caps = Capabilities::default();
    let read_and_apply = |program: &mut Program<_, _>, caps: &mut Capabilities| {
        let event = program.read_event().unwrap();
        caps.record(&event);
        program.apply_defaults(caps).unwrap();
    };
    writer
        .write_all(b"\x1b[?67;1$y\x08\x1b[?67;2$y\x08")
        .unwrap();
    assert!(program.poll_event(Some(Duration::from_secs(1))).unwrap());
    let report = program.read_event().unwrap();
    assert!(
        !program.backspace_mode(),
        "a read alone leaves decoding as is"
    );
    caps.record(&report);
    assert_eq!(caps.mode(Mode::BACKARROW_KEY), Some(ModeSetting::Set));
    program.apply_defaults(&caps).unwrap();
    assert!(program.backspace_mode());
    assert!(
        matches!(program.read_event().unwrap(), Event::KeyPress(k) if k.code == KeyCode::Char('h')),
        "already queued keys keep their decoded values"
    );
    read_and_apply(&mut program, &mut caps);
    assert!(!program.backspace_mode());
    program.read_event().unwrap();

    writer.write_all(b"\x1b[?67;1$y").unwrap();
    read_and_apply(&mut program, &mut caps);
    assert!(program.backspace_mode());
    writer.write_all(b"\x08").unwrap();
    assert!(
        matches!(program.read_event().unwrap(), Event::KeyPress(k) if k.code == KeyCode::Backspace)
    );
    assert!(!program.state.chosen.contains(&Mode::BACKARROW_KEY));
    program.reset().unwrap();
    program.restore().unwrap();
    program.screen.flush().unwrap();
    assert!(!written(&buf).contains("\x1b[?67"));
    assert!(
        program.backspace_mode(),
        "discovery alone must not reset the mode"
    );

    program.set_backspace_mode(false).unwrap();
    writer.write_all(b"\x1b[?67;1$y").unwrap();
    read_and_apply(&mut program, &mut caps);
    assert_eq!(caps.mode(Mode::BACKARROW_KEY), Some(ModeSetting::Set));
    assert!(
        !program.backspace_mode(),
        "an explicit selection wins over the record"
    );
    assert!(
        !program.state.backspace_mode,
        "the explicit selection remains"
    );
    program.restore().unwrap();
    assert!(!program.backspace_mode());
}

#[test]
fn applying_backspace_mode_uses_only_recognized_backarrow_reports() {
    use crate::ansi::mode::{Mode, ModeSetting};

    for initial in [false, true] {
        for mode in [Mode::BACKARROW_KEY, Mode::Ansi(67), Mode::Dec(66)] {
            for setting in [
                ModeSetting::NotRecognized,
                ModeSetting::Set,
                ModeSetting::Reset,
                ModeSetting::PermanentlySet,
                ModeSetting::PermanentlyReset,
            ] {
                let buf = RefCell::new(Vec::new());
                let mut program = Program::for_test(&buf, (20, 1));
                program.source.lock().unwrap().set_backspace_mode(initial);
                let mut caps = Capabilities::default();
                caps.record(&Event::ModeReport { mode, setting });
                assert_eq!(program.backspace_mode(), initial);
                program.apply_defaults(&caps).unwrap();
                let expected = if mode == Mode::BACKARROW_KEY && setting.is_recognized() {
                    setting.is_set()
                } else {
                    initial
                };
                assert_eq!(program.backspace_mode(), expected);
                assert_eq!(caps.mode(mode), Some(setting));
                assert!(!program.state.chosen.contains(&Mode::BACKARROW_KEY));
                assert!(buf.borrow().is_empty());
            }
        }
    }
}

#[test]
fn reset_and_restore_round_trip_grapheme_clusters() {
    let buf = RefCell::new(Vec::new());
    {
        let mut program = Program::for_test(&buf, (20, 1));
        program.enable_grapheme_clusters().unwrap();
        assert!(program.screen().grapheme_clusters());

        // reset: state preserved, teardown writes RM
        program.reset().unwrap();
        assert!(program.screen().grapheme_clusters());

        // restore: re-emits SM
        program.restore().unwrap();
        program.screen_mut().flush().unwrap();
    }
    let out = written(&buf);
    // Enable SM, reset emits RM, restore emits SM again.
    assert!(out.matches("\x1b[?2027h").count() >= 2);
    assert!(out.contains("\x1b[?2027l"));
}

/// Resizing drops the tracked terminal contents, so it costs a full repaint.
/// `autoresize` runs on every resize report, including ones that leave the
/// cell grid alone, so the same size must not pay that cost.
///
/// `Screen::resize` itself repaints unconditionally: an explicit call means
/// the caller wants the area re-established. The skip lives here because only
/// this path is driven by reports the application never asked for.
#[cfg(all(unix, not(target_os = "l4re")))]
#[test]
fn autoresize_at_the_same_size_does_not_repaint() {
    use std::os::fd::AsRawFd;

    let Some((master, slave)) = crate::testutil::open_pty_pair() else {
        return;
    };
    // Drain the master without blocking: the slave's writes are what the
    // renderer emitted, and a same-size report must add nothing.
    assert_eq!(
        unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
        0,
        "set O_NONBLOCK on the pty master: {}",
        std::io::Error::last_os_error()
    );
    let drain = || {
        let mut out = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = unsafe { libc::read(master.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                out.extend_from_slice(&buf[..n as usize]);
                continue;
            }
            if n == 0 {
                break;
            }
            // Only "nothing buffered right now" ends the drain. A signal means
            // retry, and anything else is a real failure worth reporting
            // rather than reading as an empty frame.
            let err = std::io::Error::last_os_error();
            match err.kind() {
                std::io::ErrorKind::WouldBlock => break,
                std::io::ErrorKind::Interrupted => continue,
                _ => panic!("read from the pty master: {err}"),
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    let set_size = |rows: u16, cols: u16| {
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        assert_eq!(
            unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, &ws) },
            0,
            "TIOCSWINSZ on a fresh pty slave: {}",
            std::io::Error::last_os_error()
        );
    };
    set_size(24, 80);

    let term = crate::terminal::Terminal::new(&slave, &slave, crate::terminal::EnvList::new());
    let mut program = Program::new(term).expect("Program::new over a pty slave");
    program.screen_mut().set_fullscreen(true);
    program.autoresize().expect("initial autoresize");
    program
        .screen_mut()
        .set_str((0, 0), "hello", crate::style::Style::default());
    program.screen_mut().render().expect("first render");
    program.screen_mut().flush().expect("first flush");
    assert!(
        drain().contains("hello"),
        "the first frame must draw the tracked contents"
    );

    // A report that leaves the cell grid alone must not cost a repaint.
    program.autoresize().expect("same-size autoresize");
    program.screen_mut().render().expect("second render");
    program.screen_mut().flush().expect("second flush");
    assert_eq!(drain(), "", "a same-size report must not repaint");

    // A height change repaints, and the repaint re-establishes the contents
    // rather than merely emitting bytes.
    set_size(25, 80);
    program.autoresize().expect("taller autoresize");
    program.screen_mut().render().expect("third render");
    program.screen_mut().flush().expect("third flush");
    assert!(
        drain().contains("hello"),
        "a taller terminal must redraw the tracked contents"
    );

    // So does a width change: the gate must compare both dimensions.
    set_size(25, 100);
    program.autoresize().expect("wider autoresize");
    assert_eq!(program.screen().size(), crate::layout::Size::new(100, 25));
    program.screen_mut().render().expect("fourth render");
    program.screen_mut().flush().expect("fourth flush");
    assert!(
        drain().contains("hello"),
        "a wider terminal must redraw the tracked contents"
    );
}

#[test]
fn set_title_emits_osc_0() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (80, 24));
    program.set_title("hi").unwrap();
    assert_eq!(written(&buf), "\x1b]0;hi\x1b\\");
}

#[test]
fn set_window_title_emits_osc_2() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (80, 24));
    program.set_window_title("hi").unwrap();
    assert_eq!(written(&buf), "\x1b]2;hi\x1b\\");
}

#[test]
fn set_icon_title_emits_osc_1() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (80, 24));
    program.set_icon_title("hi").unwrap();
    assert_eq!(written(&buf), "\x1b]1;hi\x1b\\");
}

#[test]
fn reset_coalesces_equal_titles_into_single_osc_0() {
    let buf = RefCell::new(Vec::new());
    {
        let mut program = Program::for_test(&buf, (80, 24));
        program.set_title("App").unwrap();
        // Swap writers so only reset-side bytes land in reset_buf.
        buf.borrow_mut().clear();
        program.reset().unwrap();
        program.screen_mut().flush().unwrap();
    }
    let out = written(&buf);
    assert!(
        out.contains("\x1b]0;\x1b\\"),
        "missing OSC 0 reset: {out:?}"
    );
    assert!(
        !out.contains("\x1b]2;\x1b\\"),
        "unexpected OSC 2 reset: {out:?}"
    );
    assert!(
        !out.contains("\x1b]1;\x1b\\"),
        "unexpected OSC 1 reset: {out:?}"
    );
}

#[test]
fn reset_uses_separate_osc_for_differing_titles() {
    let buf = RefCell::new(Vec::new());
    {
        let mut program = Program::for_test(&buf, (80, 24));
        program.set_window_title("Win").unwrap();
        program.set_icon_title("Icon").unwrap();
        buf.borrow_mut().clear();
        program.reset().unwrap();
        program.screen_mut().flush().unwrap();
    }
    let out = written(&buf);
    assert!(
        out.contains("\x1b]2;\x1b\\"),
        "missing OSC 2 reset: {out:?}"
    );
    assert!(
        out.contains("\x1b]1;\x1b\\"),
        "missing OSC 1 reset: {out:?}"
    );
    assert!(
        !out.contains("\x1b]0;\x1b\\"),
        "unexpected OSC 0 reset: {out:?}"
    );
}

#[test]
fn restore_coalesces_equal_titles_into_single_osc_0() {
    let buf = RefCell::new(Vec::new());
    {
        let mut program = Program::for_test(&buf, (80, 24));
        program.set_title("App").unwrap();
        buf.borrow_mut().clear();
        program.restore().unwrap();
        program.screen_mut().flush().unwrap();
    }
    let out = written(&buf);
    assert!(
        out.contains("\x1b]0;App\x1b\\"),
        "missing OSC 0 restore: {out:?}"
    );
    assert!(
        !out.contains("\x1b]2;App"),
        "unexpected OSC 2 restore: {out:?}"
    );
    assert!(
        !out.contains("\x1b]1;App"),
        "unexpected OSC 1 restore: {out:?}"
    );
}

#[test]
fn empty_title_clears_state_and_is_not_restored() {
    let buf = RefCell::new(Vec::new());
    {
        let mut program = Program::for_test(&buf, (80, 24));
        program.set_title("App").unwrap();
        // An empty string clears the override (state -> None) while still
        // emitting the clearing OSC 0.
        program.set_title("").unwrap();
        buf.borrow_mut().clear();
        program.restore().unwrap();
        program.screen_mut().flush().unwrap();
    }
    let out = written(&buf);
    assert!(
        !out.contains("\x1b]0;"),
        "title should not be restored: {out:?}"
    );
    assert!(
        !out.contains("\x1b]1;"),
        "icon should not be restored: {out:?}"
    );
    assert!(
        !out.contains("\x1b]2;"),
        "window should not be restored: {out:?}"
    );
}

#[test]
fn set_progress_state_emits_osc_9_4() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (80, 24));
    program
        .set_progress_state(ProgressState::Normal(42))
        .unwrap();
    assert_eq!(written(&buf), "\x1b]9;4;1;42\x07");
}

#[test]
fn program_status_reports_flush_and_survive_reset_restore() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    for state in [
        ProgramStatusState::IDLE,
        ProgramStatusState::WORKING,
        ProgramStatusState::BLOCKED,
        ProgramStatusState::DONE,
        ProgramStatusState::ERROR,
    ] {
        let mut report = ProgramStatus::new(state);
        report.message = Some("Build");
        program.set_program_status(&report).unwrap();
        assert!(written(&buf).ends_with(":msg=QnVpbGQ=\x1b\\"));

        buf.borrow_mut().clear();
        program.reset().unwrap();
        program.restore().unwrap();
        program.teardown().unwrap();
        assert!(!written(&buf).contains("7501"));
    }
    program
        .set_program_status(&ProgramStatus::new(ProgramStatusState::CLEAR))
        .unwrap();
    assert!(written(&buf).ends_with("\x1b]7501;state=clear\x1b\\"));
}

#[test]
fn program_status_query_is_explicit_and_the_record_keeps_support() {
    let buf = RefCell::new(Vec::new());
    let input = null_input();
    let terminal = Terminal::from_parts(&input, TestOut(&buf), crate::terminal::EnvList::new());
    let mut program = Program::with_render(terminal, (20, 1), ProgramOptions::default()).unwrap();
    let mut probe = probe_without_queries(program.env());
    let mut caps = probe
        .query_capabilities(program.screen_mut(), Terminator::PrimaryDa)
        .unwrap();
    program.screen_mut().flush().unwrap();
    assert!(!written(&buf).contains("7501"));
    buf.borrow_mut().clear();
    program.request_program_status().unwrap();
    assert_eq!(written(&buf), "\x1b]7501;?\x1b\\");
    assert!(caps.program_status().is_none());
    buf.borrow_mut().clear();
    caps.record(&Event::ProgramStatus(ProgramStatusCapabilities {
        states: vec![],
        kinds: vec![],
    }));
    assert!(caps.program_status().is_some());
    program.apply_defaults(&caps).unwrap();
    assert!(buf.borrow().is_empty());
    probe.program_status = true;
    probe
        .query_capabilities(program.screen_mut(), Terminator::PrimaryDa)
        .unwrap();
    program.screen_mut().flush().unwrap();
    assert_eq!(written(&buf), "\x1b]7501;?\x1b\\\x1b[c");
}

#[test]
fn program_status_query_is_optional_and_keeps_reply_recording() {
    use crate::terminal::EnvList;

    for apple in [false, true] {
        for query in [false, true] {
            let buf = RefCell::new(Vec::new());
            let input = null_input();
            let terminal = Terminal::from_parts(
                &input,
                TestOut(&buf),
                EnvList::from_pairs([(
                    "TERM_PROGRAM",
                    if apple { "Apple_Terminal" } else { "xterm" },
                )]),
            );
            let mut program =
                Program::with_render(terminal, (20, 1), ProgramOptions::default()).unwrap();
            let mut probe = probe_without_queries(program.env());
            probe.program_status = query;
            let mut caps = Capabilities::default();
            for _ in 0..2 {
                caps = probe
                    .query_capabilities(program.screen_mut(), Terminator::PrimaryDa)
                    .unwrap();
                program.screen_mut().flush().unwrap();
                let output = written(&buf);
                assert_eq!(
                    output.matches("\x1b]7501;?\x1b\\").count(),
                    usize::from(query)
                );
                let suffix = if query {
                    "\x1b]7501;?\x1b\\\x1b[c"
                } else {
                    "\x1b[c"
                };
                assert_eq!(output, suffix);
                buf.borrow_mut().clear();
            }
            assert!(caps.program_status().is_none());
            caps.record(&Event::ProgramStatus(ProgramStatusCapabilities {
                states: vec![],
                kinds: vec![],
            }));
            assert!(caps.program_status().is_some());
            assert!(buf.borrow().is_empty());
        }
    }
}

#[test]
fn program_status_record_replaces_both_lists() {
    let mut caps = Capabilities::default();
    assert_eq!(caps.program_status(), None);

    for (states, kinds) in [
        (
            vec!["idle".to_owned(), "paused".to_owned()],
            vec!["confirm".to_owned()],
        ),
        (vec!["done".to_owned()], vec![]),
        (vec![], vec![]),
    ] {
        let event = Event::ProgramStatus(ProgramStatusCapabilities {
            states: states.clone(),
            kinds: kinds.clone(),
        });
        caps.record(&event);
        assert_eq!(
            caps.program_status(),
            Some(&ProgramStatusCapabilities { states, kinds })
        );
    }
}

fn with_resume_token<'a>(
    buf: &'a RefCell<Vec<u8>>,
    token: &str,
) -> Program<std::io::PipeReader, TestOut<'a>> {
    let mut program = Program::for_test(buf, (20, 1));
    let env =
        crate::terminal::EnvList::from_pairs([(crate::ansi::program_resume::TOKEN_ENV, token)]);
    program.terminal = crate::terminal::Terminal::from_parts(null_input(), TestOut(buf), env);
    program
}

#[test]
fn program_resume_without_a_token_writes_nothing() {
    let buf = RefCell::new(Vec::new());
    let mut program = with_resume_token(&buf, "");
    assert!(!program.supports_program_resume());
    program
        .set_program_resume(&ProgramResume::new(&["app", "a\nb"]))
        .unwrap();
    program.clear_program_resume().unwrap();
    assert!(buf.borrow().is_empty());
}

#[test]
fn program_resume_reports_flush_and_survive_pause_and_resume() {
    let token = "dummy-token-replace-me";
    let buf = RefCell::new(Vec::new());
    let mut program = with_resume_token(&buf, token);
    assert!(program.supports_program_resume());
    let prefix = format!("\x1b]7577;pid={}:time=", std::process::id());

    program
        .set_program_resume(&ProgramResume::new(&["app"]))
        .unwrap();
    let report = written(&buf);
    assert!(report.starts_with(&prefix), "{report:?}");
    assert!(report.contains(":argv=YXBw:mac="), "{report:?}");
    assert!(!report.contains(token));

    buf.borrow_mut().clear();
    program.reset().unwrap();
    program.restore().unwrap();
    program.teardown().unwrap();
    assert!(!written(&buf).contains("7577"));

    buf.borrow_mut().clear();
    program.clear_program_resume().unwrap();
    let clear = written(&buf);
    assert!(clear.starts_with(&prefix), "{clear:?}");
    assert!(clear.contains(":clear=1:mac="), "{clear:?}");
}

#[test]
fn unreportable_program_resume_clears_the_record() {
    let buf = RefCell::new(Vec::new());
    let mut program = with_resume_token(&buf, "dummy-token-replace-me");
    let err = program
        .set_program_resume(&ProgramResume::new(&["app", "a\nb"]))
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    let clear = written(&buf);
    assert!(clear.contains(":clear=1:mac="), "{clear:?}");
    assert!(!clear.contains("argv"));

    let buf = RefCell::new(Vec::new());
    let mut program = with_resume_token(&buf, "short");
    for result in [
        program.set_program_resume(&ProgramResume::new(&["app"])),
        program.clear_program_resume(),
    ] {
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
    assert!(buf.borrow().is_empty());
}

#[test]
fn invalid_program_status_emits_nothing() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    let mut report = ProgramStatus::new(ProgramStatusState::WORKING);
    report.id = Some("bad:id");
    assert_eq!(
        program.set_program_status(&report).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert!(buf.borrow().is_empty());
}

#[test]
fn program_status_sends_discovered_extension_names() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    let mut decoder = crate::event::decode::Decoder::new(DecoderFlags::empty());
    let events = decoder.parse(b"\x1b]7501;?:states=paused:kinds=confirm\x1b\\");
    let mut record = Capabilities::default();
    record.record(&events[0]);
    let caps = record.program_status().unwrap();
    let mut report = ProgramStatus::new(ProgramStatusState::new(&caps.states[0]));
    program.set_program_status(&report).unwrap();
    assert_eq!(written(&buf), "\x1b]7501;state=paused\x1b\\");

    buf.borrow_mut().clear();
    report.state = ProgramStatusState::BLOCKED;
    report.kind = Some(ProgramStatusKind::new(&caps.kinds[0]));
    program.set_program_status(&report).unwrap();
    assert_eq!(written(&buf), "\x1b]7501;state=blocked:kind=confirm\x1b\\");

    buf.borrow_mut().clear();
    report.kind = Some(ProgramStatusKind::new("bad:kind"));
    assert_eq!(
        program.set_program_status(&report).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert!(buf.borrow().is_empty());
}

#[test]
fn program_status_propagates_output_and_flush_errors() {
    #[derive(Clone, Copy)]
    struct FailingOutput {
        fail_write: bool,
    }

    impl Write for FailingOutput {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.fail_write {
                Err(io::ErrorKind::BrokenPipe.into())
            } else {
                Ok(bytes.len())
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }

    for fail_write in [false, true] {
        for query in [false, true] {
            let input = null_input();
            let terminal = Terminal::from_parts(
                &input,
                FailingOutput { fail_write },
                crate::terminal::EnvList::new(),
            );
            let mut program =
                Program::with_render(terminal, (20, 1), ProgramOptions::default()).unwrap();
            let result = if query {
                program.request_program_status()
            } else {
                program.set_program_status(&ProgramStatus::new(ProgramStatusState::WORKING))
            };
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        }
    }
}

#[cfg(unix)]
#[test]
fn program_status_replies_from_a_synchronous_read_fill_the_record() {
    let (reader, mut writer) = std::io::pipe().unwrap();
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test_with_input(&buf, (20, 1), reader);
    let mut caps = Capabilities::default();
    writer.write_all(b"\x1b]7501;?\x1b\\").unwrap();
    let event = program.read_event().unwrap();
    assert_eq!(
        event,
        Event::ProgramStatus(ProgramStatusCapabilities {
            states: ["idle", "working", "done", "blocked", "error"]
                .map(String::from)
                .to_vec(),
            kinds: ["permission", "question", "auth"]
                .map(String::from)
                .to_vec(),
        })
    );
    caps.record(&event);
    let status = caps.program_status().unwrap();
    assert_eq!(
        status.states,
        ["idle", "working", "done", "blocked", "error"]
    );
    assert_eq!(status.kinds, ["permission", "question", "auth"]);

    writer
        .write_all(b"\x1b]7501;?:states=done,paused:kinds=\x07")
        .unwrap();
    caps.record(&program.read_event().unwrap());
    let status = caps.program_status().unwrap();
    assert_eq!(status.states, ["done", "paused"]);
    assert!(status.kinds.is_empty());
}

#[test]
fn set_progress_state_clamps_and_maps_each_state() {
    for (state, want) in [
        (ProgressState::Normal(0), "\x1b]9;4;1;0\x07"),
        (ProgressState::Normal(200), "\x1b]9;4;1;100\x07"),
        (ProgressState::Error(7), "\x1b]9;4;2;7\x07"),
        (ProgressState::Warning(99), "\x1b]9;4;4;99\x07"),
        (ProgressState::Indeterminate, "\x1b]9;4;3\x07"),
    ] {
        let buf = RefCell::new(Vec::new());
        let mut program = Program::for_test(&buf, (80, 24));
        program.set_progress_state(state).unwrap();
        assert_eq!(written(&buf), want, "wrong bytes for {state:?}");
    }
}

#[test]
fn reset_progress_state_emits_removal() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (80, 24));
    program
        .set_progress_state(ProgressState::Indeterminate)
        .unwrap();
    program.reset_progress_state().unwrap();
    assert!(written(&buf).ends_with("\x1b]9;4;0\x07"));
}

#[test]
fn reset_removes_progress_and_restore_reports_it_again() {
    let buf = RefCell::new(Vec::new());
    {
        let mut program = Program::for_test(&buf, (80, 24));
        program
            .set_progress_state(ProgressState::Error(64))
            .unwrap();
        // Shell handoff: the progress report must come down...
        buf.borrow_mut().clear();
        program.reset().unwrap();
        program.screen_mut().flush().unwrap();
        let reset_out = written(&buf);
        assert!(
            reset_out.contains("\x1b]9;4;0\x07"),
            "progress not removed on reset: {reset_out:?}"
        );

        // ...and go back up on resume.
        buf.borrow_mut().clear();
        program.restore().unwrap();
        program.screen_mut().flush().unwrap();
    }
    let restore_out = written(&buf);
    assert!(
        restore_out.contains("\x1b]9;4;2;64\x07"),
        "progress not restored: {restore_out:?}"
    );
}

#[test]
fn untouched_progress_is_not_reset_or_restored() {
    let buf = RefCell::new(Vec::new());
    {
        let mut program = Program::for_test(&buf, (80, 24));
        program.reset().unwrap();
        program.restore().unwrap();
        program.screen_mut().flush().unwrap();
    }
    assert!(
        !written(&buf).contains("\x1b]9;4"),
        "unexpected progress sequence: {:?}",
        written(&buf)
    );
}

#[test]
fn empty_window_title_clears_only_window_state() {
    let buf = RefCell::new(Vec::new());
    {
        let mut program = Program::for_test(&buf, (80, 24));
        program.set_window_title("Win").unwrap();
        program.set_icon_title("Icon").unwrap();
        // Clearing only the window title leaves the icon name intact.
        program.set_window_title("").unwrap();
        buf.borrow_mut().clear();
        program.restore().unwrap();
        program.screen_mut().flush().unwrap();
    }
    let out = written(&buf);
    assert!(
        out.contains("\x1b]1;Icon\x1b\\"),
        "icon should be restored: {out:?}"
    );
    assert!(
        !out.contains("\x1b]2;"),
        "window should not be restored: {out:?}"
    );
    assert!(!out.contains("\x1b]0;"), "no OSC 0 expected: {out:?}");
}

#[test]
fn reset_lnm_emits_ansi_mode_20_reset() {
    let buf = RefCell::new(Vec::new());
    {
        let mut program = Program::for_test(&buf, (20, 1));
        program.reset_lnm().unwrap();
    }
    // ANSI mode, so no `?` private marker: a DEC-private `\x1b[?20l` is a
    // different mode entirely.
    assert_eq!(written(&buf), "\x1b[20l");
}

#[test]
fn reset_tab_stops_uses_terminal_env_with_tabs_enabled_or_disabled() {
    let portable = "\r\x1b[3g\x1b[8C\x1bH\x1b[8C\x1bH\r";
    for (term, expected) in [
        ("xterm-kitty", "\x1b[?5W"),
        ("tmux-256color", portable),
        ("screen-256color", portable),
    ] {
        for tabs in [false, true] {
            let buf = RefCell::new(Vec::new());
            let input = null_input();
            let terminal = Terminal::from_parts(
                &input,
                TestOut(&buf),
                crate::terminal::EnvList::from_pairs([("TERM", term), ("KITTY_WINDOW_ID", "1")]),
            );
            let mut program =
                Program::with_render(terminal, (20, 1), ProgramOptions::default()).unwrap();
            program
                .screen_mut()
                .set_optimizations(Optimizations::from_term(term).with_tabs(tabs));
            program.reset_tab_stops().unwrap();
            assert_eq!(written(&buf), expected, "TERM={term}, tabs={tabs}");
        }
    }
}

#[test]
fn reset_moves_cursor_to_last_row_inline() {
    let buf = RefCell::new(Vec::new());
    {
        let mut program = Program::for_test(&buf, (20, 5));
        program
            .screen_mut()
            .set_str((0, 0), "hi", crate::style::Style::default());
        program.screen_mut().render().unwrap();
        program
            .screen_mut()
            .move_cursor_to(Position::ORIGIN)
            .unwrap();
        buf.borrow_mut().clear();
        program.reset().unwrap();
        program.screen_mut().flush().unwrap();
    }
    let out = written(&buf);
    // The explicit move leaves the cursor at row 0. reset must walk down
    // to row 4 (last of 5-row inline surface). In inline / relative
    // mode the planner emits CUD 4 (or 4× LF when cheaper).
    assert!(
        out.contains("\x1b[4B") || out.matches('\n').count() >= 4,
        "expected reset to walk cursor down 4 rows, got {out:?}"
    );
}

#[test]
fn reset_moves_cursor_to_last_row_alt_screen() {
    let buf = RefCell::new(Vec::new());
    {
        let mut program = Program::for_test(&buf, (20, 5));
        program.set_alt_screen(true).unwrap();
        program
            .screen_mut()
            .set_str((0, 0), "hi", crate::style::Style::default());
        program.screen_mut().render().unwrap();
        program.reset().unwrap();
        program.screen_mut().flush().unwrap();
    }
    let out = written(&buf);
    let leave = out.find("\x1b[?1049l").expect("alt-program leave");
    let head = &out[..leave];
    // Alt-program: emit the move before leaving so terminals that
    // don't honor DECRST 1049's saved-cursor restore still land at
    // a sensible row. Terminals that do honor it will undo our move.
    assert!(
        head.contains("\x1b[5;1H")
            || head.contains("\x1b[5H")
            || head.contains("\x1b[4B")
            || head.matches('\n').count() >= 4,
        "expected cursor move to last row before alt-program leave, head={head:?}"
    );
}

#[test]
fn reset_uses_front_buf_height_not_live_height_after_resize() {
    // Simulate the user's bug: small render, terminal grows, quit.
    // The cursor must land on the bottom of the *rendered* surface
    // (5 rows), not the new live height (50 rows), so a terminal
    // that loses the alt-program saved cursor across a resize doesn't
    // pull the post-quit cursor far below where the user started.
    let buf = RefCell::new(Vec::new());
    {
        let mut program = Program::for_test(&buf, (20, 5));
        program.set_alt_screen(true).unwrap();
        program
            .screen_mut()
            .set_str((0, 0), "hi", crate::style::Style::default());
        program.screen_mut().render().unwrap();
        // Grow the program. front_buf still reflects the 5-row render.
        program.screen_mut().resize((20, 50));
        program.reset().unwrap();
        program.screen_mut().flush().unwrap();
    }
    let out = written(&buf);
    let leave = out.find("\x1b[?1049l").expect("alt-program leave");
    let head = &out[..leave];
    // Must not target row 50.
    assert!(
        !head.contains("\x1b[50;1H") && !head.contains("\x1b[50H"),
        "reset targeted live height instead of front-buf height: head={head:?}"
    );
}

// --- kitty keyboard setter ---

#[test]
fn set_kitty_keyboard_flags_always_emits_set() {
    use crate::ansi::kitty::KittyKeyboardFlags;
    let buf = RefCell::new(Vec::new());
    {
        let mut program = Program::for_test(&buf, (20, 1));
        program
            .set_kitty_keyboard(Some(KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES))
            .unwrap();
        // Always emits, even when the tracked flags are unchanged.
        program
            .set_kitty_keyboard(Some(KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES))
            .unwrap();
        program
            .set_kitty_keyboard(Some(KittyKeyboardFlags::empty()))
            .unwrap();
        program.screen_mut().flush().unwrap();
    }
    let out = written(&buf);
    let bits = KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES.bits();
    assert_eq!(out.matches(&format!("\x1b[={bits};1u")).count(), 2);
    assert!(out.contains("\x1b[=0;1u"));
}

#[test]
fn kitty_keyboard_reapplies_on_alt_screen_toggle() {
    use crate::ansi::kitty::KittyKeyboardFlags;
    let buf = RefCell::new(Vec::new());
    {
        let mut program = Program::for_test(&buf, (20, 1));
        program
            .set_kitty_keyboard(Some(KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES))
            .unwrap();
        program.set_alt_screen(true).unwrap();
        program.set_alt_screen(false).unwrap();
        program.screen_mut().flush().unwrap();
    }
    let out = written(&buf);
    let bits = KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES.bits();
    // Initial set + alt-enter re-apply + alt-leave re-apply = 3 emissions.
    assert_eq!(out.matches(&format!("\x1b[={bits};1u")).count(), 3);
}

#[test]
fn leaving_alt_screen_clears_its_keyboard_flags_before_main_selection_changes() {
    use crate::ansi::kitty::KittyKeyboardFlags;

    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    program
        .set_kitty_keyboard(Some(KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES))
        .unwrap();
    program.enter_alt_screen().unwrap();
    buf.borrow_mut().clear();
    program.exit_alt_screen().unwrap();
    program.set_kitty_keyboard(None).unwrap();
    program.reset().unwrap();
    program.screen_mut().flush().unwrap();
    let out = written(&buf);
    let leave = out.find("\x1b[?1049l").unwrap();
    assert!(
        out[..leave].contains("\x1b[=0;1u"),
        "the departing buffer retains its flags: {out:?}"
    );
    assert_eq!(
        program.state().kitty_keyboard(),
        Some(KittyKeyboardFlags::empty())
    );
}

#[test]
fn restore_selects_explicit_main_buffer_before_its_keyboard_flags() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    program.exit_alt_screen().unwrap();
    program.set_kitty_keyboard(None).unwrap();
    program.reset().unwrap();
    program.screen_mut().flush().unwrap();
    buf.borrow_mut().clear();
    program.restore().unwrap();
    program.screen_mut().flush().unwrap();
    assert_eq!(written(&buf), "\x1b[?1049l\x1b[=0;1u");
    assert_eq!(
        program.state().mode(mode::Mode::ALT_SCREEN_SAVE_CURSOR),
        Some(false)
    );
}

#[test]
fn reset_clears_kitty_keyboard_on_both_buffers_when_alt_active() {
    use crate::ansi::kitty::KittyKeyboardFlags;
    for selected in [
        KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES,
        KittyKeyboardFlags::empty(),
    ] {
        let buf = RefCell::new(Vec::new());
        let mut program = Program::for_test(&buf, (20, 1));
        program
            .set_kitty_keyboard(Some(KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES))
            .unwrap();
        program.set_alt_screen(true).unwrap();
        program.set_kitty_keyboard(Some(selected)).unwrap();
        // Clear the buffer so only reset-side bytes remain.
        program.screen_mut().flush().unwrap();
        buf.borrow_mut().clear();
        program.reset().unwrap();
        // State preserved across reset for restore to use.
        assert_eq!(program.state.kitty_keyboard, selected);
        program.screen_mut().flush().unwrap();
        let out = written(&buf);
        let leave = out.find("\x1b[?1049l").expect("alt-program leave");
        let head = &out[..leave];
        let tail = &out[leave..];
        // A clear targets the alt buffer before leaving, and another
        // clear targets the main buffer afterwards.
        assert!(
            head.contains("\x1b[=0;1u"),
            "alt clear missing: head={head:?}"
        );
        assert!(
            tail.contains("\x1b[=0;1u"),
            "main clear missing: tail={tail:?}"
        );
    }
}

#[test]
fn restore_reapplies_kitty_keyboard_on_both_buffers_when_alt_active() {
    use crate::ansi::kitty::KittyKeyboardFlags;
    for flags in [
        KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES,
        KittyKeyboardFlags::empty(),
    ] {
        let buf = RefCell::new(Vec::new());
        let mut program = Program::for_test(&buf, (20, 1));
        program.set_kitty_keyboard(Some(flags)).unwrap();
        program.set_alt_screen(true).unwrap();
        program.reset().unwrap();
        // Clear the buffer so only restore-side bytes remain.
        buf.borrow_mut().clear();
        program.restore().unwrap();
        program.screen_mut().flush().unwrap();
        let out = written(&buf);
        let bits = flags.bits();
        let enter = out.find("\x1b[?1049h").expect("alt-program enter");
        let head = &out[..enter];
        let tail = &out[enter..];
        // Set on main first (before the alt-program enter), then on alt
        // (after entering).
        assert!(
            head.contains(&format!("\x1b[={bits};1u")),
            "main set missing: head={head:?}"
        );
        assert!(
            tail.contains(&format!("\x1b[={bits};1u")),
            "alt set missing: tail={tail:?}"
        );
    }
}

#[test]
fn explicitly_disabled_modes_are_reasserted_on_restore() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    program.disable_mouse().unwrap();
    program.disable_bracketed_paste().unwrap();
    program.disable_focus_events().unwrap();
    program.disable_color_scheme_updates().unwrap();
    program.disable_visibility_reports().unwrap();
    program.disable_in_band_resize().unwrap();
    program.disable_grapheme_clusters().unwrap();
    program.show_cursor().unwrap();
    program
        .set_modify_other_keys(crate::event::ModifyOtherKeysMode::Disabled)
        .unwrap();
    program.reset().unwrap();
    program.screen_mut().flush().unwrap();
    buf.borrow_mut().clear();

    program.restore().unwrap();
    program.screen_mut().flush().unwrap();
    let out = written(&buf);
    for expected in [
        "\x1b[?2004l",
        "\x1b[?1004l",
        "\x1b[?2031l",
        "\x1b[?2033l",
        "\x1b[?2048l",
        "\x1b[?2027l",
        "\x1b[?25h",
        "\x1b[>4m",
        "\x1b[?9;1000;1002;1003;1006;1016l",
    ] {
        assert!(out.contains(expected), "missing {expected:?}: {out:?}");
    }
}

#[test]
fn origin_defaults_to_zero_and_maps_mouse() {
    let buf = RefCell::new(Vec::new());
    use crate::event::{KeyModifiers, Mouse, MouseButton};

    let program = Program::for_test(&buf, (10, 3));
    // No query has run, so the origin is the terminal top-left and mapping is
    // a pass-through.
    assert_eq!(program.origin(), Position::ORIGIN);
    let m = Mouse::new(5, 7, MouseButton::Left, KeyModifiers::empty());
    let mapped = program.mouse_to_origin(m);
    assert_eq!((mapped.x, mapped.y), (5, 7));
}

#[test]
fn origin_maps_mouse_relative_to_stored_origin() {
    let buf = RefCell::new(Vec::new());
    use crate::event::{KeyModifiers, Mouse, MouseButton};

    let mut program = Program::for_test(&buf, (10, 3));
    // Simulate a tracked inline origin three rows down.
    program.origin = Position::new(2, 3);
    let m = Mouse::new(6, 5, MouseButton::Left, KeyModifiers::empty());
    let mapped = program.mouse_to_origin(m);
    assert_eq!((mapped.x, mapped.y), (4, 2));
    // Clicks above/left of the origin saturate at zero.
    let above = Mouse::new(1, 1, MouseButton::Left, KeyModifiers::empty());
    let mapped = program.mouse_to_origin(above);
    assert_eq!((mapped.x, mapped.y), (0, 0));
}

#[test]
fn alt_screen_origin_is_zero() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));
    program.origin = Position::new(4, 9);
    program.screen_mut().set_fullscreen(true);
    // In the alternate program the managed area starts at the top-left,
    // regardless of any stored inline origin.
    assert_eq!(program.origin(), Position::ORIGIN);
    // Which every consumer of the origin has to agree on. Going fullscreen
    // does not clear the tracked value, so anything reading the raw field
    // instead would keep shifting mouse events by a dead inline anchor.
    let m = crate::event::Mouse::new(
        6,
        11,
        crate::event::MouseButton::Left,
        crate::event::KeyModifiers::empty(),
    );
    let mapped = program.mouse_to_origin(m);
    assert_eq!((mapped.x, mapped.y), (6, 11));
}

#[cfg(unix)]
#[test]
fn unread_events_preserve_wakes_in_poll_and_read() {
    for use_poll in [false, true] {
        let (reader, _writer) = std::io::pipe().unwrap();
        let buf = RefCell::new(Vec::new());
        let mut program = Program::for_test_with_input(&buf, (10, 3), reader);
        program.unread_event(Event::PasteStart);
        program.source.lock().unwrap().waker().wake().unwrap();
        let event = if use_poll {
            assert!(program.poll_event(Some(Duration::ZERO)).unwrap());
            program.try_read_event().unwrap().unwrap()
        } else {
            program.read_event().unwrap()
        };
        assert_eq!(event, Event::PasteStart);
        assert_eq!(
            program.read_event().unwrap_err().kind(),
            io::ErrorKind::Interrupted,
        );
        assert!(!program.poll_event(Some(Duration::ZERO)).unwrap());
    }
}

#[cfg(unix)]
#[test]
fn unread_event_interrupts_a_blocked_shared_reader() {
    use std::sync::mpsc;

    let (reader, mut writer) = std::io::pipe().unwrap();
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test_with_input(&buf, (10, 3), reader);
    let source = program.event_source();
    let (started, waiting) = mpsc::sync_channel(0);
    let (unread, finished) = mpsc::sync_channel(0);
    std::thread::scope(|scope| {
        let blocked = scope.spawn(|| {
            let mut source = source.lock().unwrap();
            started.send(()).unwrap();
            source.read()
        });
        // Release the reader when unread_event waits for input.
        let watchdog = scope.spawn(move || {
            let waited = finished.recv_timeout(Duration::from_secs(2)).is_err();
            if waited {
                writer.write_all(b"x").unwrap();
            }
            waited
        });
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        program.unread_event(Event::PasteStart);
        let _ = unread.send(());
        assert!(!watchdog.join().unwrap(), "unread_event waited for input");
        assert_eq!(
            blocked.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    });
    assert_eq!(program.read_event().unwrap(), Event::PasteStart);
}

#[cfg(all(unix, feature = "async"))]
#[test]
fn unread_events_wake_and_reach_the_async_stream() {
    use futures_core::Stream;
    use std::task::{Context, Poll, Wake, Waker};

    struct Notify(std::sync::mpsc::Sender<()>);
    impl Wake for Notify {
        fn wake(self: Arc<Self>) {
            let _ = self.0.send(());
        }
    }

    let (reader, _writer) = std::io::pipe().unwrap();
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test_with_input(&buf, (10, 3), reader);
    let mut stream = std::pin::pin!(program.event_stream());
    let (sent, received) = std::sync::mpsc::channel();
    let waker = Waker::from(Arc::new(Notify(sent)));
    let mut context = Context::from_waker(&waker);
    assert!(matches!(
        stream.as_mut().poll_next(&mut context),
        Poll::Pending
    ));

    program.unread_event(Event::PasteStart);
    received.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(matches!(
        stream.as_mut().poll_next(&mut context),
        Poll::Ready(Some(Ok(Event::PasteStart))),
    ));
}

#[cfg(unix)]
#[test]
fn mode_changes_keep_interrupting_retrying_and_competing_readers() {
    use std::sync::mpsc;

    for use_poll in [false, true] {
        for competing in [false, true] {
            let (input, mut output) = std::io::pipe().unwrap();
            let source = Arc::new(Mutex::new(EventSource::new(input).unwrap()));
            let waker = source.lock().unwrap().waker();
            let (started, waiting) = mpsc::sync_channel(0);
            let (acquired, finished) = mpsc::sync_channel(0);
            std::thread::scope(|scope| {
                let reader = scope.spawn(|| {
                    let mut source = source.lock().unwrap();
                    started.send(()).unwrap();
                    let mut results = Vec::new();
                    for _ in 0..2 {
                        let result = if use_poll {
                            source.poll(None).map(|ready| !ready)
                        } else {
                            source.read().map(|_| false).or_else(|error| {
                                if error.kind() == io::ErrorKind::Interrupted {
                                    Ok(true)
                                } else {
                                    Err(error)
                                }
                            })
                        };
                        results.push(result.unwrap());
                    }
                    results
                });
                waiting.recv_timeout(Duration::from_secs(2)).unwrap();
                let competitor = competing.then(|| {
                    scope.spawn(|| {
                        for _ in 0..2 {
                            if let Err(error) = source.lock().unwrap().read() {
                                assert_eq!(error.kind(), io::ErrorKind::Interrupted);
                            }
                        }
                    })
                });
                let transition = scope.spawn(|| {
                    let _source = lock_source_interrupting_readers(&source, &waker).unwrap();
                    acquired.send(()).unwrap();
                });
                let result = finished.recv_timeout(Duration::from_secs(2));
                // Release all readers even when the transition loses its only wake.
                output.write_all(b"xxxx").unwrap();
                let interrupted = reader.join().unwrap();
                if let Some(competitor) = competitor {
                    competitor.join().unwrap();
                }
                if result.is_err() {
                    finished.recv_timeout(Duration::from_secs(2)).unwrap();
                }
                transition.join().unwrap();
                assert!(
                    result.is_ok(),
                    "mode change blocked after a reader consumed its wake"
                );
                assert_eq!(interrupted, [true, true]);
            });
        }
    }
}

#[test]
fn clip_origin_keeps_area_on_screen() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));
    // A 3-row area in an 8-row terminal can start no lower than row 5.
    program.clip_origin(Position::new(2, 7), Some(8));
    assert_eq!(program.origin(), Position::new(2, 5));
    // Within bounds is left untouched.
    program.clip_origin(Position::new(2, 4), Some(8));
    assert_eq!(program.origin(), Position::new(2, 4));
    // An area at least as tall as the terminal pins to the top, and so does
    // an unknown terminal height.
    program.clip_origin(Position::new(0, 6), Some(3));
    assert_eq!(program.origin(), Position::ORIGIN);
    program.clip_origin(Position::new(1, 6), None);
    assert_eq!(program.origin(), Position::new(1, 0));
}

/// Enabling the mouse sets modes and nothing else; the origin is the caller's
/// to request.
#[test]
fn enabling_the_mouse_does_not_query_the_origin() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));
    program.enable_mouse(MouseTracking::empty()).unwrap();
    assert!(!written(&buf).contains("\x1b[6n"), "{:?}", written(&buf));
}

#[cfg(unix)]
#[test]
fn request_origin_moves_cursor_and_leaves_reply_to_caller() {
    let buf = RefCell::new(Vec::new());
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(b"x\x1b[7;3R").unwrap();
    let mut program = Program::for_test_with_input(&buf, (10, 3), reader);
    program.origin = Position::new(1, 1);
    program.screen_mut().move_cursor_to((5, 2)).unwrap();
    assert_eq!(program.screen().tracked_cursor(), Some(Position::new(5, 2)));
    buf.borrow_mut().clear();

    program.request_origin().unwrap();

    assert_eq!(program.screen().tracked_cursor(), Some(Position::ORIGIN));
    let out = written(&buf);
    assert!(out.ends_with("\x1b[6n"), "{out:?}");
    assert_ne!(out, "\x1b[6n", "the cursor must move before the request");
    assert_eq!(program.origin(), Position::new(1, 1));
    assert_eq!(
        program.read_event().unwrap(),
        Event::KeyPress("x".parse().unwrap()),
    );
    assert_eq!(
        program.read_event().unwrap(),
        Event::CursorPosition {
            position: Position::new(2, 6),
            page: 0,
        },
    );
    assert_eq!(program.origin(), Position::new(1, 1));
}

#[test]
fn request_origin_is_a_no_op_in_fullscreen() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));
    program.screen_mut().set_fullscreen(true);
    program.screen_mut().move_cursor_to((5, 2)).unwrap();
    buf.borrow_mut().clear();

    program.request_origin().unwrap();

    assert!(buf.borrow().is_empty());
    assert_eq!(program.screen().tracked_cursor(), Some(Position::new(5, 2)));
}

/// `ProgramOptions` is where an application says how it wants the ambiguous
/// legacy keys read, and the decoder behind the source is the only thing
/// that can act on it. Taking the options is what carries it there.
///
/// This drives a real pty because `init` enters raw mode and sizes
/// itself from the terminal, so there is no reaching it otherwise.
#[cfg(all(unix, not(target_os = "l4re")))]
#[test]
fn init_carries_the_legacy_key_choice_to_the_decoder() {
    use crate::event::DecoderFlags;

    // The master must outlive the slave, so bind it for the whole test.
    let Some((master, slave)) = crate::testutil::open_pty_pair() else {
        return;
    };
    let term = crate::terminal::Terminal::new(&slave, &slave, crate::terminal::EnvList::new());
    let options = ProgramOptions {
        legacy_keys: DecoderFlags::CTRL_M,
        bracketed_paste: false,
        ..ProgramOptions::default()
    };
    let unchanged = format!("{options:?}");
    let mut program =
        Program::with_options(term, options.clone()).expect("program over a pty slave");
    assert!(crate::testutil::drain(&master).is_empty());
    assert!(
        program.source.lock().unwrap().decoder_flags().is_empty(),
        "each byte reads as the named key until an application says otherwise"
    );

    program.init().expect("init over a pty slave");

    assert_eq!(
        program.source.lock().unwrap().decoder_flags(),
        DecoderFlags::CTRL_M
    );
    assert!(!String::from_utf8_lossy(&crate::testutil::drain(&master)).contains("\x1b[?2004h"));
    assert_eq!(format!("{options:?}"), unchanged);
    assert_eq!(format!("{:?}", program.options), unchanged);
    program.finish().expect("restore terminal");
}

#[cfg(all(unix, not(target_os = "l4re")))]
#[test]
fn init_applies_optional_color_profile() {
    let Some((_master, slave)) = crate::testutil::open_pty_pair() else {
        return;
    };
    for (profile, expected) in [
        (None, Profile::Disabled),
        (Some(Profile::TrueColor), Profile::TrueColor),
        (Some(Profile::Ansi256), Profile::Ansi256),
    ] {
        let env = crate::terminal::EnvList::from_pairs([("NO_COLOR", "1")]);
        let terminal = crate::terminal::Terminal::new(&slave, &slave, env);
        let mut program = Program::with_options(
            terminal,
            ProgramOptions {
                color_profile: profile,
                ..ProgramOptions::default()
            },
        )
        .expect("program over a pty");
        program.init().expect("init over a pty");
        assert_eq!(program.screen().color_profile(), expected);
        program.finish().expect("restore terminal");
    }
}

#[cfg(all(unix, not(target_os = "l4re")))]
#[test]
fn probe_termcap_selection_uses_detected_rather_than_forced_color() {
    let Some((_master, slave)) = crate::testutil::open_pty_pair() else {
        return;
    };
    for (colorterm, forced, expected_queries) in [
        ("", Profile::TrueColor, true),
        ("truecolor", Profile::Ansi256, false),
    ] {
        let env = crate::terminal::EnvList::from_pairs([
            ("TERM", "xterm-256color"),
            ("COLORTERM", colorterm),
        ]);
        let terminal = Terminal::new(&slave, &slave, env);
        let mut program = Program::with_options(
            terminal,
            ProgramOptions {
                color_profile: Some(forced),
                ..ProgramOptions::default()
            },
        )
        .unwrap();
        program.init().unwrap();
        assert_eq!(program.screen().color_profile(), forced);
        let mut output = Vec::new();
        Probe::new(program.env())
            .query_capabilities(&mut output, Terminator::Omit)
            .unwrap();
        let output = String::from_utf8(output).unwrap();
        for query in ["\x1bP+q524742\x1b\\", "\x1bP+q5463\x1b\\"] {
            assert_eq!(output.contains(query), expected_queries);
        }
        program.finish().unwrap();
    }
}

#[test]
fn color_profile_override_applies_to_redirected_output() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));
    program.apply_color_profile(Some(Profile::TrueColor), false);
    assert_eq!(program.screen().color_profile(), Profile::TrueColor);
    program.apply_color_profile(None, false);
    assert_eq!(program.screen().color_profile(), Profile::Disabled);
}

/// `init` must grant the line-discipline optimizations from the state the
/// terminal is in *after* `make_raw`, not the one it was in before. Raw mode
/// clears `OPOST`, so tabs and backspace reach the terminal untouched and `\n`
/// no longer carries a carriage return. This drives a real pty to prove raw
/// mode actually delivers that, rather than taking `cfmakeraw` on faith.
#[cfg(all(unix, not(target_os = "l4re")))]
#[test]
fn init_grants_tabs_and_bs_after_entering_raw_mode() {
    use std::os::fd::AsRawFd;

    // The master must outlive the slave, so bind it for the whole test.
    let Some((_master, slave)) = crate::testutil::open_pty_pair() else {
        return;
    };
    // Put the slave in cooked mode with tab expansion and ONLCR: the exact
    // opposite of what raw mode leaves behind. Everything past the pty probe
    // is a hard failure -- a silent return here would let the whole test pass
    // vacuously on a machine where ptys work fine.
    let mut cooked: libc::termios = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut cooked) },
        0,
        "tcgetattr on a fresh pty slave: {}",
        std::io::Error::last_os_error()
    );
    cooked.c_oflag |= libc::OPOST | libc::ONLCR;
    assert_eq!(
        unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &cooked) },
        0,
        "tcsetattr on a fresh pty slave: {}",
        std::io::Error::last_os_error()
    );

    let term = crate::terminal::Terminal::new(&slave, &slave, crate::terminal::EnvList::new());
    let mut program = Program::new(term).expect("Program::new over a pty slave");
    // Start from the opposite of what raw mode implies: TABS and BS off, so
    // only the init-time grant can explain their final values. ONLCR on, so
    // the same assertion proves init leaves an opt-in flag alone.
    let primed = Optimizations::modern()
        .with_tabs(false)
        .with_bs(false)
        .with_onlcr(true);
    program.screen_mut().set_optimizations(primed);
    program.init().expect("init over a pty slave");

    assert_tabs_and_bs_granted(program.screen().optimizations(), primed, "init");

    // Resume re-enters raw mode, so it must re-grant too. Undo the flags
    // first -- otherwise the assertion would still hold if `resume` did
    // nothing at all.
    program.pause().expect("pause");
    assert_eq!(
        unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &cooked) },
        0,
        "restoring cooked mode while paused: {}",
        std::io::Error::last_os_error()
    );
    program.screen_mut().set_optimizations(primed);
    program.resume().expect("resume");
    assert_tabs_and_bs_granted(program.screen().optimizations(), primed, "resume");
}

#[cfg(windows)]
#[test]
fn failed_raw_mode_entry_does_not_enable_vt_input() {
    let (reader, writer) = std::io::pipe().unwrap();
    for resume in [false, true] {
        let terminal = Terminal::new(&reader, &writer, crate::terminal::EnvList::new());
        let mut program =
            Program::with_render(terminal, (80, 24), ProgramOptions::default()).unwrap();
        let result = if resume {
            program.resume()
        } else {
            program.init()
        };
        assert!(result.is_err());
        assert!(!program.source.lock().unwrap().vt_input());
    }
}

/// Exactly what a raw-mode entry must leave behind: `TABS` and `BS` on, and
/// every other capability -- including the opt-in `ONLCR` -- exactly as the
/// caller left it. One equality pins the grant, the opt-in, and the baseline.
#[cfg(all(unix, not(target_os = "l4re")))]
fn assert_tabs_and_bs_granted(got: Optimizations, primed: Optimizations, phase: &str) {
    assert_eq!(
        got,
        primed.with_tabs(true).with_bs(true),
        "{phase} must grant TABS and BS and change nothing else"
    );
}

#[cfg(all(unix, not(target_os = "l4re")))]
mod lnm {
    use super::*;
    use crate::terminal::{EnvList, Terminal};
    use crate::testutil::{drain, open_pty_pair};

    fn init_bytes_over_pty(f: impl FnOnce(&mut Program<&std::fs::File, &std::fs::File>)) -> String {
        let (Some((_ma, input)), Some((mb, out))) = (open_pty_pair(), open_pty_pair()) else {
            return String::new();
        };
        let terminal = Terminal::new(&input, &out, EnvList::from_pairs([("TERM", "xterm")]));
        let mut program = Program::new(terminal).expect("program over two ptys");
        f(&mut program);
        String::from_utf8_lossy(&drain(&mb)).into_owned()
    }

    #[test]
    fn init_resets_lnm() {
        let out = init_bytes_over_pty(|program| {
            program.init().expect("init");
        });
        if out.is_empty() {
            return; // no usable pty here
        }
        assert!(out.contains("\x1b[20l"), "init must reset LNM: {out:?}");
    }

    #[test]
    fn resume_resets_lnm() {
        // A program run while we were paused can set LNM behind our back, so
        // re-entering raw mode has to impose it again rather than assume the
        // reset from init survived.
        let out = init_bytes_over_pty(|program| {
            program.init().expect("init");
            program.pause().expect("pause");
            program.resume().expect("resume");
        });
        if out.is_empty() {
            return; // no usable pty here
        }
        assert_eq!(
            out.matches("\x1b[20l").count(),
            2,
            "init and resume must each reset LNM: {out:?}"
        );
    }
}

/// `finish` consumes the program and there is no `Drop` impl, so if a teardown
/// write failure skipped the restore the terminal would stay raw for good. A
/// program piped into `head` hits exactly that: the reader goes away, the
/// final flush fails with `EPIPE`, and the user is left with a broken shell.
#[cfg(all(unix, not(target_os = "l4re")))]
mod teardown_failure {
    use super::*;
    use crate::terminal::{EnvList, Terminal};
    use crate::testutil::{open_pty_pair, opost, prime};
    use std::cell::Cell;
    use std::fs::File;
    use std::os::fd::{AsFd, BorrowedFd};

    /// A pty output half whose writes can be made to fail on demand, which is
    /// what a broken pipe or a hung-up terminal looks like to the renderer.
    /// `Screen` needs its output half to be `Copy`, hence the shared `Cell`
    /// rather than a plain `bool`.
    #[derive(Clone, Copy)]
    struct Breakable<'a> {
        tty: &'a File,
        broken: &'a Cell<bool>,
        fail_on_flush: bool,
    }

    impl io::Write for Breakable<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.broken.get() && !self.fail_on_flush {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
            (&*self.tty).write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.broken.get() {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
            (&*self.tty).flush()
        }
    }

    impl AsFd for Breakable<'_> {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.tty.as_fd()
        }
    }

    #[test]
    fn backspace_mode_write_failure_preserves_selection() {
        let Some((_master, tty)) = open_pty_pair() else {
            return;
        };
        for fail_on_flush in [false, true] {
            let broken = Cell::new(true);
            let output = Breakable {
                tty: &tty,
                broken: &broken,
                fail_on_flush,
            };
            let terminal = Terminal::new(&tty, output, EnvList::new());
            let mut program = Program::new(terminal).unwrap();
            let error = program.set_backspace_mode(true).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
            assert!(!program.backspace_mode());
            assert!(!program.state.backspace_mode);
            assert!(
                !program
                    .state
                    .chosen
                    .contains(&crate::ansi::mode::Mode::BACKARROW_KEY)
            );
        }
    }

    #[test]
    fn finish_restores_the_terminal_even_when_teardown_fails() {
        let (Some((_ma, input)), Some((_mb, out))) = (open_pty_pair(), open_pty_pair()) else {
            return;
        };
        // A fresh pty's attributes are implementation-defined, so put `OPOST`
        // where the assertions below need it rather than assuming it.
        prime(&input, true);
        prime(&out, true);

        let broken = Cell::new(false);
        let output = Breakable {
            tty: &out,
            broken: &broken,
            fail_on_flush: false,
        };
        let terminal = Terminal::new(&input, output, EnvList::from_pairs([("TERM", "xterm")]));
        let mut program = Program::new(terminal).expect("program over two ptys");
        program.init().expect("init");
        assert!(!opost(&input) && !opost(&out), "both halves must be raw");

        broken.set(true);
        let err = program.finish().expect_err("the teardown flush must fail");
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        assert!(
            opost(&input) && opost(&out),
            "finish must hand the terminal back even when teardown fails"
        );
    }
}

/// Switching screen buffers is the program's job: it emits 1049 and brings the
/// screen's addressing with it.
#[test]
fn enter_and_exit_alt_screen_emit_1049_and_retarget_the_screen() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (80, 24));

    program.enter_alt_screen().unwrap();
    assert!(program.screen().fullscreen());
    assert!(written(&buf).contains("\x1b[?1049h"));

    buf.borrow_mut().clear();
    program.exit_alt_screen().unwrap();
    assert!(!program.screen().fullscreen());
    assert!(written(&buf).contains("\x1b[?1049l"));
}

/// Some terminals track DECTCEM per screen buffer, so a hidden cursor must be
/// re-hidden on whichever buffer becomes active.
#[test]
fn alt_screen_switch_reasserts_cursor_visibility() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (80, 24));
    program.hide_cursor().unwrap();
    assert!(!program.screen().cursor_visible());

    buf.borrow_mut().clear();
    program.enter_alt_screen().unwrap();
    let out = written(&buf);
    let enter = out.find("\x1b[?1049h").expect("missing DECSET 1049");
    assert!(
        out[enter..].contains("\x1b[?25l"),
        "cursor not re-hidden on the alt buffer: {out:?}"
    );

    buf.borrow_mut().clear();
    program.exit_alt_screen().unwrap();
    let out = written(&buf);
    let exit = out.find("\x1b[?1049l").expect("missing DECRST 1049");
    assert!(
        out[exit..].contains("\x1b[?25l"),
        "cursor not re-hidden on the normal buffer: {out:?}"
    );
}

/// Re-entering the buffer the program is already on emits the mode (harmless,
/// and it re-asserts intent) but does not repeat the per-buffer fixups.
#[test]
fn redundant_alt_screen_switch_skips_the_per_buffer_fixups() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (80, 24));
    program.enter_alt_screen().unwrap();

    buf.borrow_mut().clear();
    program.enter_alt_screen().unwrap();
    assert_eq!(written(&buf), "\x1b[?1049h");
}

/// `screen_mut` hands out the render properties, so an app can retarget the
/// renderer without the program ever emitting the matching mode. Teardown must
/// follow what the program actually sent: emitting DECRST 1049 for a buffer
/// that was never entered would drop the shell onto the wrong screen.
#[test]
fn reset_ignores_render_properties_the_program_never_emitted() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (80, 24));

    // Move every render-coupled property behind the program's back.
    program.screen_mut().set_fullscreen(true);
    program.screen_mut().set_cursor_visible(false);
    program.screen_mut().set_grapheme_clusters(true);

    buf.borrow_mut().clear();
    program.reset().unwrap();
    program.screen_mut().flush().unwrap();

    let out = written(&buf);
    assert!(
        !out.contains("\x1b[?1049"),
        "left a buffer it never entered: {out:?}"
    );
    assert!(
        !out.contains("\x1b[?25h"),
        "showed a cursor it never hid: {out:?}"
    );
    assert!(
        !out.contains("\x1b[?2027"),
        "reset a mode it never set: {out:?}"
    );
}

/// The mirror image: the program emitted the modes, then the app moved the
/// render properties back. Teardown still has to undo what was sent, or the
/// terminal is left on the alt screen with no cursor.
#[test]
fn reset_undoes_emitted_modes_even_when_render_properties_disagree() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (80, 24));
    program.enter_alt_screen().unwrap();
    program.hide_cursor().unwrap();
    program.enable_grapheme_clusters().unwrap();

    program.screen_mut().set_fullscreen(false);
    program.screen_mut().set_cursor_visible(true);
    program.screen_mut().set_grapheme_clusters(false);

    buf.borrow_mut().clear();
    program.reset().unwrap();
    program.screen_mut().flush().unwrap();

    let out = written(&buf);
    assert!(
        out.contains("\x1b[?1049l"),
        "stuck on the alt screen: {out:?}"
    );
    assert!(out.contains("\x1b[?25h"), "left the cursor hidden: {out:?}");
    assert!(
        out.contains("\x1b[?2027l"),
        "left grapheme mode on: {out:?}"
    );
}

/// `restore` re-applies what the program had emitted, so a pause/resume round
/// trip puts the terminal back exactly as it was.
#[test]
fn restore_reapplies_the_emitted_render_coupled_modes() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (80, 24));
    program.enter_alt_screen().unwrap();
    program.hide_cursor().unwrap();
    program.enable_grapheme_clusters().unwrap();

    buf.borrow_mut().clear();
    program.restore().unwrap();
    program.screen_mut().flush().unwrap();

    let out = written(&buf);
    assert!(
        out.contains("\x1b[?1049h"),
        "did not re-enter the alt screen: {out:?}"
    );
    assert!(
        out.contains("\x1b[?25l"),
        "did not re-hide the cursor: {out:?}"
    );
    assert!(
        out.contains("\x1b[?2027h"),
        "did not re-enable grapheme mode: {out:?}"
    );
}

#[test]
fn grapheme_clusters_enables_the_mode_when_the_terminal_reports_it() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    let mut caps = Capabilities::default();
    assert!(!program.screen().grapheme_clusters());

    caps.record(&Event::ModeReport {
        mode: crate::ansi::mode::Mode::UNICODE_CORE,
        setting: crate::ansi::mode::ModeSetting::Reset,
    });
    program.apply_defaults(&caps).unwrap();
    program.screen_mut().flush().unwrap();

    assert!(caps.supports(crate::ansi::mode::Mode::UNICODE_CORE));
    // The render property follows, so the screen measures the way the
    // terminal now does.
    assert!(program.screen().grapheme_clusters());
    assert!(written(&buf).contains("\x1b[?2027h"));
}

#[test]
fn in_band_resize_enables_the_mode_when_the_terminal_reports_it() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    let mut caps = Capabilities::default();

    caps.record(&Event::ModeReport {
        mode: crate::ansi::mode::Mode::IN_BAND_RESIZE,
        setting: crate::ansi::mode::ModeSetting::Reset,
    });
    program.apply_defaults(&caps).unwrap();
    program.screen_mut().flush().unwrap();

    assert!(caps.supports(crate::ansi::mode::Mode::IN_BAND_RESIZE));
    assert!(program.state.in_band_resize);
    assert!(written(&buf).contains("\x1b[?2048h"));
}

#[test]
fn adoption_flags_off_record_the_capability_without_emitting() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    program.options = ProgramOptions::new();
    let mut caps = Capabilities::default();

    for mode in [
        crate::ansi::mode::Mode::UNICODE_CORE,
        crate::ansi::mode::Mode::IN_BAND_RESIZE,
        crate::ansi::mode::Mode::SYNCHRONIZED_OUTPUT,
    ] {
        caps.record(&Event::ModeReport {
            mode,
            setting: crate::ansi::mode::ModeSetting::Reset,
        });
    }
    let options = format!("{:?}", program.options);
    let before = caps.clone();
    program.apply_defaults(&caps).unwrap();
    program.screen_mut().flush().unwrap();

    // The record keeps the capability; only the adoption is opt-out.
    assert!(caps.supports(crate::ansi::mode::Mode::UNICODE_CORE));
    assert!(caps.supports(crate::ansi::mode::Mode::IN_BAND_RESIZE));
    assert!(!program.screen().grapheme_clusters());
    assert!(!program.state.in_band_resize);
    assert!(!program.screen().synchronized_output());
    assert_eq!(format!("{:?}", program.options), options);
    assert_eq!(caps, before);
    let out = written(&buf);
    assert!(
        !out.contains("2027h"),
        "emitted 2027 with the flag off: {out:?}"
    );
    assert!(
        !out.contains("2048h"),
        "emitted 2048 with the flag off: {out:?}"
    );
}

#[test]
fn applying_a_record_again_does_not_re_emit_the_mode() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    let options = format!("{:?}", program.options);
    let mut caps = Capabilities::default();
    for _ in 0..3 {
        for mode in [
            crate::ansi::mode::Mode::UNICODE_CORE,
            crate::ansi::mode::Mode::IN_BAND_RESIZE,
            crate::ansi::mode::Mode::SYNCHRONIZED_OUTPUT,
        ] {
            caps.record(&Event::ModeReport {
                mode,
                setting: crate::ansi::mode::ModeSetting::Reset,
            });
        }
        let before = caps.clone();
        program.apply_defaults(&caps).unwrap();
        assert_eq!(caps, before);
        assert_eq!(format!("{:?}", program.options), options);
    }
    program.screen_mut().flush().unwrap();

    let out = written(&buf);
    assert_eq!(out.matches("\x1b[?2027h").count(), 1, "{out:?}");
    assert_eq!(out.matches("\x1b[?2048h").count(), 1, "{out:?}");
    assert!(program.screen().synchronized_output());
    program.screen_mut().set_synchronized_output(false);
    program.apply_defaults(&caps).unwrap();
    assert!(!program.screen().synchronized_output());
}

#[test]
fn an_unavailable_mode_report_enables_nothing() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    let mut caps = Capabilities::default();
    for mode in [
        crate::ansi::mode::Mode::UNICODE_CORE,
        crate::ansi::mode::Mode::IN_BAND_RESIZE,
    ] {
        caps.record(&Event::ModeReport {
            mode,
            setting: crate::ansi::mode::ModeSetting::NotRecognized,
        });
    }
    program.apply_defaults(&caps).unwrap();
    program.screen_mut().flush().unwrap();

    assert!(!caps.supports(crate::ansi::mode::Mode::UNICODE_CORE));
    assert!(!caps.supports(crate::ansi::mode::Mode::IN_BAND_RESIZE));
    assert!(!program.screen().grapheme_clusters());
    let out = written(&buf);
    assert!(!out.contains("2027h") && !out.contains("2048h"), "{out:?}");
}

#[test]
fn a_preferred_mode_enabled_by_discovery_is_undone_by_reset() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    let mut caps = Capabilities::default();
    for mode in [
        crate::ansi::mode::Mode::UNICODE_CORE,
        crate::ansi::mode::Mode::IN_BAND_RESIZE,
    ] {
        caps.record(&Event::ModeReport {
            mode,
            setting: crate::ansi::mode::ModeSetting::Reset,
        });
    }
    program.apply_defaults(&caps).unwrap();
    buf.borrow_mut().clear();

    // Adoption goes through the same emit path as an explicit call, so the
    // emitted-mode record covers it and teardown undoes it.
    program.reset().unwrap();
    program.screen_mut().flush().unwrap();
    let out = written(&buf);
    assert!(out.contains("\x1b[?2027l"), "{out:?}");
    assert!(out.contains("\x1b[?2048l"), "{out:?}");
}

#[test]
fn the_terminal_name_lands_in_capabilities() {
    let mut caps = Capabilities::default();
    caps.record(&Event::TerminalName("XTerm(380)".to_string()));

    assert_eq!(caps.terminal_name(), Some("XTerm(380)"));
    // The Program shorthand reads the same storage.
    assert_eq!(caps.terminal_name(), Some("XTerm(380)"));
}

#[test]
fn capabilities_record_the_terminals_own_colors_not_the_overrides() {
    use crate::color::Color;

    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));
    let mut caps = Capabilities::default();

    let reported = Color::Rgb(0x1e, 0x1e, 0x2e);
    caps.record(&Event::BackgroundColor(reported));
    caps.record(&Event::ForegroundColor(Color::Rgb(0xcd, 0xd6, 0xf4)));
    caps.record(&Event::CursorColor(Color::Rgb(0xf5, 0xe0, 0xdc)));
    caps.record(&Event::PaletteColor {
        index: 4,
        color: Color::Rgb(0, 0, 0xff),
    });

    // Overriding the background must not rewrite what the terminal reported:
    // one is what we told it, the other is what it told us.
    program
        .set_background_color(Color::Rgb(0xff, 0, 0))
        .unwrap();

    assert_eq!(caps.background_color(), Some(reported));
    assert_eq!(caps.foreground_color(), Some(Color::Rgb(0xcd, 0xd6, 0xf4)));
    assert_eq!(caps.cursor_color(), Some(Color::Rgb(0xf5, 0xe0, 0xdc)));
    assert_eq!(caps.palette_color(4), Some(Color::Rgb(0, 0, 0xff)));
    assert_eq!(caps.palette_color(5), None);
}

#[test]
fn a_truecolor_termcap_reply_upgrades_the_color_profile() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));
    program.screen_mut().set_color_profile(Profile::Ansi256);

    let mut caps = Capabilities::default();
    caps.record(&Event::Termcap {
        recognized: true,
        entries: vec![("Tc".to_string(), None)],
    });
    assert!(caps.supports_termcap("Tc"));
    assert_eq!(program.screen().color_profile(), Profile::Ansi256);

    program.apply_defaults(&caps).unwrap();
    assert_eq!(program.screen().color_profile(), Profile::TrueColor);
}

#[test]
#[cfg(unix)]
fn drag_drop_replies_remain_visible_without_core_aggregation() {
    let buf = RefCell::new(Vec::new());
    let (reader, mut writer) = std::io::pipe().unwrap();
    let terminal = Terminal::from_parts(&reader, TestOut(&buf), crate::terminal::EnvList::new());
    let mut program = Program::with_render(terminal, (10, 3), ProgramOptions::default()).unwrap();
    let mut caps = Capabilities::default();
    let before = caps.clone();
    writer.write_all(b"\x1b]72;t=m;x\x1b\\").unwrap();
    let event = program.read_event().unwrap();
    assert!(matches!(event, Event::DragDrop { .. }));
    caps.record(&event);
    assert_eq!(caps, before);
    writer
        .write_all(b"\x1b]72;t=q:i=42;future=1\x1b\\")
        .unwrap();
    let event = program.read_event().unwrap();
    assert_eq!(
        event,
        Event::DragDrop {
            options: vec![("t".into(), "q".into()), ("i".into(), "42".into())],
            payload: b"future=1".to_vec(),
        }
    );
    caps.record(&event);
    assert_eq!(caps, before);
    assert!(buf.borrow().is_empty());
}

#[test]
fn a_later_mode_report_does_not_undo_an_explicit_disable() {
    use crate::ansi::mode::{Mode, ModeSetting};

    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 5));

    let report = Event::ModeReport {
        mode: Mode::UNICODE_CORE,
        setting: ModeSetting::Set,
    };
    let mut caps = Capabilities::default();
    caps.record(&report);
    program.apply_defaults(&caps).unwrap();
    assert!(program.state.grapheme_clusters, "adopted on discovery");

    program.disable_grapheme_clusters().unwrap();
    buf.borrow_mut().clear();

    // A second query, or a mode the app asks about itself, reports again.
    caps.record(&report);
    program.apply_defaults(&caps).unwrap();
    assert!(
        !program.state.grapheme_clusters,
        "the explicit disable must stand"
    );
    assert!(
        written(&buf).is_empty(),
        "and nothing may be written behind the app's back"
    );
}

/// The mirror of the test above, for the ordering where the application opts
/// out *before* the terminal has said anything. The mode fields cannot tell
/// that apart from never having decided, so a guard reading them alone lets
/// the first report enable a mode the app just turned off.
#[test]
fn a_first_mode_report_does_not_undo_an_earlier_explicit_disable() {
    use crate::ansi::mode::{Mode, ModeSetting};

    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 5));
    program.disable_grapheme_clusters().unwrap();
    program.disable_in_band_resize().unwrap();
    // The session preference controls synchronized-output adoption.
    program.options.prefer_synchronized_output = false;
    program.screen_mut().set_synchronized_output(false);
    buf.borrow_mut().clear();

    let mut caps = Capabilities::default();
    for mode in [
        Mode::UNICODE_CORE,
        Mode::IN_BAND_RESIZE,
        Mode::SYNCHRONIZED_OUTPUT,
    ] {
        caps.record(&Event::ModeReport {
            mode,
            setting: ModeSetting::Set,
        });
    }
    program.apply_defaults(&caps).unwrap();
    program.screen_mut().flush().unwrap();

    let out = written(&buf);
    assert!(out.is_empty(), "wrote behind the app's back: {out:?}");
    assert!(!program.state.grapheme_clusters);
    assert!(!program.state.in_band_resize);
    assert!(!program.screen().synchronized_output());
    // The reports are still recorded: refusing to adopt is not refusing to
    // listen.
    assert!(caps.supports(Mode::UNICODE_CORE));
    assert!(caps.supports(Mode::SYNCHRONIZED_OUTPUT));

    program.apply_defaults(&caps).unwrap();
    assert!(!program.screen().synchronized_output());
}

#[test]
fn reset_and_restore_round_trip_visibility_reports() {
    let buf = RefCell::new(Vec::new());
    {
        let mut program = Program::for_test(&buf, (20, 1));
        program.enable_visibility_reports().unwrap();

        // reset: tracked state is preserved, teardown writes RM
        program.reset().unwrap();
        // restore: re-emits SM, so the terminal reports its visibility again
        program.restore().unwrap();
        program.screen_mut().flush().unwrap();
    }
    let out = written(&buf);
    assert!(
        out.matches("\x1b[?2033h").count() >= 2,
        "expected enable and restore: {out:?}"
    );
    assert!(out.contains("\x1b[?2033l"), "expected teardown: {out:?}");
}

#[test]
fn disabled_visibility_reports_are_only_reasserted_on_restore() {
    let buf = RefCell::new(Vec::new());
    {
        let mut program = Program::for_test(&buf, (20, 1));
        program.enable_visibility_reports().unwrap();
        program.disable_visibility_reports().unwrap();
        buf.borrow_mut().clear();
        program.reset().unwrap();
        program.screen_mut().flush().unwrap();
        assert!(!written(&buf).contains("\x1b[?2033"));
        program.restore().unwrap();
        program.screen_mut().flush().unwrap();
    }
    let out = written(&buf);
    assert!(
        out.matches("\x1b[?2033l").count() == 1 && !out.contains("\x1b[?2033h"),
        "expected the selected reset on restore: {out:?}"
    );
}

/// A query reports once. Enabling the mode would subscribe to every later
/// change too, which is a different thing to ask for.
#[test]
fn request_visibility_is_a_one_shot_query() {
    let buf = RefCell::new(Vec::new());
    {
        let mut program = Program::for_test(&buf, (80, 24));
        program.request_visibility().unwrap();
    }
    let out = written(&buf);
    assert_eq!(out, "\x1b[?998n");
}

#[test]
fn request_cursor_style_asks_decrqss_for_decscusr() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));
    program.request_cursor_style().unwrap();

    // DECRQSS names the control function by its intermediate and final
    // bytes, so DECSCUSR (`CSI Ps SP q`) is selected by `SP q`.
    assert_eq!(buf.borrow().as_slice(), b"\x1bP$q q\x1b\\");
}

#[test]
fn reset_cursor_style_hands_the_cursor_back() {
    use crate::ansi::cursor::CursorShape;

    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));
    program.set_cursor_style(CursorShape::Bar, true).unwrap();
    buf.borrow_mut().clear();

    program.reset_cursor_style().unwrap();
    assert_eq!(buf.borrow().as_slice(), b"\x1b[0 q");

    // Teardown re-emits only for a style this session set, and the cursor
    // is already back, so there is nothing left to undo.
    buf.borrow_mut().clear();
    program.reset().unwrap();
    program.screen_mut().flush().unwrap();
    let out = String::from_utf8_lossy(&buf.borrow()).into_owned();
    assert!(!out.contains(" q"), "teardown repeated the reset: {out:?}");
}

#[test]
fn apple_terminal_truecolor_is_detected_before_capability_probes() {
    use crate::color::Profile;
    use crate::terminal::EnvList;

    for (version, expected) in [
        ("469", Profile::Ansi256),
        ("470", Profile::TrueColor),
        ("470.1", Profile::TrueColor),
    ] {
        let buf = RefCell::new(Vec::new());
        let input = null_input();
        let terminal = Terminal::from_parts(
            &input,
            TestOut(&buf),
            EnvList::from_pairs([
                ("TERM", "xterm-256color"),
                ("TERM_PROGRAM", "Apple_Terminal"),
                ("TERM_PROGRAM_VERSION", version),
            ]),
        );
        let program = Program::with_render(terminal, (20, 1), ProgramOptions::default()).unwrap();
        assert_eq!(program.screen().color_profile(), expected, "{version}");
    }
}

// --- Core probe and capability record ---------------------------------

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
    let caps = probe
        .query_capabilities(&mut output, Terminator::PrimaryDa)
        .unwrap();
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
    probe
        .query_capabilities(&mut output, Terminator::PrimaryDa)
        .unwrap();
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
                "\x1b[?2026$p\x1b[?2027$p\x1b[?2048$p",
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
                "\x1b[?2026$p\x1b[?2027$p\x1b[?2048$p",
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
            .query_capabilities(&mut output, Terminator::PrimaryDa)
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
    let caps = probe
        .query_capabilities(&mut writer, Terminator::Omit)
        .unwrap();
    assert_eq!(caps, Capabilities::default());
    assert!(writer.bytes.is_empty());
    probe
        .query_capabilities(&mut writer, Terminator::PrimaryDa)
        .unwrap();
    assert_eq!(writer.bytes, b"\x1b[c");
    assert_eq!(writer.flushes, 0);
    writer.bytes.clear();
    probe.background_color = true;
    probe
        .query_capabilities(&mut writer, Terminator::Omit)
        .unwrap();
    probe
        .query_capabilities(&mut writer, Terminator::PrimaryDa)
        .unwrap();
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
        .query_capabilities(&mut &mut bytes[..], Terminator::PrimaryDa)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WriteZero);
    assert_eq!(&bytes, b"\x1b[?u\x1b");
    assert_eq!(format!("{probe:?}"), before);

    let error = Probe::new(&crate::terminal::EnvList::new())
        .query_capabilities(&mut &mut [][..], Terminator::PrimaryDa)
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
                let mut caps = probe
                    .query_capabilities(&mut output, Terminator::PrimaryDa)
                    .unwrap();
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
