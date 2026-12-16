//! Native ConPTY input regressions, run by the Windows CI test matrix.
//! Run with `cargo test -p uncurses --test windows_conpty -- --nocapture`.

#![cfg(windows)]

use std::ffi::c_void;
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use uncurses::event::{
    DecoderFlags, Event, EventSource, Input, KeyCode, KeyModifiers, MouseButton,
};
use uncurses::program::{MouseTracking, Program, ProgramOptions};
use uncurses::terminal::{Terminal, TtyInput, TtyOutput};
use windows_sys::Win32::Foundation::{ERROR_INVALID_HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Console::{
    COORD, ClosePseudoConsole, CreatePseudoConsole, ENABLE_EXTENDED_FLAGS, ENABLE_MOUSE_INPUT,
    ENABLE_QUICK_EDIT_MODE, ENABLE_VIRTUAL_TERMINAL_INPUT, FlushConsoleInputBuffer, GetConsoleCP,
    GetConsoleMode, HPCON, INPUT_RECORD, KEY_EVENT, SetConsoleCP, SetConsoleMode,
    SetConsoleOutputCP, WINDOW_BUFFER_SIZE_EVENT, WriteConsoleInputW,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    GetExitCodeProcess, InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
    PROCESS_INFORMATION, STARTUPINFOEXW, UpdateProcThreadAttribute, WaitForSingleObject,
};

const TIMEOUT: Duration = Duration::from_secs(20);
const INPUT: &[u8] = b"caf\xc3\xa9 \xf0\x9f\x9a\x80 x";
const INPUT_MARKERS: &[&str] = &["CONPTY_READY_INIT", "CONPTY_READY_RESUME"];

struct PseudoConsole(HPCON);

impl Drop for PseudoConsole {
    fn drop(&mut self) {
        unsafe { ClosePseudoConsole(self.0) };
    }
}

struct AttributeList(Vec<usize>);

impl Drop for AttributeList {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.0.as_mut_ptr().cast()) };
    }
}

fn wait_for_output(output: &Receiver<Vec<u8>>, transcript: &mut Vec<u8>, marker: &[u8]) {
    let deadline = Instant::now() + TIMEOUT;
    while !transcript.windows(marker.len()).any(|part| part == marker) {
        let chunk = output
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|err| {
                panic!(
                    "wait for {}: {err}\nConPTY output:\n{}",
                    String::from_utf8_lossy(marker),
                    String::from_utf8_lossy(transcript)
                )
            });
        transcript.extend_from_slice(&chunk);
    }
}

fn run_conpty(child_test: &str, input_markers: &[&str]) {
    run_conpty_with_input(child_test, input_markers, INPUT);
}

