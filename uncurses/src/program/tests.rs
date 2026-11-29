//! Integration-style tests for [`Program`] — terminal/input mode toggles,
//! save/restore round-trips, capability observation, origin requests, and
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
use crate::color::Color;
use crate::event::{ProgramStatusCapabilities, SettingReport};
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

impl<I: Input, O: Write> Program<I, O> {
    /// Observe a cursor reply that the decoder matched to a request.
    fn observe_matched_cursor_reply(&mut self, position: Position) {
        self.expected_replies
            .lock()
            .unwrap()
            .cursor_replies
            .push_back((Some(self.reply_owner), position));
        self.observe_event(&Event::CursorPosition { position, page: 0 })
            .unwrap();
    }

    fn observe_matched_primary_da(&mut self) {
        self.expected_replies
            .lock()
            .unwrap()
            .primary_da_replies
            .push_back((Vec::new(), Some(self.reply_owner)));
        self.observe_event(&Event::PrimaryDeviceAttributes(vec![]))
            .unwrap();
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
    /// `input`, so a test can feed terminal replies and watch the program
    /// record them.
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
        let expected_replies = source.lock().unwrap().expected_replies();
        let reply_owner = next_reply_owner(&expected_replies);
        #[cfg(windows)]
        let source_waker = source.lock().unwrap().waker();
        Self {
            terminal,
            screen,
            source,
            #[cfg(windows)]
            source_waker,
            unread: VecDeque::new(),
            state: state::State::default(),
            synchronized_output_discovered: false,
            caps: Capabilities::default(),
            options: ProgramOptions::default(),
            window_cells: None,
            window_pixels: None,
            cell_pixels: None,
            origin: Position::ORIGIN,
            pending_queries: VecDeque::new(),
            expected_replies,
            reply_owner,
        }
    }
}

#[test]
fn decoder_flags_delegate_without_changing_options_or_terminal_modes() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    program.options.legacy_keys = DecoderFlags::CTRL_M;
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
        assert_eq!(program.options.legacy_keys, DecoderFlags::CTRL_M);
        assert!(program.state.chosen.is_empty());
        assert!(!program.backspace_mode());
        program.screen.flush().unwrap();
        assert!(buf.borrow().is_empty());
    }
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

    let mut dialog = Program::with_event_source(terminal(), main.event_source()).unwrap();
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

    let mut dialog = Program::with_event_source(terminal(), main.event_source()).unwrap();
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

    let mut dialog = Program::with_event_source(terminal(), main.event_source()).unwrap();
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
    assert!(program.options.legacy_keys.is_empty());
    assert!(buf.borrow().is_empty());
}

#[test]
fn backspace_mode_setter_and_lifecycle() {
    use crate::ansi::mode::Mode;

    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    assert!(!program.backspace_mode());
    assert!(!program.options.query_backspace_mode);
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
        assert!(!program.options.query_backspace_mode);
        assert!(program.options.legacy_keys.is_empty());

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
fn eaw_width_query_is_default_optional_and_erases_the_probe() {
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
            let mut program = Program::with_render(terminal, (20, 1)).unwrap();
            assert!(program.options.query_eaw_width);
            program.options.query_eaw_width = enabled;
            program.query_capabilities(b"extra").unwrap();

            let output = written(&buf);
            let probe = "\r\u{2026}\x1b[6n\r\x1b[2X";
            assert_eq!(output.matches(probe).count(), usize::from(enabled));
            assert!(!output.contains("\x1b7"));
            assert!(!output.contains("\x1b8"));
            assert!(output.ends_with("extra\x1b[c"));
            assert_eq!(program.options.query_eaw_width, enabled);
            assert_eq!(program.capabilities().eaw_width(), None);
        }
    }
}

#[test]
fn eaw_width_probe_requires_room_for_the_cursor_advance() {
    for width in [1, 2, 3] {
        let buf = RefCell::new(Vec::new());
        let input = null_input();
        let terminal = Terminal::from_parts(&input, TestOut(&buf), crate::terminal::EnvList::new());
        let mut program = Program::with_render(terminal, (width, 1)).unwrap();
        program.query_capabilities(&[]).unwrap();
        assert_eq!(written(&buf).contains('\u{2026}'), width >= 3);
    }
}

#[test]
fn eaw_width_probe_repaints_erased_content_even_when_width_is_unchanged() {
    let buf = RefCell::new(Vec::new());
    let input = null_input();
    let terminal = Terminal::from_parts(&input, TestOut(&buf), crate::terminal::EnvList::new());
    let mut program = Program::with_render(terminal, (20, 3)).unwrap();
    program
        .screen_mut()
        .set_str((0, 0), "hello", crate::style::Style::default());
    program.screen_mut().set_cursor_position((7, 1));
    program.screen_mut().render().unwrap();
    assert_eq!(program.screen().tracked_cursor(), Some(Position::new(7, 1)));
    program.query_capabilities(&[]).unwrap();
    assert_eq!(program.screen().tracked_cursor(), Some(Position::new(0, 1)));
    program.observe_matched_cursor_reply(Position::new(1, 0));
    buf.borrow_mut().clear();
    program.screen_mut().render().unwrap();
    assert!(written(&buf).contains("hello"));
}

#[cfg(unix)]
#[test]
fn eaw_width_replies_update_measurement_and_remain_visible_to_the_caller() {
    use crate::event::{Key, KeyCode, KeyModifiers};

    for width in [1, 2] {
        for shared_reader in [false, true] {
            let buf = RefCell::new(Vec::new());
            let (input, mut replies) = std::io::pipe().unwrap();
            let terminal =
                Terminal::from_parts(&input, TestOut(&buf), crate::terminal::EnvList::new());
            let mut program = Program::with_render(terminal, (20, 1)).unwrap();
            program.screen_mut().set_ambiguous_wide(width == 1);
            program.query_capabilities(&[]).unwrap();
            buf.borrow_mut().clear();
            write!(replies, "\x1b\x1b[1;{}R\x1b[?1;2c\x1b[1;9R", width + 1).unwrap();

            for expected in [
                Event::KeyPress(Key::new(KeyCode::Escape, KeyModifiers::empty())),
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
                let event = if shared_reader {
                    let event = program.event_source().lock().unwrap().read().unwrap();
                    program.observe_event(&event).unwrap();
                    event
                } else {
                    program.read_event().unwrap()
                };
                assert_eq!(event, expected);
            }
            assert_eq!(program.capabilities().eaw_width(), Some(width as u8));
            assert_eq!(program.screen().str_width("\u{2026}"), width);
            assert_eq!(program.origin(), Position::ORIGIN);
            assert!(program.pending_queries.is_empty());
            assert!(buf.borrow().is_empty());
        }
    }
}

#[cfg(unix)]
#[test]
fn cursor_reports_decoded_before_eaw_probe_do_not_answer_it() {
    use crate::event::{Key, KeyCode, KeyModifiers};

    let buf = RefCell::new(Vec::new());
    let (input, mut replies) = std::io::pipe().unwrap();
    let terminal = Terminal::from_parts(&input, TestOut(&buf), crate::terminal::EnvList::new());
    let mut program = Program::with_render(terminal, (20, 1)).unwrap();
    replies.write_all(b"\x1b[1;2R").unwrap();
    assert!(program.poll_event(Some(Duration::ZERO)).unwrap());
    program.query_capabilities(&[]).unwrap();
    replies.write_all(b"\x1b[1;3R\x1b[?1;2c").unwrap();

    for expected in [
        Event::KeyPress(Key::new(KeyCode::F(3), KeyModifiers::SHIFT)),
        Event::CursorPosition {
            position: Position::new(1, 0),
            page: 0,
        },
        Event::CursorPosition {
            position: Position::new(2, 0),
            page: 0,
        },
        Event::PrimaryDeviceAttributes(vec![Some(1), Some(2)]),
    ] {
        assert_eq!(program.read_event().unwrap(), expected);
    }
    assert_eq!(program.capabilities().eaw_width(), Some(2));
    assert!(program.pending_queries.is_empty());
}