fn run_conpty_with_input(child_test: &str, input_markers: &[&str], input: &[u8]) -> Vec<u8> {
    let (input_read, mut input_write) = io::pipe().unwrap();
    let (mut output_read, output_write) = io::pipe().unwrap();
    let mut console = 0;
    let result = unsafe {
        CreatePseudoConsole(
            COORD { X: 120, Y: 36 },
            input_read.as_raw_handle(),
            output_write.as_raw_handle(),
            0,
            &mut console,
        )
    };
    assert_eq!(result, 0, "CreatePseudoConsole: HRESULT {result:#x}");
    let console = PseudoConsole(console);

    let (sender, output) = mpsc::channel();
    let reader = std::thread::spawn(move || -> io::Result<()> {
        let mut buf = [0; 4096];
        loop {
            let count = output_read.read(&mut buf)?;
            if count == 0 {
                return Ok(());
            }
            // Keep the pipe drained during cleanup even if the receiver closes.
            let _ = sender.send(buf[..count].to_vec());
        }
    });

    let mut bytes = 0;
    unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes) };
    assert_ne!(
        bytes,
        0,
        "attribute list size: {}",
        io::Error::last_os_error()
    );
    let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
    assert_ne!(
        unsafe { InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 1, 0, &mut bytes) },
        0,
        "InitializeProcThreadAttributeList: {}",
        io::Error::last_os_error()
    );
    let mut attributes = AttributeList(storage);
    assert_ne!(
        unsafe {
            UpdateProcThreadAttribute(
                attributes.0.as_mut_ptr().cast(),
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                console.0 as *const c_void,
                size_of::<HPCON>(),
                null_mut(),
                null(),
            )
        },
        0,
        "UpdateProcThreadAttribute: {}",
        io::Error::last_os_error()
    );

    let exe = std::env::current_exe().unwrap();
    let application: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
    let mut command: Vec<u16> = format!(
        "\"{}\" --exact {child_test} --ignored --nocapture --test-threads=1",
        exe.display()
    )
    .encode_utf16()
    .chain([0])
    .collect();
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.lpAttributeList = attributes.0.as_mut_ptr().cast();
    let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    assert_ne!(
        unsafe {
            CreateProcessW(
                application.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT,
                null(),
                null(),
                &startup.StartupInfo,
                &mut info,
            )
        },
        0,
        "CreateProcessW: {}",
        io::Error::last_os_error()
    );
    let process = unsafe { OwnedHandle::from_raw_handle(info.hProcess) };
    drop(unsafe { OwnedHandle::from_raw_handle(info.hThread) });
    drop(attributes);
    drop(input_read);
    drop(output_write);

    let mut transcript = Vec::new();
    for marker in input_markers {
        wait_for_output(&output, &mut transcript, marker.as_bytes());
        input_write.write_all(input).unwrap();
    }
    wait_for_output(&output, &mut transcript, b"CONPTY_INPUT_PASS");
    assert_eq!(
        unsafe { WaitForSingleObject(process.as_raw_handle(), TIMEOUT.as_millis() as u32) },
        WAIT_OBJECT_0,
        "child did not exit\n{}",
        String::from_utf8_lossy(&transcript)
    );
    let mut exit_code = 0;
    assert_ne!(
        unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut exit_code) },
        0,
        "GetExitCodeProcess: {}",
        io::Error::last_os_error()
    );
    assert_eq!(
        exit_code,
        0,
        "child exit code\n{}",
        String::from_utf8_lossy(&transcript)
    );
    drop(input_write);
    drop(console);
    reader.join().unwrap().unwrap();
    transcript
}

#[test]
fn raw_mode_keeps_mouse_tracking_under_application_control() {
    let transcript = run_conpty_with_input(
        "child_mouse_modes",
        &["CONPTY_MOUSE_READY"],
        b"\x1b[<0;5;5M",
    );
    let transcript = String::from_utf8_lossy(&transcript);
    let raw = transcript
        .split_once("CONPTY_MOUSE_BEGIN")
        .unwrap()
        .1
        .split_once("CONPTY_MOUSE_READY")
        .unwrap()
        .0;
    for sequence in raw.split("\x1b[?").skip(1) {
        let Some(end) = sequence.find(|c: char| ('@'..='~').contains(&c)) else {
            continue;
        };
        if sequence.as_bytes()[end] == b'h' {
            assert!(
                !sequence[..end].split(';').any(|mode| mode == "1003"),
                "unexpected any-event mouse tracking: {raw:?}"
            );
        }
    }
}

#[test]
#[ignore = "fixture launched inside a ConPTY by raw_mode_keeps_mouse_tracking_under_application_control"]
fn child_mouse_modes() {
    let terminal = Terminal::open().unwrap();
    let input = terminal.input();
    let mut output = terminal.output();
    let original_mode = input_mode(input);
    let prepared_mode =
        original_mode | ENABLE_MOUSE_INPUT | ENABLE_QUICK_EDIT_MODE | ENABLE_EXTENDED_FLAGS;
    assert_ne!(
        unsafe { SetConsoleMode(input.as_raw_handle(), prepared_mode) },
        0,
        "SetConsoleMode: {}",
        io::Error::last_os_error()
    );
    assert_eq!(input_mode(input), prepared_mode);
    write!(output, "CONPTY_MOUSE_BEGIN\r\n").unwrap();
    output.flush().unwrap();
    let mut program = Program::open().unwrap();
    program.init().unwrap();
    assert_eq!(input_mode(input) & ENABLE_MOUSE_INPUT, 0);
    assert_ne!(input_mode(input) & ENABLE_VIRTUAL_TERMINAL_INPUT, 0);
    program.pause().unwrap();
    assert_eq!(input_mode(input), prepared_mode);
    program.resume().unwrap();
    assert_eq!(input_mode(input) & ENABLE_MOUSE_INPUT, 0);
    program.enable_mouse(MouseTracking::empty()).unwrap();
    write!(output, "CONPTY_MOUSE_READY\r\n").unwrap();
    output.flush().unwrap();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        assert!(
            program
                .poll_event(Some(deadline.saturating_duration_since(Instant::now())))
                .unwrap(),
            "missing SGR mouse report"
        );
        match program.read_event().unwrap() {
            Event::Resize(_) => continue,
            Event::MouseClick(mouse) => {
                assert_eq!(mouse.button, MouseButton::Left);
                assert_eq!((mouse.x, mouse.y), (4, 4));
            }
            event => panic!("expected mouse click, got {event:?}"),
        }
        break;
    }
    program.finish().unwrap();
    assert_eq!(input_mode(input), prepared_mode);
    assert_ne!(
        unsafe { SetConsoleMode(input.as_raw_handle(), original_mode) },
        0,
        "SetConsoleMode: {}",
        io::Error::last_os_error()
    );
    write!(output, "CONPTY_INPUT_PASS\r\n").unwrap();
    output.flush().unwrap();
}

fn input_mode(input: TtyInput) -> u32 {
    let mut mode = 0;
    assert_ne!(
        unsafe { GetConsoleMode(input.as_raw_handle(), &mut mode) },
        0,
        "GetConsoleMode: {}",
        io::Error::last_os_error()
    );
    mode
}

fn check_input(program: &mut Program<TtyInput, TtyOutput>) {
    for code in [
        KeyCode::Char('c'),
        KeyCode::Char('a'),
        KeyCode::Char('f'),
        KeyCode::Char('\u{e9}'),
        KeyCode::Space,
        KeyCode::Char('\u{1f680}'),
        KeyCode::Space,
        KeyCode::Char('x'),
    ] {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            assert!(
                program
                    .poll_event(Some(deadline.saturating_duration_since(Instant::now())))
                    .unwrap(),
                "missing key {code:?}"
            );
            match program.read_event().unwrap() {
                Event::Resize(_) => continue,
                Event::KeyPress(key) => {
                    assert_eq!(key.code, code);
                    assert_eq!(key.modifiers, KeyModifiers::empty());
                    if code == KeyCode::Char('\u{1f680}') {
                        assert_eq!(key.text.as_deref(), Some("\u{1f680}"));
                    }
                }
                event => panic!("expected key {code:?}, got {event:?}"),
            }
            break;
        }
    }
}

fn run_child(code_page: u32) {
    assert_ne!(
        unsafe { SetConsoleCP(code_page) },
        0,
        "SetConsoleCP: {}",
        io::Error::last_os_error()
    );
    assert_ne!(
        unsafe { SetConsoleOutputCP(65001) },
        0,
        "SetConsoleOutputCP: {}",
        io::Error::last_os_error()
    );
    let terminal = Terminal::open().unwrap();
    let input = terminal.input();
    let mut output = terminal.output();
    assert_ne!(
        unsafe {
            SetConsoleMode(
                input.as_raw_handle(),
                input_mode(input) & !ENABLE_VIRTUAL_TERMINAL_INPUT,
            )
        },
        0,
        "SetConsoleMode: {}",
        io::Error::last_os_error()
    );
    let mut program = Program::open().unwrap();
    assert_eq!(input_mode(input) & ENABLE_VIRTUAL_TERMINAL_INPUT, 0);
    write_records(
        input,
        &[native_key_record(0x24, 0x47), native_key_record(0x2e, 0x53)],
    );
    program.init().unwrap();
    check_key(&mut program, KeyCode::Home);
    check_key(&mut program, KeyCode::Delete);

    for &marker in INPUT_MARKERS {
        assert_eq!(unsafe { GetConsoleCP() }, code_page);
        assert_ne!(input_mode(input) & ENABLE_VIRTUAL_TERMINAL_INPUT, 0);
        write!(output, "{marker}\r\n").unwrap();
        output.flush().unwrap();
        check_input(&mut program);
        if marker == "CONPTY_READY_INIT" {
            program.pause().unwrap();
            assert_eq!(input_mode(input) & ENABLE_VIRTUAL_TERMINAL_INPUT, 0);
            program.resume().unwrap();
        }
    }
    program.finish().unwrap();
    write!(output, "CONPTY_INPUT_PASS\r\n").unwrap();
    output.flush().unwrap();
}