#[cfg(unix)]
#[test]
fn parent_cursor_replies_do_not_answer_child_eaw_probe() {
    let Some((mut replies, tty)) = crate::testutil::open_pty_pair() else {
        return;
    };
    let terminal = || Terminal::new(&tty, &tty, crate::terminal::EnvList::new());
    let mut parent = Program::new(terminal()).unwrap();
    parent.init().unwrap();
    parent.request_origin().unwrap();
    parent.options.query_eaw_width = false;
    parent.query_capabilities(&[]).unwrap();
    replies.write_all(b"\x1b[1;2R\x1b[?1;2c").unwrap();
    assert!(parent.poll_event(Some(Duration::from_secs(1))).unwrap());
    parent.pause().unwrap();

    let mut child = Program::with_event_source(terminal(), parent.event_source()).unwrap();
    child.init().unwrap();
    child.window_cells = Some(Size::new(20, 24));
    child.query_capabilities(&[]).unwrap();
    replies.write_all(b"\x1b[1;3R\x1b[?1;2c").unwrap();
    assert_eq!(
        child.read_event().unwrap(),
        Event::CursorPosition {
            position: Position::new(1, 0),
            page: 0,
        }
    );
    assert!(matches!(
        child.read_event().unwrap(),
        Event::PrimaryDeviceAttributes(_)
    ));
    assert_eq!(
        child.read_event().unwrap(),
        Event::CursorPosition {
            position: Position::new(2, 0),
            page: 0,
        }
    );
    assert!(matches!(
        child.read_event().unwrap(),
        Event::PrimaryDeviceAttributes(_)
    ));
    assert_eq!(child.capabilities().eaw_width(), Some(2));
    assert!(child.pending_queries.is_empty());
    child.finish().unwrap();

    parent.resume().unwrap();
    assert!(parent.pending_queries.is_empty());
    parent.request_origin().unwrap();
    replies.write_all(b"\x1b[1;5R").unwrap();
    loop {
        if matches!(parent.read_event().unwrap(), Event::CursorPosition { .. }) {
            break;
        }
    }
    assert_eq!(parent.origin(), Position::new(4, 0));
    assert!(parent.pending_queries.is_empty());
    parent.finish().unwrap();
}

#[cfg(unix)]
#[test]
fn unmatched_f3_cursor_does_not_consume_a_later_origin_reply() {
    use crate::event::{Key, KeyCode, KeyModifiers};

    let buf = RefCell::new(Vec::new());
    let (input, mut replies) = std::io::pipe().unwrap();
    let terminal = Terminal::from_parts(&input, TestOut(&buf), crate::terminal::EnvList::new());
    let mut program = Program::with_render(terminal, (20, 1)).unwrap();
    program.window_cells = Some(Size::new(20, 24));
    program.request_extended_cursor_position().unwrap();
    program.options.query_eaw_width = true;
    program.query_capabilities(&[]).unwrap();
    program.request_origin().unwrap();
    replies
        .write_all(b"\x1b[1;2R\x1b[?1;2c\x1b[?1;2c\x1b[5;4R")
        .unwrap();
    assert!(program.poll_event(Some(Duration::from_secs(1))).unwrap());

    for event in [
        Event::KeyPress(Key::new(KeyCode::F(3), KeyModifiers::SHIFT)),
        Event::CursorPosition {
            position: Position::new(1, 0),
            page: 0,
        },
        Event::PrimaryDeviceAttributes(vec![Some(1), Some(2)]),
        Event::PrimaryDeviceAttributes(vec![Some(1), Some(2)]),
        Event::CursorPosition {
            position: Position::new(3, 4),
            page: 0,
        },
    ] {
        assert_eq!(program.read_event().unwrap(), event);
    }
    assert_eq!(program.capabilities().eaw_width(), None);
    assert_eq!(program.origin(), Position::new(3, 4));
    assert!(program.pending_queries.is_empty());
}

#[cfg(unix)]
#[test]
fn handoff_reconciles_missing_probe_before_later_origin() {
    let buf = RefCell::new(Vec::new());
    let (input, mut replies) = std::io::pipe().unwrap();
    let terminal = || Terminal::from_parts(&input, TestOut(&buf), crate::terminal::EnvList::new());
    let mut parent = Program::with_render(terminal(), (20, 1)).unwrap();
    parent.window_cells = Some(Size::new(20, 24));
    parent.query_capabilities(&[]).unwrap();
    parent.request_origin().unwrap();
    let mut child = Program::render_with_source(terminal(), (20, 1), parent.event_source());
    replies.write_all(b"\x1b[?1;2c\x1b[5;4R").unwrap();

    assert!(matches!(
        child.read_event().unwrap(),
        Event::PrimaryDeviceAttributes(_)
    ));
    assert!(matches!(
        child.read_event().unwrap(),
        Event::CursorPosition { .. }
    ));
    parent.request_origin().unwrap();
    assert_eq!(parent.capabilities().eaw_width(), None);
    assert_eq!(parent.origin(), Position::new(3, 4));
    assert_eq!(parent.pending_queries.len(), 1);
}

#[cfg(unix)]
#[test]
fn owner_reconciles_consumed_cursor_before_its_batch_boundary() {
    let buf = RefCell::new(Vec::new());
    let (input, mut replies) = std::io::pipe().unwrap();
    let terminal = || Terminal::from_parts(&input, TestOut(&buf), crate::terminal::EnvList::new());
    let mut parent = Program::with_render(terminal(), (20, 1)).unwrap();
    parent.query_capabilities(&[]).unwrap();
    let mut child = Program::render_with_source(terminal(), (20, 1), parent.event_source());
    replies.write_all(b"\x1b[1;3R\x1b[?1;2c").unwrap();

    assert!(matches!(
        child.read_event().unwrap(),
        Event::CursorPosition { .. }
    ));
    assert!(matches!(
        parent.read_event().unwrap(),
        Event::PrimaryDeviceAttributes(_)
    ));
    assert_eq!(parent.capabilities().eaw_width(), Some(2));
    assert!(parent.pending_queries.is_empty());
}

#[cfg(unix)]
#[test]
fn child_boundary_retires_parent_unanswered_origin() {
    let buf = RefCell::new(Vec::new());
    let (input, mut replies) = std::io::pipe().unwrap();
    let terminal = || Terminal::from_parts(&input, TestOut(&buf), crate::terminal::EnvList::new());
    let mut parent = Program::with_render(terminal(), (20, 1)).unwrap();
    parent.request_origin().unwrap();
    let mut child = Program::render_with_source(terminal(), (20, 1), parent.event_source());
    child.options.query_eaw_width = false;
    child.query_capabilities(&[]).unwrap();
    replies.write_all(b"\x1b[?1;2c").unwrap();
    assert!(matches!(
        child.read_event().unwrap(),
        Event::PrimaryDeviceAttributes(_)
    ));

    parent.query_capabilities(&[]).unwrap();
    replies.write_all(b"\x1b[1;3R\x1b[?1;2c").unwrap();
    assert!(matches!(
        parent.read_event().unwrap(),
        Event::CursorPosition { .. }
    ));
    assert!(matches!(
        parent.read_event().unwrap(),
        Event::PrimaryDeviceAttributes(_)
    ));
    assert_eq!(parent.origin(), Position::ORIGIN);
    assert_eq!(parent.capabilities().eaw_width(), Some(2));
    assert!(parent.pending_queries.is_empty());
}

#[cfg(unix)]
#[test]
fn finished_child_replies_do_not_accumulate_on_the_parent() {
    let Some((mut replies, tty)) = crate::testutil::open_pty_pair() else {
        return;
    };
    let terminal = || Terminal::new(&tty, &tty, crate::terminal::EnvList::new());
    let mut parent = Program::new(terminal()).unwrap();
    parent.init().unwrap();
    parent.pause().unwrap();
    let mut child = Program::with_event_source(terminal(), parent.event_source()).unwrap();
    child.init().unwrap();
    child.window_cells = Some(Size::new(20, 24));
    child.query_capabilities(&[]).unwrap();
    child.finish().unwrap();
    parent.resume().unwrap();
    parent.window_cells = Some(Size::new(20, 24));
    parent.query_capabilities(&[]).unwrap();
    replies
        .write_all(b"\x1b[1;3R\x1b[?1;2c\x1b[1;2R\x1b[?1;2c")
        .unwrap();
    for _ in 0..4 {
        parent.read_event().unwrap();
    }
    assert_eq!(parent.capabilities().eaw_width(), Some(1));
    assert!(
        parent
            .expected_replies
            .lock()
            .unwrap()
            .consumed_replies
            .is_empty()
    );
    parent.finish().unwrap();
}

#[cfg(unix)]
#[test]
fn dropping_child_removes_replies_deferred_before_drop() {
    let buf = RefCell::new(Vec::new());
    let (input, mut replies) = std::io::pipe().unwrap();
    let terminal = || Terminal::from_parts(&input, TestOut(&buf), crate::terminal::EnvList::new());
    let mut parent = Program::with_render(terminal(), (20, 1)).unwrap();
    let mut child = Program::render_with_source(terminal(), (20, 1), parent.event_source());
    child.query_capabilities(&[]).unwrap();
    replies.write_all(b"\x1b[1;3R\x1b[?1;2c").unwrap();
    parent.read_event().unwrap();
    parent.read_event().unwrap();
    assert_eq!(
        parent
            .expected_replies
            .lock()
            .unwrap()
            .consumed_replies
            .len(),
        2
    );
    drop(child);
    assert!(
        parent
            .expected_replies
            .lock()
            .unwrap()
            .consumed_replies
            .is_empty()
    );
}

#[cfg(unix)]
#[test]
fn extended_cursor_boundaries_preserve_later_standard_replies() {
    for query_width in [false, true] {
        for extended_reply in [false, true] {
            let buf = RefCell::new(Vec::new());
            let (input, mut replies) = std::io::pipe().unwrap();
            let terminal =
                Terminal::from_parts(&input, TestOut(&buf), crate::terminal::EnvList::new());
            let mut program = Program::with_render(terminal, (20, 1)).unwrap();
            program.window_cells = Some(Size::new(20, 24));
            program.request_extended_cursor_position().unwrap();
            if query_width {
                program.query_capabilities(&[]).unwrap();
            } else {
                program.request_origin().unwrap();
            }
            if extended_reply {
                replies.write_all(b"\x1b[?1;3R").unwrap();
                assert_eq!(
                    program.read_event().unwrap(),
                    Event::CursorPosition {
                        position: Position::new(2, 0),
                        page: 0,
                    }
                );
            }
            replies.write_all(b"\x1b[?1;2c\x1b[5;3R").unwrap();
            assert!(matches!(
                program.read_event().unwrap(),
                Event::PrimaryDeviceAttributes(_)
            ));
            assert!(matches!(
                program.read_event().unwrap(),
                Event::CursorPosition { .. }
            ));
            if query_width {
                assert_eq!(program.capabilities().eaw_width(), Some(2));
            } else {
                assert_eq!(program.origin(), Position::new(2, 4));
            }
        }
    }
}

#[test]
fn eaw_width_queries_share_cursor_reports_in_request_order() {
    let buf = RefCell::new(Vec::new());
    let input = null_input();
    let terminal = Terminal::from_parts(&input, TestOut(&buf), crate::terminal::EnvList::new());
    let mut program = Program::with_render(terminal, (20, 1)).unwrap();
    program.window_cells = Some(Size::new(20, 24));
    program.request_cursor_position().unwrap();
    program.request_origin().unwrap();
    program.query_capabilities(&[]).unwrap();
    program.request_origin().unwrap();
    program.query_capabilities(&[]).unwrap();
    program.request_extended_cursor_position().unwrap();

    for x in [9, 4, 2] {
        program.observe_matched_cursor_reply(Position::new(x, 5));
    }
    assert_eq!(program.origin(), Position::new(4, 5));
    assert_eq!(program.capabilities().eaw_width(), Some(2));
    program.observe_matched_primary_da();
    for x in [7, 1] {
        program.observe_matched_cursor_reply(Position::new(x, 6));
    }
    assert_eq!(program.origin(), Position::new(7, 6));
    assert_eq!(program.capabilities().eaw_width(), Some(1));
    program.observe_matched_primary_da();
    program
        .observe_event(&Event::CursorPosition {
            position: Position::new(2, 8),
            page: 1,
        })
        .unwrap();
    assert_eq!(program.origin(), Position::new(7, 6));
    assert_eq!(program.capabilities().eaw_width(), Some(1));
    program.observe_matched_primary_da();
    assert!(program.pending_queries.is_empty());
}

#[test]
fn invalid_or_missing_eaw_replies_do_not_capture_later_origin_reports() {
    for width in [None, Some(0), Some(3)] {
        let buf = RefCell::new(Vec::new());
        let input = null_input();
        let terminal = Terminal::from_parts(&input, TestOut(&buf), crate::terminal::EnvList::new());
        let mut program = Program::with_render(terminal, (20, 1)).unwrap();
        program.window_cells = Some(Size::new(20, 24));
        program.screen_mut().set_ambiguous_wide(true);
        program.query_capabilities(&[]).unwrap();
        program.request_origin().unwrap();
        if let Some(width) = width {
            program.observe_matched_cursor_reply(Position::new(width, 0));
        }
        program.observe_matched_primary_da();
        program.observe_matched_cursor_reply(Position::new(1, 5));
        assert_eq!(program.capabilities().eaw_width(), None);
        assert!(program.screen().eaw_wide());
        assert_eq!(program.origin(), Position::new(1, 5));
        assert!(program.pending_queries.is_empty());
    }
}

#[test]
fn backspace_mode_query_is_optional_and_preserves_options() {
    use crate::terminal::{EnvList, Terminal};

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
            let mut program = Program::with_render(terminal, (20, 1)).unwrap();
            program.options.query_backspace_mode = query;
            program.options.legacy_keys = DecoderFlags::CTRL_BACKSPACE;
            program.query_capabilities(b"extra").unwrap();
            let output = written(&buf);
            assert_eq!(
                output.matches("\x1b[?67$p").count(),
                usize::from(query && !apple)
            );
            assert!(output.ends_with("extra\x1b[c"));
            assert!(!output.contains("\x1b[?67h"));
            assert!(!output.contains("\x1b[?67l"));
            assert_eq!(program.options.query_backspace_mode, query);
            assert_eq!(program.options.legacy_keys, DecoderFlags::CTRL_BACKSPACE);
        }
    }
}

#[cfg(all(unix, not(target_os = "l4re")))]
#[test]
fn query_options_do_not_query_during_init() {
    use crate::terminal::{EnvList, Terminal};
    use crate::testutil::{drain, open_pty_pair};

    let Some((master, slave)) = open_pty_pair() else {
        return;
    };
    let terminal = Terminal::new(&slave, &slave, EnvList::new());
    let mut program = Program::new(terminal).unwrap();
    program
        .init_with(ProgramOptions {
            query_backspace_mode: true,
            query_foreground_color: true,
            query_background_color: true,
            query_cursor_color: true,
            query_palette_colors: vec![0, 15, 255],
            query_program_status: true,
            legacy_keys: DecoderFlags::CTRL_BACKSPACE,
            ..ProgramOptions::default()
        })
        .unwrap();
    assert!(program.options.query_backspace_mode);
    assert!(program.options.query_foreground_color);
    assert!(program.options.query_background_color);
    assert!(program.options.query_cursor_color);
    assert_eq!(program.options.query_palette_colors, [0, 15, 255]);
    assert!(program.options.query_program_status);
    assert_eq!(program.options.legacy_keys, DecoderFlags::CTRL_BACKSPACE);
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
    ] {
        assert!(!output.contains(query));
    }
    program.finish().unwrap();
}

#[test]
fn color_queries_are_optional_and_preserve_options() {
    use crate::terminal::{EnvList, Terminal};

    let defaults = ProgramOptions::default();
    assert!(!defaults.query_foreground_color);
    assert!(!defaults.query_background_color);
    assert!(!defaults.query_cursor_color);
    assert!(defaults.query_palette_colors.is_empty());

    for apple in [false, true] {
        for mask in 0..8 {
            for indices in [vec![], vec![255, 0, 15, 15]] {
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
                let mut program = Program::with_render(terminal, (20, 1)).unwrap();
                program.options.query_foreground_color = mask & 1 != 0;
                program.options.query_background_color = mask & 2 != 0;
                program.options.query_cursor_color = mask & 4 != 0;
                program.options.query_palette_colors = indices.clone();
                program.query_capabilities(b"extra").unwrap();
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
                for index in &indices {
                    expected.push_str(&format!("\x1b]4;{index};?\x07"));
                }
                assert_eq!(output.matches("\x1b]4;").count(), indices.len());
                assert!(output.ends_with(&format!("{expected}extra\x1b[c")));
                assert_eq!(program.options.query_foreground_color, mask & 1 != 0);
                assert_eq!(program.options.query_background_color, mask & 2 != 0);
                assert_eq!(program.options.query_cursor_color, mask & 4 != 0);
                assert_eq!(program.options.query_palette_colors, indices);
            }
        }
    }
}