#[test]
fn non_bmp_input_cp437() {
    run_conpty("child_cp437", INPUT_MARKERS);
}

#[test]
fn pause_restores_source_serialization() {
    run_conpty("child_pause_serialization", &[]);
}

#[test]
#[ignore = "fixture launched inside a ConPTY by pause_restores_source_serialization"]
fn child_pause_serialization() {
    let terminal = Terminal::open().unwrap();
    let input = terminal.input();
    let original_mode = input_mode(input);
    for vt_input in [false, true] {
        let mode = if vt_input {
            original_mode | ENABLE_VIRTUAL_TERMINAL_INPUT
        } else {
            original_mode & !ENABLE_VIRTUAL_TERMINAL_INPUT
        };
        assert_ne!(unsafe { SetConsoleMode(input.as_raw_handle(), mode) }, 0);
        let mut program = Program::open().unwrap();
        program.init().unwrap();
        check_up_key(&program, input, true);
        program.pause().unwrap();
        assert_eq!(input_mode(input), mode);
        check_up_key(&program, input, vt_input);
        program.resume().unwrap();
        check_up_key(&program, input, true);
        program.finish().unwrap();
    }
    assert_ne!(
        unsafe { SetConsoleMode(input.as_raw_handle(), original_mode) },
        0
    );
    let mut output = terminal.output();
    write!(output, "CONPTY_INPUT_PASS\r\n").unwrap();
    output.flush().unwrap();
}

fn check_up_key<I: Input, O: Write>(program: &Program<I, O>, input: TtyInput, vt_input: bool) {
    let mut record: INPUT_RECORD = unsafe { std::mem::zeroed() };
    record.EventType = KEY_EVENT as u16;
    record.Event.KeyEvent.bKeyDown = 1;
    record.Event.KeyEvent.wRepeatCount = 1;
    if vt_input {
        let records = (*b"\x1b[A").map(|byte| {
            let mut record = record;
            record.Event.KeyEvent.wVirtualKeyCode = u16::from(byte);
            record.Event.KeyEvent.uChar.UnicodeChar = u16::from(byte);
            record
        });
        write_records(input, &records);
    } else {
        record.Event.KeyEvent.wVirtualKeyCode = 0x26;
        record.Event.KeyEvent.wVirtualScanCode = 0x48;
        write_records(input, &[record]);
    }
    let source = program.event_source();
    let mut source = source.lock().unwrap();
    assert_eq!(source.vt_input(), vt_input);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        assert!(
            source
                .poll(Some(deadline.saturating_duration_since(Instant::now())))
                .unwrap(),
            "missing Up key with VT input {vt_input}"
        );
        match source.read().unwrap() {
            Event::Resize(_) => continue,
            Event::KeyPress(key) => assert_eq!(key.code, KeyCode::Up),
            event => panic!("expected Up key, got {event:?}"),
        }
        break;
    }
}

#[test]
fn mode_changes_interrupt_shared_readers() {
    run_conpty("child_mode_change_readers", &[]);
}