#[test]
fn palette_cleanup_resets_only_owned_entries() {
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

#[cfg(all(unix, not(target_os = "l4re")))]
#[test]
fn palette_pause_resume_and_finish_preserve_unowned_entries() {
    use crate::terminal::{EnvList, Terminal};
    use crate::testutil::{drain, open_pty_pair};

    let Some((master, slave)) = open_pty_pair() else {
        return;
    };
    let terminal = Terminal::new(&slave, &slave, EnvList::new());
    let mut program = Program::new(terminal).unwrap();
    program.init_with(ProgramOptions::default()).unwrap();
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

    let buf = RefCell::new(Vec::new());
    let (reader, mut writer) = std::io::pipe().unwrap();
    let mut program = Program::for_test_with_input(&buf, (20, 1), reader);
    writer
        .write_all(b"\x1b[?67;1$y\x08\x1b[?67;2$y\x08")
        .unwrap();
    assert!(program.poll_event(Some(Duration::from_secs(1))).unwrap());
    assert!(!program.backspace_mode());
    let report = program.read_event().unwrap();
    assert_eq!(
        program.capabilities().mode(Mode::BACKARROW_KEY),
        Some(ModeSetting::Set)
    );
    assert!(
        program.backspace_mode(),
        "only the first report was applied"
    );
    assert!(
        matches!(program.read_event().unwrap(), Event::KeyPress(k) if k.code == crate::event::KeyCode::Char('h')),
        "already queued keys keep their decoded values"
    );
    program.read_event().unwrap();
    program.read_event().unwrap();
    program.unread_event(report);
    program.read_event().unwrap();
    assert!(!program.backspace_mode());

    writer.write_all(b"\x1b[?67;1$y").unwrap();
    program.read_event().unwrap();
    assert!(program.backspace_mode());
    writer.write_all(b"\x08").unwrap();
    assert!(
        matches!(program.read_event().unwrap(), Event::KeyPress(k) if k.code == crate::event::KeyCode::Backspace)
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
    program.read_event().unwrap();
    assert!(
        program.backspace_mode(),
        "later reports still update decoding"
    );
    assert!(
        !program.state.backspace_mode,
        "the explicit selection remains"
    );
    program.restore().unwrap();
    assert!(!program.backspace_mode());
}

#[test]
fn backspace_mode_observation_applies_only_recognized_backarrow_reports() {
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
                program
                    .observe_event(&Event::ModeReport { mode, setting })
                    .unwrap();
                let expected = if mode == Mode::BACKARROW_KEY && setting.is_recognized() {
                    setting.is_set()
                } else {
                    initial
                };
                assert_eq!(program.backspace_mode(), expected);
                assert_eq!(program.capabilities().mode(mode), Some(setting));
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
    assert_eq!(program.screen().size(), Size::new(100, 25));
    program.screen_mut().render().expect("fourth render");
    program.screen_mut().flush().expect("fourth flush");
    assert!(
        drain().contains("hello"),
        "a wider terminal must redraw the tracked contents"
    );
}

/// The default event path caches the terminal size before the application
/// ever sees the event: `read_event` runs `observe_event`, which records the
/// new size and leaves refitting to the app. `autoresize` must therefore
/// decide against the managed area, not against that cache — comparing a
/// fresh read to a cache another writer already refreshed makes the call a
/// no-op on exactly the path most applications use.
#[cfg(all(unix, not(target_os = "l4re")))]
#[test]
fn autoresize_refits_after_the_report_was_already_observed() {
    use std::os::fd::AsRawFd;

    let Some((_master, slave)) = crate::testutil::open_pty_pair() else {
        return;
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
    assert_eq!(program.screen().size(), Size::new(80, 24));

    set_size(30, 80);
    // What `read_event` does before handing the event to the application.
    program
        .observe_event(&Event::Resize(crate::terminal::Winsize {
            row: 30,
            col: 80,
            xpixel: 0,
            ypixel: 0,
        }))
        .expect("observe the in-band resize report");
    assert_eq!(
        program.window_cells(),
        Some(Size::new(80, 30)),
        "observing the report refreshes the cache"
    );

    program.autoresize().expect("autoresize after the report");
    assert_eq!(
        program.screen().size(),
        Size::new(80, 30),
        "autoresize must still refit the managed area"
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
        assert!(program.capabilities().program_status().is_none());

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
fn program_status_query_is_explicit_and_observation_records_support() {
    let buf = RefCell::new(Vec::new());
    let input = null_input();
    let terminal = Terminal::from_parts(&input, TestOut(&buf), crate::terminal::EnvList::new());
    let mut program = Program::with_render(terminal, (20, 1)).unwrap();
    program.query_capabilities(&[]).unwrap();
    assert!(!written(&buf).contains("7501"));
    buf.borrow_mut().clear();
    program.request_program_status().unwrap();
    assert_eq!(written(&buf), "\x1b]7501;?\x1b\\");
    assert!(program.capabilities().program_status().is_none());
    buf.borrow_mut().clear();
    program
        .observe_event(&Event::ProgramStatus(ProgramStatusCapabilities {
            states: vec![],
            kinds: vec![],
        }))
        .unwrap();
    assert!(program.capabilities().program_status().is_some());
    assert!(buf.borrow().is_empty());
    program
        .query_capabilities(crate::ansi::program_status::REQUEST_PROGRAM_STATUS)
        .unwrap();
    assert!(written(&buf).ends_with("\x1b]7501;?\x1b\\\x1b[c"));
}

#[test]
fn program_status_query_option_preserves_options_and_reply_observation() {
    use crate::terminal::EnvList;

    assert!(!ProgramOptions::default().query_program_status);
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
            let mut program = Program::with_render(terminal, (20, 1)).unwrap();
            program.options.query_program_status = query;
            for _ in 0..2 {
                program.query_capabilities(b"extra").unwrap();
                let output = written(&buf);
                assert_eq!(
                    output.matches("\x1b]7501;?\x1b\\").count(),
                    usize::from(query)
                );
                let suffix = if query {
                    "\x1b]7501;?\x1b\\extra\x1b[c"
                } else {
                    "extra\x1b[c"
                };
                assert!(output.ends_with(suffix));
                assert_eq!(program.options.query_program_status, query);
                buf.borrow_mut().clear();
            }
            assert!(program.capabilities().program_status().is_none());
            program
                .observe_event(&Event::ProgramStatus(ProgramStatusCapabilities {
                    states: vec![],
                    kinds: vec![],
                }))
                .unwrap();
            assert!(program.capabilities().program_status().is_some());
            assert_eq!(program.options.query_program_status, query);
            assert!(buf.borrow().is_empty());
        }
    }
}

#[test]
fn program_status_observation_replaces_both_lists() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    assert_eq!(program.capabilities().program_status(), None);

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
        program.observe_event(&event).unwrap();
        assert_eq!(
            program.capabilities().program_status(),
            Some(&ProgramStatusCapabilities { states, kinds })
        );
        assert!(buf.borrow().is_empty());
    }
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
    program.observe_event(&events[0]).unwrap();
    let caps = program.capabilities().program_status().unwrap().clone();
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
            let mut program = Program::with_render(terminal, (20, 1)).unwrap();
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
fn program_status_synchronous_read_observes_support() {
    let (reader, mut writer) = std::io::pipe().unwrap();
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test_with_input(&buf, (20, 1), reader);
    writer.write_all(b"\x1b]7501;?\x1b\\").unwrap();
    assert_eq!(
        program.read_event().unwrap(),
        Event::ProgramStatus(ProgramStatusCapabilities {
            states: ["idle", "working", "done", "blocked", "error"]
                .map(String::from)
                .to_vec(),
            kinds: ["permission", "question", "auth"]
                .map(String::from)
                .to_vec(),
        })
    );
    assert!(program.capabilities().program_status().is_some());
    assert_eq!(
        program.capabilities().program_status().unwrap().states,
        ["idle", "working", "done", "blocked", "error"]
    );
    assert_eq!(
        program.capabilities().program_status().unwrap().kinds,
        ["permission", "question", "auth"]
    );

    writer
        .write_all(b"\x1b]7501;?:states=done,paused:kinds=\x07")
        .unwrap();
    program.read_event().unwrap();
    assert_eq!(
        program.capabilities().program_status().unwrap().states,
        ["done", "paused"]
    );
    assert!(
        program
            .capabilities()
            .program_status()
            .unwrap()
            .kinds
            .is_empty()
    );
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
            let mut program = Program::with_render(terminal, (20, 1)).unwrap();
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
    for flags in [
        KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES,
        KittyKeyboardFlags::empty(),
    ] {
        let buf = RefCell::new(Vec::new());
        let mut program = Program::for_test(&buf, (20, 1));
        program.options.prefer_kitty_keyboard = Some(flags);
        program
            .observe_event(&Event::KittyKeyboardEnhancements(
                KittyKeyboardFlags::empty(),
            ))
            .unwrap();
        program.set_alt_screen(true).unwrap();
        program.set_alt_screen(false).unwrap();
        program.screen_mut().flush().unwrap();
        let out = written(&buf);
        let bits = flags.bits();
        // The departing alternate buffer also receives an empty selection.
        let expected = if flags.is_empty() { 4 } else { 3 };
        assert_eq!(out.matches(&format!("\x1b[={bits};1u")).count(), expected);
    }
}

#[test]
fn leaving_alt_screen_clears_its_keyboard_flags_before_main_selection_changes() {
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
        buf.borrow_mut().clear();
        program.reset().unwrap();
        // State preserved across reset for restore to use.
        assert_eq!(program.state.kitty_keyboard, selected);
        program.screen_mut().flush().unwrap();
        let out = written(&buf);
        let leave = out.find("\x1b[?1049l").expect("alt-program leave");
        let head = &out[..leave];
        let tail = &out[leave..];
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
        // Swap writers so only restore-side bytes land in restore_buf.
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

#[test]
fn origin_captured_from_cursor_position_reply() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));
    program.window_cells = Some(Size::new(10, 8));
    // Simulate an outstanding `CSI 6n` origin request.
    program.pending_queries.push_back(PendingQuery::Origin);
    // The reply is observed (never consumed) and captured as the origin,
    // clipped so the 3-row area stays on program in an 8-row terminal.
    program.observe_matched_cursor_reply(Position::new(2, 7));
    assert!(program.pending_queries.is_empty());
    assert_eq!(program.origin(), Position::new(2, 5));

    // A later stray CursorPosition (no request pending) is ignored.
    program
        .observe_event(&Event::CursorPosition {
            position: Position::new(0, 0),
            page: 0,
        })
        .unwrap();
    assert_eq!(program.origin(), Position::new(2, 5));
}

#[test]
fn a_burst_of_origin_requests_keeps_the_last_reply() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));
    program.window_cells = Some(Size::new(10, 20));
    // Two requests in flight, e.g. two resize reports during a window drag.
    program.request_origin().unwrap();
    program.request_origin().unwrap();
    assert_eq!(program.pending_queries.len(), 2);
    // A single flag would keep the first reply and drop the second, leaving
    // the origin at the position the drag started from.
    program.observe_matched_cursor_reply(Position::new(0, 4));
    program.observe_matched_cursor_reply(Position::new(0, 9));
    assert!(program.pending_queries.is_empty());
    assert_eq!(program.origin(), Position::new(0, 9));
}

/// An unread event was already observed on its way out, so the read path must
/// hand it back untouched. Routing it through the shared source instead would
/// spend a second in-flight request on the one reply.
#[test]
fn an_unread_event_is_not_observed_a_second_time() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));
    program.window_cells = Some(Size::new(10, 20));
    program.request_origin().unwrap();
    program.observe_matched_cursor_reply(Position::new(0, 4));
    assert!(program.pending_queries.is_empty());

    // A second request is now in flight, and the app hands the spent reply
    // back. Reading it again must not consume that request.
    program.request_origin().unwrap();
    program.unread_event(Event::CursorPosition {
        position: Position::new(0, 4),
        page: 0,
    });
    assert!(program.poll_event(Some(Duration::ZERO)).unwrap());
    assert!(matches!(
        program.read_event().unwrap(),
        Event::CursorPosition { .. }
    ));
    assert_eq!(program.pending_queries.len(), 1);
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
                    let _source = lock_source_for_mode_change(&source, &waker).unwrap();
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

/// Pixel-to-cell mapping has to scale across the whole grid. Dividing by a
/// truncated cell width reports columns past the last one whenever the pixel
/// width is not an exact multiple of the column count.
#[test]
fn mouse_pixels_map_to_cells_without_running_past_the_grid() {
    use crate::event::KeyModifiers;
    use crate::event::{Mouse, MouseButton};

    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (80, 25));
    // 1000 / 80 truncates to 12 pixels per cell, so a naive divide puts the
    // last pixel column at 83 in an 80-column grid.
    program.window_pixels = Some(Size::new(1000, 500));
    program.window_cells = Some(Size::new(80, 25));

    let at = |x, y| {
        program
            .mouse_pixels_to_cells(Mouse::new(x, y, MouseButton::Left, KeyModifiers::empty()))
            .unwrap()
    };
    assert_eq!((at(999, 499).x, at(999, 499).y), (79, 24));
    assert_eq!((at(0, 0).x, at(0, 0).y), (0, 0));
    assert_eq!(at(500, 250).x, 40);
}

/// The synchronous reads observe as the event passes through, which is why
/// applications call [`Program::observe_event`] only on the async stream.
/// Observing twice would spend two of the requests in flight on one reply.
///
/// Unix-only because it feeds real bytes through the source. The Windows
/// source reads console records, so a pipe handle is not something it can
/// ever read: `GetNumberOfConsoleInputEvents` rejects it as an invalid
/// handle. The behaviour under test is platform-independent.
#[cfg(unix)]
#[test]
fn a_synchronous_read_observes_without_a_second_call() {
    for (wire, expected_page) in [
        (b"\x1b[5;3R".as_slice(), 0),
        (b"\x1b[?5;3R", 0),
        (b"\x1b[?5;3;2R", 2),
    ] {
        let (reader, mut writer) = std::io::pipe().unwrap();
        let buf = RefCell::new(Vec::new());
        let mut program = Program::for_test_with_input(&buf, (10, 3), reader);
        program.window_cells = Some(Size::new(10, 20));
        program.request_origin().unwrap();

        writer.write_all(wire).unwrap();

        let ev = program.read_event().unwrap();
        assert!(
            matches!(ev, Event::CursorPosition { position, page }
                if position == Position::new(2, 4) && page == expected_page),
            "{ev:?}"
        );
        // No observe_event call here on purpose.
        assert!(
            program.pending_queries.is_empty(),
            "the read did not observe"
        );
        assert_eq!(program.origin(), Position::new(2, 4));

        writer.write_all(b"\x1b[1;2R").unwrap();
        let next = program.read_event().unwrap();
        let key = match &next {
            Event::Multi(events) => events.iter().find_map(Event::as_key),
            event => event.as_key(),
        };
        assert!(
            matches!(key, Some(key)
                if key.code == crate::event::KeyCode::F(3)
                    && key.modifiers == crate::event::KeyModifiers::SHIFT),
            "{next:?}"
        );
    }
}

#[test]
fn clip_origin_keeps_area_on_screen() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));
    program.window_cells = Some(Size::new(10, 8));
    // A 3-row area in an 8-row terminal can start no lower than row 5.
    assert_eq!(
        program.clip_origin(Position::new(2, 7)),
        Position::new(2, 5)
    );
    // Within bounds is left untouched.
    assert_eq!(
        program.clip_origin(Position::new(2, 4)),
        Position::new(2, 4)
    );
    // An area at least as tall as the terminal pins to the top.
    program.window_cells = Some(Size::new(10, 3));
    assert_eq!(
        program.clip_origin(Position::new(0, 6)),
        Position::new(0, 0)
    );
}

/// The purity guarantee: observing an event records, it never queries. A
/// resize used to fire `CSI 14 t` and `CSI 6n` from inside the read loop.
#[test]
fn observing_a_resize_records_the_size_without_writing() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));
    program.enable_mouse(MouseTracking::empty()).unwrap();
    buf.borrow_mut().clear();

    let ws = crate::terminal::Winsize {
        col: 40,
        row: 12,
        xpixel: 0,
        ypixel: 0,
    };
    program.observe_event(&Event::Resize(ws)).unwrap();

    assert_eq!(program.window_cells, Some(Size::new(40, 12)));
    assert!(program.pending_queries.is_empty());
    assert!(written(&buf).is_empty(), "{:?}", written(&buf));
}

/// Enabling the mouse sets modes and nothing else; the origin is the caller's
/// to request.
#[test]
fn enabling_the_mouse_does_not_query_the_origin() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));
    program.enable_mouse(MouseTracking::empty()).unwrap();
    assert!(program.pending_queries.is_empty());
    assert!(!written(&buf).contains("\x1b[6n"), "{:?}", written(&buf));
}

#[test]
fn request_origin_parks_the_cursor_and_asks_where_it_landed() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));
    program.window_cells = Some(Size::new(10, 20));
    program.request_origin().unwrap();

    let out = written(&buf);
    assert!(out.ends_with("\x1b[6n"), "{out:?}");
    assert_eq!(program.pending_queries.len(), 1);

    // The reply is captured as the origin, and observing stays pure.
    buf.borrow_mut().clear();
    program.observe_matched_cursor_reply(Position::new(2, 5));
    assert_eq!(program.origin(), Position::new(2, 5));
    assert!(program.pending_queries.is_empty());
    assert!(written(&buf).is_empty());
}

#[test]
fn request_origin_is_a_no_op_in_fullscreen() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));
    program.screen_mut().set_fullscreen(true);
    program.request_origin().unwrap();
    assert!(program.pending_queries.is_empty());
    assert!(written(&buf).is_empty(), "{:?}", written(&buf));
}

/// `ProgramOptions` is where an application says how it wants the ambiguous
/// legacy keys read, and the decoder behind the source is the only thing
/// that can act on it. Taking the options is what carries it there.
///
/// This drives a real pty because `init_with` enters raw mode and sizes
/// itself from the terminal, so there is no reaching it otherwise.
#[cfg(all(unix, not(target_os = "l4re")))]
#[test]
fn init_carries_the_legacy_key_choice_to_the_decoder() {
    use crate::event::DecoderFlags;

    // The master must outlive the slave, so bind it for the whole test.
    let Some((_master, slave)) = crate::testutil::open_pty_pair() else {
        return;
    };
    let term = crate::terminal::Terminal::new(&slave, &slave, crate::terminal::EnvList::new());
    let mut program = Program::new(term).expect("Program::new over a pty slave");
    assert!(
        program.source.lock().unwrap().decoder_flags().is_empty(),
        "each byte reads as the named key until an application says otherwise"
    );

    program
        .init_with(ProgramOptions {
            legacy_keys: DecoderFlags::CTRL_M,
            ..ProgramOptions::default()
        })
        .expect("init over a pty slave");

    assert_eq!(
        program.source.lock().unwrap().decoder_flags(),
        DecoderFlags::CTRL_M
    );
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
        let mut program = Program::new(terminal).expect("program over a pty");
        program
            .init_with(ProgramOptions {
                color_profile: profile,
                ..ProgramOptions::default()
            })
            .expect("init over a pty");
        assert_eq!(program.screen().color_profile(), expected);
        program.finish().expect("restore terminal");
    }
}