#[test]
#[ignore = "fixture launched inside a ConPTY by mode_changes_interrupt_shared_readers"]
fn child_mode_change_readers() {
    let terminal = Terminal::open().unwrap();
    let input = terminal.input();
    let original_mode = input_mode(input);
    assert_ne!(
        unsafe {
            SetConsoleMode(
                input.as_raw_handle(),
                original_mode & !ENABLE_VIRTUAL_TERMINAL_INPUT,
            )
        },
        0
    );
    for (action, backspace_mode) in [
        ("init", None),
        ("pause", None),
        ("resume", None),
        ("finish", None),
        ("pause", Some(false)),
        ("pause", Some(true)),
        ("resume", Some(false)),
        ("resume", Some(true)),
        ("finish", Some(false)),
        ("finish", Some(true)),
    ] {
        for use_poll in [false, true] {
            let options = if action == "init" {
                ProgramOptions {
                    legacy_keys: DecoderFlags::LF_IS_ENTER,
                    ..ProgramOptions::default()
                }
            } else {
                ProgramOptions::default()
            };
            let mut program = Program::with_options(Terminal::open().unwrap(), options).unwrap();
            if action != "init" {
                program.init().unwrap();
            }
            if let Some(enabled) = backspace_mode {
                program.set_backspace_mode(enabled).unwrap();
            }
            if action == "resume" {
                program.pause().unwrap();
            }
            assert_ne!(unsafe { FlushConsoleInputBuffer(input.as_raw_handle()) }, 0);
            let source = program.event_source();
            let reader_source = source.clone();
            let (started, waiting) = mpsc::sync_channel(0);
            let reader = std::thread::spawn(move || {
                let mut source = reader_source.lock().unwrap();
                started.send(()).unwrap();
                for _ in 0..2 {
                    if use_poll {
                        assert!(!source.poll(None).unwrap());
                    } else {
                        assert_eq!(
                            source.read().unwrap_err().kind(),
                            io::ErrorKind::Interrupted
                        );
                    }
                }
            });
            waiting.recv_timeout(TIMEOUT).unwrap();
            match action {
                "init" => {
                    program.init().unwrap();
                    assert_eq!(program.decoder_flags(), DecoderFlags::LF_IS_ENTER);
                    check_up_key(&program, input, true);
                    program.finish().unwrap();
                }
                "pause" => {
                    program.pause().unwrap();
                    check_up_key(&program, input, false);
                    program.finish().unwrap();
                }
                "resume" => {
                    program.resume().unwrap();
                    check_up_key(&program, input, true);
                    program.finish().unwrap();
                }
                "finish" => program.finish().unwrap(),
                _ => unreachable!(),
            }
            reader.join().unwrap();
            assert!(!source.lock().unwrap().vt_input());
        }
    }
    assert_ne!(
        unsafe { SetConsoleMode(input.as_raw_handle(), original_mode) },
        0
    );
    let mut output = terminal.output();
    write!(output, "CONPTY_INPUT_PASS\r\n").unwrap();
    output.flush().unwrap();
}

#[derive(Clone, Copy)]
struct SwitchHandle<'a, H> {
    console: H,
    pipe: BorrowedHandle<'a>,
    fail: &'a AtomicBool,
}

impl<H: AsHandle> AsHandle for SwitchHandle<'_, H> {
    fn as_handle(&self) -> BorrowedHandle<'_> {
        if self.fail.load(Ordering::Relaxed) {
            self.pipe
        } else {
            self.console.as_handle()
        }
    }
}

impl<H: Read> Read for SwitchHandle<'_, H> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.console.read(buf)
    }
}

impl<H: Write> Write for SwitchHandle<'_, H> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.console.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.console.flush()
    }
}

#[test]
fn partial_restore_updates_only_applied_input_modes() {
    run_conpty("child_partial_restore", &[]);
}