#[test]
fn color_profile_override_applies_to_redirected_output() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));
    program.options.color_profile = Some(Profile::TrueColor);
    program.apply_color_profile(false);
    assert_eq!(program.screen().color_profile(), Profile::TrueColor);
    program.options.color_profile = None;
    program.apply_color_profile(false);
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
    program
        .init_with(ProgramOptions::default())
        .expect("init over a pty slave");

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
        let mut program = Program::with_render(terminal, (80, 24)).unwrap();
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
            program.init_with(ProgramOptions::default()).expect("init");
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
            program.init_with(ProgramOptions::default()).expect("init");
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
fn prefer_grapheme_clusters_enables_the_mode_when_the_terminal_reports_it() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    assert!(program.options.prefer_grapheme_clusters);
    assert!(!program.screen().grapheme_clusters());

    program
        .observe_event(&Event::ModeReport {
            mode: crate::ansi::mode::Mode::UNICODE_CORE,
            setting: crate::ansi::mode::ModeSetting::Reset,
        })
        .unwrap();
    program.screen_mut().flush().unwrap();

    assert!(
        program
            .capabilities()
            .supports(crate::ansi::mode::Mode::UNICODE_CORE)
    );
    // The render property follows, so the screen measures the way the
    // terminal now does.
    assert!(program.screen().grapheme_clusters());
    assert!(written(&buf).contains("\x1b[?2027h"));
}

#[test]
fn prefer_in_band_resize_enables_the_mode_when_the_terminal_reports_it() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    assert!(program.options.prefer_in_band_resize);

    program
        .observe_event(&Event::ModeReport {
            mode: crate::ansi::mode::Mode::IN_BAND_RESIZE,
            setting: crate::ansi::mode::ModeSetting::Reset,
        })
        .unwrap();
    program.screen_mut().flush().unwrap();

    assert!(
        program
            .capabilities()
            .supports(crate::ansi::mode::Mode::IN_BAND_RESIZE)
    );
    assert!(program.state.in_band_resize);
    assert!(written(&buf).contains("\x1b[?2048h"));
}

#[test]
fn prefer_flags_off_records_the_capability_without_emitting() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    program.options.prefer_grapheme_clusters = false;
    program.options.prefer_in_band_resize = false;

    for mode in [
        crate::ansi::mode::Mode::UNICODE_CORE,
        crate::ansi::mode::Mode::IN_BAND_RESIZE,
    ] {
        program
            .observe_event(&Event::ModeReport {
                mode,
                setting: crate::ansi::mode::ModeSetting::Reset,
            })
            .unwrap();
    }
    program.screen_mut().flush().unwrap();

    // Detection still records the capability; only the adoption is opt-out.
    assert!(
        program
            .capabilities()
            .supports(crate::ansi::mode::Mode::UNICODE_CORE)
    );
    assert!(
        program
            .capabilities()
            .supports(crate::ansi::mode::Mode::IN_BAND_RESIZE)
    );
    assert!(!program.screen().grapheme_clusters());
    assert!(!program.state.in_band_resize);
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
fn a_repeated_mode_report_does_not_re_emit_the_mode() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    for _ in 0..3 {
        for mode in [
            crate::ansi::mode::Mode::UNICODE_CORE,
            crate::ansi::mode::Mode::IN_BAND_RESIZE,
        ] {
            program
                .observe_event(&Event::ModeReport {
                    mode,
                    setting: crate::ansi::mode::ModeSetting::Reset,
                })
                .unwrap();
        }
    }
    program.screen_mut().flush().unwrap();

    let out = written(&buf);
    assert_eq!(out.matches("\x1b[?2027h").count(), 1, "{out:?}");
    assert_eq!(out.matches("\x1b[?2048h").count(), 1, "{out:?}");
}

#[test]
fn an_unavailable_mode_report_enables_nothing() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    for mode in [
        crate::ansi::mode::Mode::UNICODE_CORE,
        crate::ansi::mode::Mode::IN_BAND_RESIZE,
    ] {
        program
            .observe_event(&Event::ModeReport {
                mode,
                setting: crate::ansi::mode::ModeSetting::NotRecognized,
            })
            .unwrap();
    }
    program.screen_mut().flush().unwrap();

    assert!(
        !program
            .capabilities()
            .supports(crate::ansi::mode::Mode::UNICODE_CORE)
    );
    assert!(
        !program
            .capabilities()
            .supports(crate::ansi::mode::Mode::IN_BAND_RESIZE)
    );
    assert!(!program.screen().grapheme_clusters());
    let out = written(&buf);
    assert!(!out.contains("2027h") && !out.contains("2048h"), "{out:?}");
}

#[test]
fn a_preferred_mode_enabled_by_discovery_is_undone_by_reset() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    for mode in [
        crate::ansi::mode::Mode::UNICODE_CORE,
        crate::ansi::mode::Mode::IN_BAND_RESIZE,
    ] {
        program
            .observe_event(&Event::ModeReport {
                mode,
                setting: crate::ansi::mode::ModeSetting::Reset,
            })
            .unwrap();
    }
    buf.borrow_mut().clear();

    // Discovery goes through the same emit path as an explicit call, so the
    // emitted-mode record covers it and teardown undoes it.
    program.reset().unwrap();
    program.screen_mut().flush().unwrap();
    let out = written(&buf);
    assert!(out.contains("\x1b[?2027l"), "{out:?}");
    assert!(out.contains("\x1b[?2048l"), "{out:?}");
}

#[test]
fn capabilities_keep_the_reported_mode_setting_not_just_availability() {
    use crate::ansi::mode::{Mode, ModeSetting};

    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    for (mode, setting) in [
        (Mode::SYNCHRONIZED_OUTPUT, ModeSetting::PermanentlySet),
        (Mode::MOUSE_SGR_PIXEL, ModeSetting::Reset),
        (Mode::COLUMN_132, ModeSetting::NotRecognized),
    ] {
        program
            .observe_event(&Event::ModeReport { mode, setting })
            .unwrap();
    }

    let caps = program.capabilities();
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

    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    // Nothing in the program special-cases DECCKM; it is still recorded, so
    // an app can query any mode it asked about.
    program
        .observe_event(&Event::ModeReport {
            mode: Mode::CURSOR_KEYS,
            setting: ModeSetting::Set,
        })
        .unwrap();

    assert_eq!(
        program.capabilities().mode(Mode::CURSOR_KEYS),
        Some(ModeSetting::Set)
    );
}

#[test]
fn capabilities_keep_the_raw_primary_da_attributes() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    program
        .observe_event(&Event::PrimaryDeviceAttributes(vec![
            Some(62),
            Some(4),
            None,
            Some(52),
        ]))
        .unwrap();

    let caps = program.capabilities();
    // 62 is the VT220 service class; 4 and 52 are the capabilities.
    assert_eq!(
        caps.primary_device_attributes(),
        Some([Some(62), Some(4), None, Some(52)].as_slice())
    );
}

#[test]
fn primary_device_attributes_are_none_until_the_terminal_answers() {
    let buf = RefCell::new(Vec::new());
    let program = Program::for_test(&buf, (20, 1));
    let caps = program.capabilities();
    assert_eq!(caps.primary_device_attributes(), None);
    assert_eq!(caps.kitty_keyboard(), None);
    assert_eq!(caps.modify_other_keys(), None);
    assert_eq!(caps.terminal_name(), None);
    assert!(caps.termcap_reports().is_empty());
}

#[test]
fn capabilities_keep_the_reported_kitty_flags_and_modify_other_keys() {
    use crate::ansi::kitty::KittyKeyboardFlags;

    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    let flags =
        KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES | KittyKeyboardFlags::REPORT_EVENT_TYPES;
    program
        .observe_event(&Event::KittyKeyboardEnhancements(flags))
        .unwrap();
    program
        .observe_event(&Event::ModifyOtherKeys(
            crate::event::ModifyOtherKeysMode::Mode2,
        ))
        .unwrap();

    let caps = program.capabilities();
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

    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    program
        .observe_event(&Event::KittyKeyboardEnhancements(
            KittyKeyboardFlags::empty(),
        ))
        .unwrap();

    // Some(empty) means "supported, nothing enabled"; None would mean silence.
    assert_eq!(
        program.capabilities().kitty_keyboard(),
        Some(KittyKeyboardFlags::empty())
    );
    assert_eq!(written(&buf), "\x1b[=1;1u");
}

#[test]
fn kitty_preferences_wait_for_support_and_apply_once_without_changing_options() {
    let flags =
        KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES | KittyKeyboardFlags::REPORT_EVENT_TYPES;
    for (preference, expected) in [
        (None, ""),
        (Some(KittyKeyboardFlags::empty()), "\x1b[=0;1u"),
        (Some(flags), "\x1b[=3;1u"),
    ] {
        let buf = RefCell::new(Vec::new());
        let mut program = Program::for_test(&buf, (20, 1));
        program.options.prefer_kitty_keyboard = preference;
        program.request_kitty_keyboard().unwrap();
        assert!(!written(&buf).contains("\x1b[="));
        buf.borrow_mut().clear();

        for reported in [
            KittyKeyboardFlags::empty(),
            KittyKeyboardFlags::REPORT_ALTERNATE_KEYS,
        ] {
            program
                .observe_event(&Event::KittyKeyboardEnhancements(reported))
                .unwrap();
            assert_eq!(written(&buf), expected);
            assert_eq!(program.capabilities().kitty_keyboard(), Some(reported));
            assert_eq!(program.options.prefer_kitty_keyboard, preference);
        }
    }
}

#[test]
fn explicit_kitty_keyboard_choices_take_precedence_over_discovery() {
    for choice in [None, Some(KittyKeyboardFlags::REPORT_ALTERNATE_KEYS)] {
        let buf = RefCell::new(Vec::new());
        let mut program = Program::for_test(&buf, (20, 1));
        program.set_kitty_keyboard(choice).unwrap();
        buf.borrow_mut().clear();
        program
            .observe_event(&Event::KittyKeyboardEnhancements(
                KittyKeyboardFlags::empty(),
            ))
            .unwrap();
        assert_eq!(written(&buf), "");
    }
}

#[test]
fn tracked_snapshots_separate_owned_choices_reports_and_screen_properties() {
    use crate::ansi::mode::{Mode, ModeSetting};

    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    let untouched = program.state().clone();
    assert_eq!(untouched.mouse(), None);
    assert_eq!(untouched.kitty_keyboard(), None);
    assert_eq!(untouched.modify_other_keys(), None);
    assert_eq!(untouched.mode(Mode::IN_BAND_RESIZE), None);
    assert!(untouched.cursor_visible());
    assert!(!untouched.alt_screen());
    assert!(buf.borrow().is_empty());

    program.disable_mouse().unwrap();
    program.set_kitty_keyboard(None).unwrap();
    program
        .set_modify_other_keys(crate::event::ModifyOtherKeysMode::Disabled)
        .unwrap();
    program.disable_in_band_resize().unwrap();
    program.set_backspace_mode(false).unwrap();
    program.enable_bracketed_paste().unwrap();
    program.enable_focus_events().unwrap();
    program.enable_color_scheme_updates().unwrap();
    program.enable_visibility_reports().unwrap();
    program.hide_cursor().unwrap();
    program.enter_alt_screen().unwrap();
    program
        .set_cursor_style(crate::ansi::cursor::CursorShape::Bar, false)
        .unwrap();
    program.set_cursor_color(Color::rgb(10, 20, 30)).unwrap();
    program.set_window_title("first title").unwrap();
    let selected = program.state().clone();
    assert_eq!(selected.mouse(), Some(None));
    assert_eq!(selected.kitty_keyboard(), Some(KittyKeyboardFlags::empty()));
    assert_eq!(
        selected.modify_other_keys(),
        Some(crate::event::ModifyOtherKeysMode::Disabled)
    );
    for (mode, expected) in [
        (Mode::IN_BAND_RESIZE, false),
        (Mode::BACKARROW_KEY, false),
        (Mode::BRACKETED_PASTE, true),
        (Mode::FOCUS, true),
        (Mode::LIGHT_DARK, true),
        (Mode::VISIBILITY_REPORTS, true),
        (Mode::CURSOR_VISIBLE, false),
        (Mode::ALT_SCREEN_SAVE_CURSOR, true),
    ] {
        assert_eq!(selected.mode(mode), Some(expected));
    }
    assert_eq!(
        selected.cursor_style(),
        crate::ansi::cursor::CursorStyle::new(crate::ansi::cursor::CursorShape::Bar, false)
    );
    assert_eq!(selected.cursor_color(), Some(Color::rgb(10, 20, 30)));
    assert!(!selected.cursor_visible());
    assert!(selected.alt_screen());
    assert_eq!(selected.window_title(), Some("first title"));

    // Late and duplicate replies remain observations, not new choices.
    for _ in 0..2 {
        program
            .observe_event(&Event::KittyKeyboardEnhancements(
                KittyKeyboardFlags::REPORT_ALTERNATE_KEYS,
            ))
            .unwrap();
        program
            .observe_event(&Event::ModeReport {
                mode: Mode::IN_BAND_RESIZE,
                setting: ModeSetting::Reset,
            })
            .unwrap();
    }
    let reports = program.capabilities().clone();
    assert_eq!(program.state(), &selected);
    assert_eq!(reports.mode(Mode::IN_BAND_RESIZE), Some(ModeSetting::Reset));
    assert_eq!(
        reports.kitty_keyboard(),
        Some(KittyKeyboardFlags::REPORT_ALTERNATE_KEYS)
    );
    assert!(program.options.prefer_in_band_resize);
    assert_eq!(
        program.options.prefer_kitty_keyboard,
        Some(KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES)
    );

    program.reset().unwrap();
    assert_eq!(program.state(), &selected);
    program.restore().unwrap();
    assert_eq!(program.state(), &selected);
    program.enable_mouse(MouseTracking::empty()).unwrap();
    program.set_window_title("second title").unwrap();
    program.screen_mut().set_cursor_visible(true);
    assert!(!program.state().cursor_visible());
    assert_eq!(selected.mouse(), Some(None));
    assert_eq!(selected.window_title(), Some("first title"));
    assert_eq!(untouched.window_title(), None);
    assert_eq!(program.state().mouse(), Some(Some(MouseTracking::empty())));
    assert_eq!(reports, *program.capabilities());
    buf.borrow_mut().clear();
    let _state: &super::State = program.state();
    assert!(buf.borrow().is_empty(), "inspection must not emit queries");
}

#[test]
fn synchronized_output_discovery_preserves_selected_state() {
    use crate::ansi::mode::{Mode, ModeSetting};

    for preferred in [false, true] {
        let buf = RefCell::new(Vec::new());
        let mut program = Program::for_test(&buf, (20, 1));
        program.options.prefer_synchronized_output = preferred;
        program.screen_mut().set_synchronized_output(false);
        let selected = program.state().clone();

        program
            .observe_event(&Event::ModeReport {
                mode: Mode::SYNCHRONIZED_OUTPUT,
                setting: ModeSetting::Set,
            })
            .unwrap();
        assert_eq!(program.state(), &selected);
        assert_eq!(program.screen().synchronized_output(), preferred);
        assert_eq!(
            program.capabilities().mode(Mode::SYNCHRONIZED_OUTPUT),
            Some(ModeSetting::Set)
        );

        program.screen_mut().set_synchronized_output(false);
        for setting in [
            ModeSetting::Set,
            ModeSetting::NotRecognized,
            ModeSetting::Set,
        ] {
            program
                .observe_event(&Event::ModeReport {
                    mode: Mode::SYNCHRONIZED_OUTPUT,
                    setting,
                })
                .unwrap();
        }
        assert_eq!(program.state(), &selected);
        assert!(!program.screen().synchronized_output());
        assert_eq!(program.options.prefer_synchronized_output, preferred);
        assert!(buf.borrow().is_empty());
    }
}

#[test]
fn a_disabled_modify_other_keys_reply_still_proves_support() {
    use crate::event::ModifyOtherKeysMode;

    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    program
        .observe_event(&Event::ModifyOtherKeys(ModifyOtherKeysMode::Disabled))
        .unwrap();

    // The old bool could not say this: answering "disabled" proves the
    // terminal knows the feature, which is not the same as never answering.
    assert_eq!(
        program.capabilities().modify_other_keys(),
        Some(ModifyOtherKeysMode::Disabled)
    );
}

#[test]
fn the_terminal_name_lands_in_capabilities() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    program
        .observe_event(&Event::TerminalName("XTerm(380)".to_string()))
        .unwrap();

    assert_eq!(program.capabilities().terminal_name(), Some("XTerm(380)"));
    // The Program shorthand reads the same storage.
    assert_eq!(program.terminal_name(), Some("XTerm(380)"));
}

#[test]
fn a_later_mode_report_replaces_an_earlier_one() {
    use crate::ansi::mode::{Mode, ModeSetting};

    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (20, 1));
    for setting in [ModeSetting::Reset, ModeSetting::Set] {
        program
            .observe_event(&Event::ModeReport {
                mode: Mode::MOUSE_ANY,
                setting,
            })
            .unwrap();
    }

    assert_eq!(
        program.capabilities().mode(Mode::MOUSE_ANY),
        Some(ModeSetting::Set)
    );
    assert_eq!(program.capabilities().modes().len(), 1);
}

#[test]
fn capabilities_keep_the_raw_secondary_and_tertiary_device_attributes() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));

    program
        .observe_event(&Event::SecondaryDeviceAttributes(vec![
            Some(0),
            Some(95),
            None,
        ]))
        .unwrap();
    program
        .observe_event(&Event::TertiaryDeviceAttributes("00000000".to_string()))
        .unwrap();

    let caps = program.capabilities();
    assert_eq!(
        caps.secondary_device_attributes(),
        Some(&[Some(0), Some(95), None][..]),
        "DA2 is reported unparsed, empty parameters included"
    );
    assert_eq!(caps.tertiary_device_attributes(), Some("00000000"));
}

#[test]
fn capabilities_record_the_terminals_own_colors_not_the_overrides() {
    use crate::color::Color;

    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));

    let reported = Color::Rgb(0x1e, 0x1e, 0x2e);
    program
        .observe_event(&Event::BackgroundColor(reported))
        .unwrap();
    program
        .observe_event(&Event::ForegroundColor(Color::Rgb(0xcd, 0xd6, 0xf4)))
        .unwrap();
    program
        .observe_event(&Event::CursorColor(Color::Rgb(0xf5, 0xe0, 0xdc)))
        .unwrap();
    program
        .observe_event(&Event::PaletteColor {
            index: 4,
            color: Color::Rgb(0, 0, 0xff),
        })
        .unwrap();

    // Overriding the background must not rewrite what the terminal reported:
    // one is what we told it, the other is what it told us.
    program
        .set_background_color(Color::Rgb(0xff, 0, 0))
        .unwrap();

    let caps = program.capabilities();
    assert_eq!(caps.background_color(), Some(reported));
    assert_eq!(caps.foreground_color(), Some(Color::Rgb(0xcd, 0xd6, 0xf4)));
    assert_eq!(caps.cursor_color(), Some(Color::Rgb(0xf5, 0xe0, 0xdc)));
    assert_eq!(caps.palette_color(4), Some(Color::Rgb(0, 0, 0xff)));
    assert_eq!(caps.palette_color(5), None);
}