#[test]
#[ignore = "fixture launched inside a ConPTY by partial_restore_updates_only_applied_input_modes"]
fn child_partial_restore() {
    let terminal = Terminal::open().unwrap();
    let input = terminal.input();
    let original_mode = input_mode(input);
    assert_ne!(
        unsafe {
            SetConsoleMode(
                input.as_raw_handle(),
                original_mode & !ENABLE_VIRTUAL_TERMINAL_INPUT,
            )
        },
        0
    );
    let (pipe, _writer) = io::pipe().unwrap();
    let fail_input = AtomicBool::new(false);
    let fail_output = AtomicBool::new(false);
    for input_fails in [false, true] {
        let terminal = Terminal::new(
            SwitchHandle {
                console: input,
                pipe: pipe.as_handle(),
                fail: &fail_input,
            },
            SwitchHandle {
                console: terminal.output(),
                pipe: pipe.as_handle(),
                fail: &fail_output,
            },
            uncurses::terminal::EnvList::new(),
        );
        let mut program = Program::new(terminal).unwrap();
        program.init().unwrap();
        fail_input.store(input_fails, Ordering::Relaxed);
        fail_output.store(!input_fails, Ordering::Relaxed);
        assert_eq!(
            program.pause().unwrap_err().raw_os_error(),
            Some(ERROR_INVALID_HANDLE as i32)
        );
        assert_eq!(
            input_mode(input) & ENABLE_VIRTUAL_TERMINAL_INPUT != 0,
            input_fails
        );
        assert_eq!(
            program.event_source().lock().unwrap().vt_input(),
            input_fails
        );
        fail_input.store(false, Ordering::Relaxed);
        fail_output.store(false, Ordering::Relaxed);
        check_up_key(&program, input, input_fails);
        program.pause().unwrap();
        check_up_key(&program, input, false);
        fail_output.store(true, Ordering::Relaxed);
        program.pause().unwrap();
        fail_output.store(false, Ordering::Relaxed);
        program.resume().unwrap();
        check_up_key(&program, input, true);
        program.finish().unwrap();
    }
    assert_ne!(
        unsafe { SetConsoleMode(input.as_raw_handle(), original_mode) },
        0
    );
    let mut output = terminal.output();
    write!(output, "CONPTY_INPUT_PASS\r\n").unwrap();
    output.flush().unwrap();
}

#[test]
fn non_bmp_input_cp65001() {
    run_conpty("child_cp65001", INPUT_MARKERS);
}

#[test]
#[ignore = "fixture launched inside a ConPTY by non_bmp_input_cp437"]
fn child_cp437() {
    run_child(437);
}

#[test]
#[ignore = "fixture launched inside a ConPTY by non_bmp_input_cp65001"]
fn child_cp65001() {
    run_child(65001);
}

fn write_records(input: TtyInput, records: &[INPUT_RECORD]) {
    let mut written = 0;
    assert_ne!(
        unsafe {
            WriteConsoleInputW(
                input.as_raw_handle(),
                records.as_ptr(),
                records.len() as u32,
                &mut written,
            )
        },
        0,
        "WriteConsoleInputW: {}",
        io::Error::last_os_error()
    );
    assert_eq!(written as usize, records.len());
}

fn native_key_record(virtual_key: u16, scan_code: u16) -> INPUT_RECORD {
    let mut record: INPUT_RECORD = unsafe { std::mem::zeroed() };
    record.EventType = KEY_EVENT as u16;
    record.Event.KeyEvent.bKeyDown = 1;
    record.Event.KeyEvent.wRepeatCount = 1;
    record.Event.KeyEvent.wVirtualKeyCode = virtual_key;
    record.Event.KeyEvent.wVirtualScanCode = scan_code;
    record
}

fn check_key(program: &mut Program<TtyInput, TtyOutput>, expected: KeyCode) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        assert!(
            program
                .poll_event(Some(deadline.saturating_duration_since(Instant::now())))
                .unwrap(),
            "missing key {expected:?}"
        );
        match program.read_event().unwrap() {
            Event::Resize(_) => continue,
            Event::KeyPress(key) => {
                assert_eq!(key.code, expected);
                assert_eq!(key.modifiers, KeyModifiers::empty());
            }
            event => panic!("expected key {expected:?}, got {event:?}"),
        }
        break;
    }
}