#[test]
fn capabilities_track_the_latest_color_scheme() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));

    assert_eq!(program.capabilities().color_scheme(), None);
    program
        .observe_event(&Event::ColorScheme(crate::event::ColorScheme::Dark))
        .unwrap();
    assert_eq!(
        program.capabilities().color_scheme(),
        Some(crate::event::ColorScheme::Dark)
    );
    // Mode 2031 keeps reporting as the user toggles the scheme.
    program
        .observe_event(&Event::ColorScheme(crate::event::ColorScheme::Light))
        .unwrap();
    assert_eq!(
        program.capabilities().color_scheme(),
        Some(crate::event::ColorScheme::Light)
    );
}

#[test]
fn capabilities_keep_termcap_values_and_distinguish_a_no_from_silence() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));

    program
        .observe_event(&Event::Termcap {
            recognized: true,
            entries: vec![
                ("TN".to_string(), Some("xterm".to_string())),
                ("Co".to_string(), Some("256".to_string())),
                ("kb".to_string(), None),
                // A value carrying the wire delimiters, which is ordinary:
                // xterm-256color's kf13 is "\E[1;2P".
                ("kf13".to_string(), Some("\x1b[1;2P".to_string())),
            ],
        })
        .unwrap();
    program
        .observe_event(&Event::Termcap {
            recognized: false,
            entries: vec![("RGB".to_string(), None)],
        })
        .unwrap();

    let caps = program.capabilities();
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
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (80, 24));
    let before = program.capabilities().clone();

    for report in [
        SettingReport::Raw("0;1m".into()),
        SettingReport::Raw(">4;2m".into()),
        SettingReport::Unrecognized,
    ] {
        program
            .observe_event(&Event::SettingReport(report))
            .unwrap();
    }

    // Which setting a DECRPSS reply is about lives in the DECRQSS request,
    // not in the reply: an unrecognized reply names nothing at all, and a
    // success runs the control function together with its parameters. The
    // request is the caller's, so the reply reaches the caller untouched and
    // nothing here tries to file it.
    assert_eq!(program.capabilities(), &before);
}

#[test]
fn a_truecolor_termcap_reply_upgrades_the_color_profile() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));
    program.options.color_profile = Some(Profile::Ansi256);
    program.apply_color_profile(true);

    program
        .observe_event(&Event::Termcap {
            recognized: true,
            entries: vec![("Tc".to_string(), None)],
        })
        .unwrap();

    assert!(program.capabilities().supports_termcap("Tc"));
    assert_eq!(program.screen().color_profile(), Profile::TrueColor);
}

#[test]
fn a_kitty_graphics_response_records_graphics_support() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));

    assert!(!program.capabilities().kitty_graphics());
    program
        .observe_event(&Event::KittyGraphics {
            options: vec![("i".to_string(), "1".to_string())],
            payload: b"OK".to_vec(),
        })
        .unwrap();
    assert!(program.capabilities().kitty_graphics());
}

#[test]
#[cfg(unix)]
fn drag_drop_support_is_observed_without_consuming_the_reply() {
    let buf = RefCell::new(Vec::new());
    let (reader, mut writer) = std::io::pipe().unwrap();
    let terminal = Terminal::from_parts(&reader, TestOut(&buf), crate::terminal::EnvList::new());
    let mut program = Program::with_render(terminal, (10, 3)).unwrap();
    assert!(!program.capabilities().drag_drop());
    writer.write_all(b"\x1b]72;t=m;x\x1b\\").unwrap();
    assert!(matches!(
        program.read_event().unwrap(),
        Event::DragDrop { .. }
    ));
    assert!(!program.capabilities().drag_drop());
    program
        .query_capabilities(crate::ansi::drag_drop::REQUEST_DRAG_DROP)
        .unwrap();
    assert!(buf.borrow().ends_with(b"\x1b]72;t=q\x1b\\\x1b[c"));
    writer
        .write_all(b"\x1b]72;t=q:i=42;future=1\x1b\\")
        .unwrap();
    assert_eq!(
        program.read_event().unwrap(),
        Event::DragDrop {
            options: vec![("t".into(), "q".into()), ("i".into(), "42".into())],
            payload: b"future=1".to_vec(),
        }
    );
    assert!(program.capabilities().drag_drop());
}

#[test]
fn a_reported_cell_size_beats_dividing_the_window_sizes() {
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (10, 3));

    assert_eq!(program.cell_pixels(), None);

    // Padding around the grid makes the quotient (8x16) understate the cell.
    program
        .observe_event(&Event::WindowCellSize {
            width: 10,
            height: 4,
        })
        .unwrap();
    program
        .observe_event(&Event::WindowPixelSize {
            width: 84,
            height: 68,
        })
        .unwrap();
    assert_eq!(program.cell_pixels(), Some(Size::new(8, 17)));

    program
        .observe_event(&Event::CellPixelSize {
            width: 8,
            height: 16,
        })
        .unwrap();
    assert_eq!(
        program.cell_pixels(),
        Some(Size::new(8, 16)),
        "the terminal's own reply wins over the derived approximation"
    );

    let mouse = crate::event::Mouse::new(
        24,
        32,
        crate::event::MouseButton::Left,
        crate::event::KeyModifiers::empty(),
    );
    let cells = program.mouse_pixels_to_cells(mouse).unwrap();
    assert_eq!((cells.x, cells.y), (3, 2));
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
    program.observe_event(&report).unwrap();
    assert!(program.state.grapheme_clusters, "adopted on discovery");

    program.disable_grapheme_clusters().unwrap();
    buf.borrow_mut().clear();

    // A second query, or a mode the app asks about itself, reports again.
    program.observe_event(&report).unwrap();
    assert!(
        !program.state.grapheme_clusters,
        "the explicit disable must stand"
    );
    assert!(
        written(&buf).is_empty(),
        "and nothing may be written behind the app's back"
    );
    // Observing is not configuring. Adoption is remembered in the recorded
    // capability, so the caller's options read back exactly as written.
    assert!(
        program.options.prefer_grapheme_clusters,
        "observing must not rewrite the caller's options"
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
    // Synchronized output has no mode to emit, so it is opted out of through
    // the options rather than a setter.
    program.options.prefer_synchronized_output = false;
    program.screen_mut().set_synchronized_output(false);
    buf.borrow_mut().clear();

    for mode in [
        Mode::UNICODE_CORE,
        Mode::IN_BAND_RESIZE,
        Mode::SYNCHRONIZED_OUTPUT,
    ] {
        program
            .observe_event(&Event::ModeReport {
                mode,
                setting: ModeSetting::Set,
            })
            .unwrap();
    }
    program.screen_mut().flush().unwrap();

    let out = written(&buf);
    assert!(out.is_empty(), "wrote behind the app's back: {out:?}");
    assert!(!program.state.grapheme_clusters);
    assert!(!program.state.in_band_resize);
    assert!(!program.screen().synchronized_output());
    // The reports are still recorded: refusing to adopt is not refusing to
    // listen.
    assert!(program.capabilities().supports(Mode::UNICODE_CORE));
    assert!(program.capabilities().supports(Mode::SYNCHRONIZED_OUTPUT));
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

/// Visibility support needs no capability field of its own: the mode is
/// probed at init like any other, and `supports` answers from the report.
#[test]
fn visibility_support_comes_from_the_generic_mode_report() {
    use crate::ansi::mode::{Mode, ModeSetting};
    let buf = RefCell::new(Vec::new());
    let mut program = Program::for_test(&buf, (80, 24));
    assert!(!program.capabilities().supports(Mode::VISIBILITY_REPORTS));

    program
        .observe_event(&Event::ModeReport {
            mode: Mode::VISIBILITY_REPORTS,
            setting: ModeSetting::Reset,
        })
        .unwrap();
    assert!(program.capabilities().supports(Mode::VISIBILITY_REPORTS));

    // A DECRPM Ps of 0 or 4 means the terminal does not have the mode.
    for setting in [ModeSetting::NotRecognized, ModeSetting::PermanentlyReset] {
        let buf = RefCell::new(Vec::new());
        let mut program = Program::for_test(&buf, (80, 24));
        program
            .observe_event(&Event::ModeReport {
                mode: Mode::VISIBILITY_REPORTS,
                setting,
            })
            .unwrap();
        assert!(
            !program.capabilities().supports(Mode::VISIBILITY_REPORTS),
            "{setting:?} must not count as support"
        );
    }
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