fn run_wake_child(check: impl FnOnce(TtyInput, &mut EventSource<TtyInput>)) {
    let mut terminal = Terminal::open().unwrap();
    terminal.make_raw().unwrap();
    let input = terminal.input();
    assert_ne!(
        unsafe { FlushConsoleInputBuffer(input.as_raw_handle()) },
        0,
        "FlushConsoleInputBuffer: {}",
        io::Error::last_os_error()
    );
    let mut source = EventSource::new(input).unwrap();
    assert!(source.vt_input());
    check(input, &mut source);
    assert!(source.try_read().is_none());
    let timeout = Duration::from_millis(20);
    let start = Instant::now();
    assert!(!source.poll(Some(timeout)).unwrap());
    assert!(
        start.elapsed() >= timeout,
        "a serviced wake must not interrupt a later wait"
    );
    for _ in 0..10 {
        source.waker().wake().unwrap();
    }
    assert_eq!(
        source.read().unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
    let start = Instant::now();
    assert!(!source.poll(Some(timeout)).unwrap());
    assert!(
        start.elapsed() >= timeout,
        "coalesced wakes must be consumed once"
    );
    terminal.restore().unwrap();
    let mut output = terminal.output();
    write!(output, "CONPTY_INPUT_PASS\r\n").unwrap();
    output.flush().unwrap();
}

#[test]
fn ready_input_preserves_wake_under_repeated_wakes() {
    run_conpty("child_wake_input", &[]);
}

#[test]
fn ready_resize_preserves_wake() {
    run_conpty("child_wake_resize", &[]);
}

#[test]
#[ignore = "fixture launched inside a ConPTY by ready_input_preserves_wake_under_repeated_wakes"]
fn child_wake_input() {
    run_wake_child(|input, source| {
        let records = (*b"ab").map(|byte| {
            let mut record: INPUT_RECORD = unsafe { std::mem::zeroed() };
            record.EventType = KEY_EVENT as u16;
            record.Event.KeyEvent.bKeyDown = 1;
            record.Event.KeyEvent.wRepeatCount = 1;
            record.Event.KeyEvent.uChar.UnicodeChar = u16::from(byte);
            record
        });
        for _ in 0..100 {
            write_records(input, &records);
            source.waker().wake().unwrap();
            for expected in ['a', 'b'] {
                // The second wake meets an event already in the source queue.
                source.waker().wake().unwrap();
                assert!(source.poll(Some(Duration::ZERO)).unwrap());
                assert!(matches!(
                    source.try_read(),
                    Some(Event::KeyPress(key)) if key.code == KeyCode::Char(expected)
                ));
            }
        }
        write_records(input, &records);
        assert!(source.poll(Some(Duration::ZERO)).unwrap());
        for expected in ['a', 'b'] {
            source.waker().wake().unwrap();
            assert!(matches!(
                source.read().unwrap(),
                Event::KeyPress(key) if key.code == KeyCode::Char(expected)
            ));
        }
        assert_eq!(
            source.read().unwrap_err().kind(),
            io::ErrorKind::Interrupted,
        );
    });
}

#[test]
#[ignore = "fixture launched inside a ConPTY by ready_resize_preserves_wake"]
fn child_wake_resize() {
    run_wake_child(|input, source| {
        let mut record: INPUT_RECORD = unsafe { std::mem::zeroed() };
        record.EventType = WINDOW_BUFFER_SIZE_EVENT as u16;
        record.Event.WindowBufferSizeEvent.dwSize = COORD { X: 100, Y: 40 };
        let mut key: INPUT_RECORD = unsafe { std::mem::zeroed() };
        key.EventType = KEY_EVENT as u16;
        key.Event.KeyEvent.bKeyDown = 1;
        key.Event.KeyEvent.wRepeatCount = 1;
        key.Event.KeyEvent.uChar.UnicodeChar = u16::from(b'x');
        write_records(input, &[record, key]);
        source.waker().wake().unwrap();
        assert!(source.poll(Some(Duration::ZERO)).unwrap());
        assert!(matches!(
            source.try_read(),
            Some(Event::Resize(size)) if size.row == 40 && size.col == 100
        ));
        assert!(
            matches!(source.read().unwrap(), Event::KeyPress(key) if key.code == KeyCode::Char('x'))
        );
        assert_eq!(
            source.read().unwrap_err().kind(),
            io::ErrorKind::Interrupted,
        );
    });
}

#[test]
fn queued_escape_continuation_survives_record_boundary() {
    run_conpty("child_batched_escape", &[]);
}

#[test]
#[ignore = "fixture launched inside a ConPTY by queued_escape_continuation_survives_record_boundary"]
fn child_batched_escape() {
    run_wake_child(|input, source| {
        let records: Vec<_> = b"\x1b[B"
            .repeat(29)
            .into_iter()
            .map(|byte| {
                let mut record: INPUT_RECORD = unsafe { std::mem::zeroed() };
                record.EventType = KEY_EVENT as u16;
                record.Event.KeyEvent.bKeyDown = 1;
                record.Event.KeyEvent.wRepeatCount = 1;
                record.Event.KeyEvent.uChar.UnicodeChar = u16::from(byte);
                record
            })
            .collect();
        for ignored_records in [0, 64] {
            let mut burst = records[..64].to_vec();
            let mut key_up = records[0];
            key_up.Event.KeyEvent.bKeyDown = 0;
            burst.extend(std::iter::repeat_n(key_up, ignored_records));
            burst.extend_from_slice(&records[64..]);
            write_records(input, &burst);
            source.waker().wake().unwrap();
            assert!(source.poll(Some(Duration::ZERO)).unwrap());
            std::thread::sleep(source.esc_timeout() + Duration::from_millis(20));
            for index in 0..29 {
                assert!(source.poll(Some(TIMEOUT)).unwrap());
                let event = source.read().unwrap();
                assert!(
                    matches!(event, Event::KeyPress(ref key) if key.code == KeyCode::Down),
                    "ignored={ignored_records}, index={index}, event={event:?}"
                );
            }
            assert!(source.try_read().is_none());
            assert!(!source.poll(Some(Duration::ZERO)).unwrap());
        }
        write_records(input, &records[..1]);
        assert!(!source.poll(Some(Duration::ZERO)).unwrap());
        std::thread::sleep(source.esc_timeout() + Duration::from_millis(20));
        let mut late_key = records[0];
        late_key.Event.KeyEvent.uChar.UnicodeChar = u16::from(b'a');
        write_records(input, &[late_key]);
        for expected in [KeyCode::Escape, KeyCode::Char('a')] {
            assert!(source.poll(Some(TIMEOUT)).unwrap());
            assert!(matches!(
                source.read().unwrap(),
                Event::KeyPress(key) if key.code == expected && key.modifiers.is_empty()
            ));
        }
    });
}

#[test]
fn partial_input_and_deadlines_handle_wakes() {
    run_conpty("child_wake_partial_input", &[]);
}

#[test]
#[ignore = "fixture launched inside a ConPTY by partial_input_and_deadlines_handle_wakes"]
fn child_wake_partial_input() {
    run_wake_child(|input, source| {
        let write_bytes = |bytes: &[u8]| {
            let records: Vec<_> = bytes
                .iter()
                .map(|&byte| {
                    let mut record: INPUT_RECORD = unsafe { std::mem::zeroed() };
                    record.EventType = KEY_EVENT as u16;
                    record.Event.KeyEvent.bKeyDown = 1;
                    record.Event.KeyEvent.wRepeatCount = 1;
                    record.Event.KeyEvent.uChar.UnicodeChar = u16::from(byte);
                    record
                })
                .collect();
            write_records(input, &records);
        };
        write_bytes(b"\x1b[");
        source.waker().wake().unwrap();
        assert!(!source.poll(Some(Duration::ZERO)).unwrap());
        write_bytes(b"A");
        assert!(matches!(source.read().unwrap(), Event::KeyPress(key) if key.code == KeyCode::Up));
        write_bytes(b"\x1b]unfinished");
        assert!(!source.poll(Some(Duration::ZERO)).unwrap());
        source.waker().wake().unwrap();
        assert_eq!(
            source.read().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        write_bytes(b"\x1b\\");
        assert_eq!(
            source.read().unwrap(),
            Event::Unknown {
                kind: uncurses::event::SequenceKind::Osc,
                bytes: b"unfinished".to_vec(),
            }
        );
    });
}
