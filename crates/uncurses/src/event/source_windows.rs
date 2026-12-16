//! Windows-specific construction and console-record serialization for
//! [`EventSource`].
//!
//! ## Purpose
//!
//! This module supplies the Windows [`EventSource::new`] implementation and the
//! platform hooks used by the shared source pump. It waits on the console input
//! handle plus a manual-reset wake event, reads `INPUT_RECORD`s, serializes
//! them into the same byte grammar used elsewhere, and lets [`Decoder`] produce
//! typed [`Event`] values.
//!
//! ```text
//! INPUT_RECORD ──▶ serializer ──▶ VT / win32-input bytes ──▶ Decoder ──▶ Event
//!       │              ├─ KEY_EVENT: UTF-8 or CSI vk;sc;ch;kd;cks;rep _
//!       │              ├─ MOUSE_EVENT: SGR mouse
//!       │              └─ WINDOW_BUFFER_SIZE_EVENT: CSI 48 ... t
//! wake event ──▶ WaitForMultipleObjects ──▶ Interrupted wait
//! ```
//!
//! ## Key types
//!
//! [`WindowsWakerInner`] owns the Win32 event used by
//! [`Waker`](crate::event::Waker). The [`EventSource`] also stores the VT-input
//! setting, pending surrogate halves, last window size, and last mouse
//! button state needed to translate console records accurately.
//!
//! ## Gotchas
//!
//! Resize notifications arrive as console input records, not through a signal.
//! UTF-16 surrogate pairs can be split across key records; the source buffers
//! high surrogates separately for key-up and key-down directions before writing
//! UTF-8 to the decoder.
#![cfg(windows)]

use super::queue::EventQueue;
use std::io::{self, Write};
#[cfg(feature = "async")]
use std::sync::Arc;
use std::time::Instant;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Console::{
    ENABLE_VIRTUAL_TERMINAL_INPUT, FOCUS_EVENT, GetConsoleMode, GetNumberOfConsoleInputEvents,
    INPUT_RECORD, KEY_EVENT, LEFT_ALT_PRESSED, LEFT_CTRL_PRESSED, MENU_EVENT, MOUSE_EVENT,
    MOUSE_HWHEELED, MOUSE_MOVED, MOUSE_WHEELED, RIGHT_ALT_PRESSED, RIGHT_CTRL_PRESSED,
    ReadConsoleInputW, SHIFT_PRESSED, WINDOW_BUFFER_SIZE_EVENT,
};
use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, SetEvent};

use super::decode::{Decoder, DecoderFlags};
use super::source::{
    DEFAULT_BUFFER_CAPACITY, DEFAULT_CLIPBOARD_IDLE_TIMEOUT, DEFAULT_ESC_TIMEOUT,
    DEFAULT_PASTE_IDLE_TIMEOUT, DEFAULT_STRING_IDLE_TIMEOUT, EventSource, Input, READY_INPUT,
    READY_SLOTS, READY_WAKE, Waker,
};

const READ_BATCH: usize = 64;

/// Owns the manual-reset event used by the source's readiness poller.
pub(super) struct WindowsWakerInner {
    event: HANDLE,
}

impl WindowsWakerInner {
    pub(super) fn new() -> io::Result<Self> {
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { event })
    }

    pub(super) fn raw_handle(&self) -> HANDLE {
        self.event
    }

    pub(super) fn clear(&self) -> io::Result<()> {
        if unsafe { ResetEvent(self.event) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn wake(&self) -> io::Result<()> {
        if unsafe { SetEvent(self.event) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for WindowsWakerInner {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.event);
        }
    }
}

// SAFETY: the underlying HANDLE is reference-counted by the kernel and
// SetEvent / CloseHandle are thread-safe.
unsafe impl Send for WindowsWakerInner {}
unsafe impl Sync for WindowsWakerInner {}

impl<I> EventSource<I>
where
    I: Input,
{
    /// Build a new Windows event source for `input`.
    ///
    /// Construction captures the console input handle, creates the wake event,
    /// and registers the input and wake handles with the Windows poll backend.
    /// Resize events arrive as `WINDOW_BUFFER_SIZE_EVENT` records on the input
    /// handle, so no separate signal or resize pipe is needed.
    ///
    /// Timeouts start at [`DEFAULT_ESC_TIMEOUT`], [`DEFAULT_PASTE_IDLE_TIMEOUT`],
    /// [`DEFAULT_CLIPBOARD_IDLE_TIMEOUT`], and [`DEFAULT_STRING_IDLE_TIMEOUT`].
    /// Override them with
    /// [`EventSource::with_esc_timeout`], [`EventSource::with_paste_idle_timeout`],
    /// [`EventSource::with_clipboard_idle_timeout`], and
    /// [`EventSource::with_string_idle_timeout`].
    ///
    /// Construction reads the input console mode. VT input serialization
    /// starts enabled when the mode has `ENABLE_VIRTUAL_TERMINAL_INPUT`, as it
    /// does after [`Terminal::make_raw`](crate::terminal::Terminal::make_raw).
    /// Other modes, and handles without a console mode, start with native
    /// console key serialization. Call [`Self::set_vt_input`] after a later
    /// console mode change.
    ///
    /// Returns any OS error from wake-event creation or poller construction. It
    /// does not read console records until [`EventSource::poll`] or
    /// [`EventSource::read`] is called.
    pub fn new(input: I) -> io::Result<Self> {
        let input_handle = {
            use std::os::windows::io::AsRawHandle;
            input.as_handle().as_raw_handle() as HANDLE
        };

        let mut mode = 0;
        let vt_input = unsafe { GetConsoleMode(input_handle, &mut mode) } != 0
            && mode & ENABLE_VIRTUAL_TERMINAL_INPUT != 0;

        let waker = Waker::new()?;
        let wake_event = waker.poll_fd();

        // Watch input and wake handles — in the fixed index order the
        // wait path relies on. `input_is_tty` is meaningless on Windows
        // and ignored by the poller there.
        use std::os::windows::io::RawHandle;
        let mut fds = [std::ptr::null_mut(); READY_SLOTS];
        fds[READY_INPUT] = input_handle as RawHandle;
        fds[READY_WAKE] = wake_event;
        let poller = super::poll::new_poller(&fds, false)?;

        Ok(Self {
            input,
            vt_input,
            native_records_remaining: 0,
            parser: Decoder::new(DecoderFlags::empty()),
            pending: super::pending::Pending::with_capacity(DEFAULT_BUFFER_CAPACITY),
            esc_timeout: DEFAULT_ESC_TIMEOUT,
            esc_deadline: None,
            paste_idle_timeout: Some(DEFAULT_PASTE_IDLE_TIMEOUT),
            paste_deadline: None,
            clipboard_idle_timeout: Some(DEFAULT_CLIPBOARD_IDLE_TIMEOUT),
            clipboard_deadline: None,
            string_idle_timeout: Some(DEFAULT_STRING_IDLE_TIMEOUT),
            string_deadline: None,
            #[cfg(feature = "async")]
            input_generation: None,
            #[cfg(feature = "async")]
            deadline_wakers: Vec::new(),
            queue: EventQueue::with_capacity(16),
            pending_error: None,
            waker,
            handle_resize: true,
            poller,
            pending_high_surrogate: [None, None],
            last_size: None,
            last_mouse_buttons: 0,
        })
    }

    #[cfg(feature = "async")]
    pub(super) fn waiter_poller(
        &self,
        notification: &Waker,
    ) -> io::Result<Arc<dyn super::poll::Poller>> {
        use std::os::windows::io::AsRawHandle;
        let mut fds = [std::ptr::null_mut(); READY_SLOTS + 1];
        fds[READY_INPUT] = self.input.as_handle().as_raw_handle();
        fds[READY_WAKE] = self.waker.poll_fd();
        fds[READY_SLOTS] = notification.poll_fd();
        super::poll::new_poller(&fds, false)
    }

    /// Read ready console records and serialize them through the decoder.
    ///
    /// Platform hook for [`EventSource::fill`]. This reads one record batch and
    /// continues through already queued records if the decoder retains a lone
    /// Escape. The initial record count bounds the work. OS errors from console
    /// APIs are returned to the caller.
    pub(super) fn drain_input(&mut self, ready_at: Instant) -> io::Result<()> {
        let mut available: u32 = 0;
        if unsafe { GetNumberOfConsoleInputEvents(self.input_handle(), &mut available) } == 0 {
            return Err(io::Error::last_os_error());
        }
        while available > 0 {
            let read = self.read_records(available, ready_at)?;
            if read == 0 || !self.parser.lone_escape_pending() || self.esc_deadline.is_none() {
                break;
            }
            available -= read;
        }
        Ok(())
    }

    fn input_handle(&self) -> HANDLE {
        use std::os::windows::io::AsRawHandle;
        self.input.as_handle().as_raw_handle() as HANDLE
    }

    pub(super) fn queued_console_records(&self) -> io::Result<Option<u32>> {
        let mut mode = 0;
        if unsafe { GetConsoleMode(self.input_handle(), &mut mode) } == 0 {
            return Ok(None);
        }
        let mut available = 0;
        if unsafe { GetNumberOfConsoleInputEvents(self.input_handle(), &mut available) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(available))
    }

    fn read_records(&mut self, available: u32, ready_at: Instant) -> io::Result<u32> {
        let to_read = (available as usize).min(READ_BATCH);
        let mut records: [INPUT_RECORD; READ_BATCH] = unsafe { std::mem::zeroed() };
        let mut read_n: u32 = 0;
        let ok = unsafe {
            ReadConsoleInputW(
                self.input_handle(),
                records.as_mut_ptr(),
                to_read as u32,
                &mut read_n,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }

        let mut bytes: Vec<u8> = Vec::with_capacity(read_n as usize * 8);
        for record in &records[..read_n as usize] {
            self.serialize_record(record, &mut bytes);
        }
        if !bytes.is_empty() {
            self.feed_ready_bytes(&bytes, ready_at);
        }
        Ok(read_n)
    }

    fn serialize_record(&mut self, record: &INPUT_RECORD, buf: &mut Vec<u8>) {
        let native_backlog = self.vt_input && self.native_records_remaining > 0;
        if native_backlog {
            self.native_records_remaining -= 1;
        }
        match record.EventType as u32 {
            KEY_EVENT => {
                let kev = unsafe { record.Event.KeyEvent };
                serialize_key_event_with_backlog(
                    &kev,
                    self.vt_input,
                    native_backlog,
                    &mut self.pending_high_surrogate,
                    buf,
                );
            }
            MOUSE_EVENT => {
                let mev = unsafe { record.Event.MouseEvent };
                serialize_mouse_event(&mev, &mut self.last_mouse_buttons, buf);
            }
            WINDOW_BUFFER_SIZE_EVENT => {
                let wev = unsafe { record.Event.WindowBufferSizeEvent };
                serialize_resize_event(&wev, &mut self.last_size, buf);
            }
            FOCUS_EVENT => {
                let fev = unsafe { record.Event.FocusEvent };
                serialize_focus_event(&fev, buf);
            }
            MENU_EVENT => {
                // ignore
            }
            _ => {}
        }
    }
}

#[cfg(test)]
fn serialize_key_event(
    kev: &windows_sys::Win32::System::Console::KEY_EVENT_RECORD,
    vt_input: bool,
    pending_high_surrogate: &mut [Option<u16>; 2],
    buf: &mut Vec<u8>,
) {
    serialize_key_event_with_backlog(kev, vt_input, false, pending_high_surrogate, buf);
}

fn serialize_key_event_with_backlog(
    kev: &windows_sys::Win32::System::Console::KEY_EVENT_RECORD,
    vt_input: bool,
    native_backlog: bool,
    pending_high_surrogate: &mut [Option<u16>; 2],
    buf: &mut Vec<u8>,
) {
    let key_down = kev.bKeyDown != 0;
    let unicode_char = unsafe { kev.uChar.UnicodeChar };
    let kd_idx: usize = if key_down { 1 } else { 0 };

    // Console records already queued before VT mode keep their native fields.
    let native_press = native_backlog && key_down && kev.wVirtualKeyCode != 0 && unicode_char == 0;
    if vt_input && !native_press {
        if (0xD800..=0xDBFF).contains(&unicode_char) {
            pending_high_surrogate[kd_idx] = Some(unicode_char);
        } else if (0xDC00..=0xDFFF).contains(&unicode_char) {
            if let Some(high) = pending_high_surrogate[kd_idx].take()
                && let Some(Ok(c)) = char::decode_utf16([high, unicode_char]).next()
            {
                push_utf8(buf, c);
            }
        } else if unicode_char != 0 {
            // Alt-code surrogates can have character-free numpad releases
            // between their halves. Only another character ends a pending pair.
            pending_high_surrogate[kd_idx] = None;
            if key_down && let Some(c) = char::from_u32(unicode_char as u32) {
                push_utf8(buf, c);
            }
        }
    } else if kev.wVirtualKeyCode == 0 {
        if key_down
            && unicode_char != 0
            && let Some(c) = char::from_u32(unicode_char as u32)
        {
            push_utf8(buf, c);
        }
    } else {
        let _ = write!(
            buf,
            "\x1b[{};{};{};{};{};{}_",
            kev.wVirtualKeyCode,
            kev.wVirtualScanCode,
            unicode_char,
            if key_down { 1 } else { 0 },
            kev.dwControlKeyState,
            kev.wRepeatCount
        );
    }
}

fn serialize_mouse_event(
    mev: &windows_sys::Win32::System::Console::MOUSE_EVENT_RECORD,
    last_mouse_buttons: &mut u32,
    buf: &mut Vec<u8>,
) {
    let alt = (mev.dwControlKeyState & (LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED)) != 0;
    let ctrl = (mev.dwControlKeyState & (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED)) != 0;
    let shift = (mev.dwControlKeyState & SHIFT_PRESSED) != 0;
    let wheel_delta = high_word_signed(mev.dwButtonState);

    let (cb, is_release, is_move) = match mev.dwEventFlags {
        0 => {
            let (button, release) = mouse_button_change(*last_mouse_buttons, mev.dwButtonState);
            (button, release, false)
        }
        MOUSE_MOVED => {
            let (button, _) = mouse_button_change(*last_mouse_buttons, mev.dwButtonState);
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
    *last_mouse_buttons = mev.dwButtonState;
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
    let x = mev.dwMousePosition.X as i32 + 1;
    let y = mev.dwMousePosition.Y as i32 + 1;
    let final_byte = if is_release { 'm' } else { 'M' };
    let _ = write!(buf, "\x1b[<{cb};{x};{y}{final_byte}");
}

fn serialize_resize_event(
    wev: &windows_sys::Win32::System::Console::WINDOW_BUFFER_SIZE_RECORD,
    last_size: &mut Option<(i16, i16)>,
    buf: &mut Vec<u8>,
) {
    let (rows, cols) = (wev.dwSize.Y, wev.dwSize.X);
    if *last_size != Some((rows, cols)) {
        *last_size = Some((rows, cols));
        // Pixel dimensions are unavailable on this target.
        let _ = write!(buf, "\x1b[48;{rows};{cols};0;0t");
    }
}

fn serialize_focus_event(
    fev: &windows_sys::Win32::System::Console::FOCUS_EVENT_RECORD,
    buf: &mut Vec<u8>,
) {
    if fev.bSetFocus != 0 {
        buf.extend_from_slice(b"\x1b[I");
    } else {
        buf.extend_from_slice(b"\x1b[O");
    }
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
    use windows_sys::Win32::System::Console::{
        FROM_LEFT_1ST_BUTTON_PRESSED, FROM_LEFT_2ND_BUTTON_PRESSED, RIGHTMOST_BUTTON_PRESSED,
    };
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

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Console::{
        COORD, FOCUS_EVENT_RECORD, KEY_EVENT_RECORD, KEY_EVENT_RECORD_0, MOUSE_EVENT_RECORD,
        WINDOW_BUFFER_SIZE_RECORD,
    };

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

    fn key_record(
        key_down: bool,
        vk: u16,
        sc: u16,
        ch: u16,
        cks: u32,
        rep: u16,
    ) -> KEY_EVENT_RECORD {
        let mut uchar: KEY_EVENT_RECORD_0 = unsafe { std::mem::zeroed() };
        uchar.UnicodeChar = ch;
        KEY_EVENT_RECORD {
            bKeyDown: if key_down { 1 } else { 0 },
            wRepeatCount: rep,
            wVirtualKeyCode: vk,
            wVirtualScanCode: sc,
            uChar: uchar,
            dwControlKeyState: cks,
        }
    }

    #[test]
    fn serialize_record_uses_current_vt_input_setting() {
        let (reader, _writer) = io::pipe().unwrap();
        let mut source = EventSource::new(reader).unwrap();
        assert!(!source.vt_input);
        let mut record: INPUT_RECORD = unsafe { std::mem::zeroed() };
        record.EventType = KEY_EVENT as u16;
        record.Event.KeyEvent = key_record(true, 0x41, 0x1E, b'A' as u16, 0, 1);

        for (enabled, expected) in [
            (false, b"\x1b[65;30;65;1;0;1_".as_slice()),
            (true, b"A".as_slice()),
            (false, b"\x1b[65;30;65;1;0;1_".as_slice()),
            (true, b"A".as_slice()),
        ] {
            source.set_vt_input(enabled);
            let mut buf = Vec::new();
            source.serialize_record(&record, &mut buf);
            assert_eq!(buf, expected);
        }
    }

    #[test]
    fn vt_input_changes_reset_surrogates() {
        let (reader, _writer) = io::pipe().unwrap();
        let mut source = EventSource::new(reader).unwrap();
        let mut record: INPUT_RECORD = unsafe { std::mem::zeroed() };
        record.EventType = KEY_EVENT as u16;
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
            source.set_vt_input(enabled);
            if !enabled {
                assert_eq!(source.pending_high_surrogate, [None, None]);
            }
            record.Event.KeyEvent = key_record(key_down, 0, 0, ch, 0, 1);
            source.serialize_record(&record, &mut buf);
        }
        assert_eq!(buf, b"\xf0\x9f\x9a\x80a");
        assert_eq!(source.pending_high_surrogate, [None, None]);
    }

    #[test]
    fn key_event_vt_input_pairs_surrogates() {
        let mut buf = Vec::new();
        let mut pending = [None, None];

        // High surrogate alone -> buffered, no output.
        let high = key_record(true, 0, 0, 0xD83D, 0, 1);
        serialize_key_event(&high, true, &mut pending, &mut buf);
        assert!(buf.is_empty());
        assert_eq!(pending[1], Some(0xD83Du16));

        // Low surrogate completes the pair (U+1F600).
        let low = key_record(true, 0, 0, 0xDE00, 0, 1);
        serialize_key_event(&low, true, &mut pending, &mut buf);
        assert_eq!(buf, [0xF0, 0x9F, 0x98, 0x80]);
        assert_eq!(pending[1], None);
    }

    #[test]
    fn key_event_vt_input_preserves_queued_native_edits() {
        let keys = [
            key_record(true, 0x58, 0x2d, b'x' as u16, 0, 1),
            key_record(true, 0x24, 0x47, 0, 0x100, 1),
            key_record(true, 0x2e, 0x53, 0, 0x100, 1),
            key_record(true, 0, 0, 0xD83D, 0, 1),
            key_record(true, 0, 0, 0xDE00, 0, 1),
        ];
        let records = keys.map(|key| {
            let mut record: INPUT_RECORD = unsafe { std::mem::zeroed() };
            record.EventType = KEY_EVENT as u16;
            record.Event.KeyEvent = key;
            record
        });
        let (reader, _writer) = io::pipe().unwrap();
        let mut source = EventSource::new(reader).unwrap();
        source.vt_input = true;
        source.native_records_remaining = 3;
        let mut bytes = Vec::new();
        for record in &records {
            source.serialize_record(record, &mut bytes);
        }

        assert_eq!(
            bytes,
            b"x\x1b[36;71;0;1;256;1_\x1b[46;83;0;1;256;1_\xf0\x9f\x98\x80"
        );
        assert_eq!(source.native_records_remaining, 0);
    }

    #[test]
    fn key_event_vt_input_pairs_alt_code_surrogates() {
        let mut buf = Vec::new();
        let mut pending = [None, None];
        // Alt press, numpad digits held under Alt, then the halves on releases.
        for (down, vk, ch, state) in [
            (true, 0x12, 0, LEFT_ALT_PRESSED),
            (true, 0x66, 0, LEFT_ALT_PRESSED),
            (false, 0x66, 0, LEFT_ALT_PRESSED),
            (false, 0x12, 0xD83D, 0),
            (true, 0x12, 0, LEFT_ALT_PRESSED),
            (true, 0x63, 0, LEFT_ALT_PRESSED),
            (false, 0x63, 0, LEFT_ALT_PRESSED),
            (false, 0x12, 0xDE80, 0),
            (true, 0x10, 0, 0x10),
        ] {
            serialize_key_event(
                &key_record(down, vk, 0, ch, state, 1),
                true,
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
        serialize_key_event(&lone, true, &mut pending, &mut buf);
        assert!(buf.is_empty());
        assert!(pending[1].is_none());
    }

    #[test]
    fn key_event_vt_input_ignores_key_up() {
        let mut buf = Vec::new();
        let mut pending = [None, None];
        let kev = key_record(false, 0x41, 0x1E, b'A' as u16, 0, 1);
        serialize_key_event(&kev, true, &mut pending, &mut buf);
        assert!(buf.is_empty());
    }

    #[test]
    fn key_event_non_vt_emits_win32_input_sequence() {
        let mut buf = Vec::new();
        let mut pending = [None, None];
        // VK 0x25 = VK_LEFT, scan 0x4B, no unicode, key down, no mods,
        // single repeat.
        let kev = key_record(true, 0x25, 0x4B, 0, 0, 1);
        serialize_key_event(&kev, false, &mut pending, &mut buf);
        assert_eq!(buf, b"\x1b[37;75;0;1;0;1_");
    }

    #[test]
    fn key_event_non_vt_zero_vk_with_char_emits_utf8() {
        let mut buf = Vec::new();
        let mut pending = [None, None];
        let kev = key_record(true, 0, 0, b'x' as u16, 0, 1);
        serialize_key_event(&kev, false, &mut pending, &mut buf);
        assert_eq!(buf, b"x");
    }

    fn mouse_record(x: i16, y: i16, buttons: u32, cks: u32, flags: u32) -> MOUSE_EVENT_RECORD {
        MOUSE_EVENT_RECORD {
            dwMousePosition: COORD { X: x, Y: y },
            dwButtonState: buttons,
            dwControlKeyState: cks,
            dwEventFlags: flags,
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

    #[test]
    fn resize_event_emits_csi_48_and_dedupes() {
        let mut buf = Vec::new();
        let mut last = None;
        let wev = WINDOW_BUFFER_SIZE_RECORD {
            dwSize: COORD { X: 120, Y: 40 },
        };
        serialize_resize_event(&wev, &mut last, &mut buf);
        assert_eq!(buf, b"\x1b[48;40;120;0;0t");

        // Same size again: no new bytes.
        buf.clear();
        serialize_resize_event(&wev, &mut last, &mut buf);
        assert!(buf.is_empty());
    }

    #[test]
    fn focus_event_in_and_out() {
        let mut buf = Vec::new();
        serialize_focus_event(&FOCUS_EVENT_RECORD { bSetFocus: 1 }, &mut buf);
        assert_eq!(buf, b"\x1b[I");

        buf.clear();
        serialize_focus_event(&FOCUS_EVENT_RECORD { bSetFocus: 0 }, &mut buf);
        assert_eq!(buf, b"\x1b[O");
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
        use crate::event::Event;
        use crate::event::decode::Decoder;

        let body = "héllo 日本 😀 world";
        let mut pending = [None, None];
        let mut bytes = Vec::new();

        // Helper: append every UTF-16 code unit of `s` as one KEY_EVENT
        // record (key-down), matching what ReadConsoleInputW emits.
        let feed = |s: &str, out: &mut Vec<u8>, pending: &mut [Option<u16>; 2]| {
            for unit in s.encode_utf16() {
                let kev = key_record(true, 0, 0, unit, 0, 1);
                serialize_key_event(&kev, true, pending, out);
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
        use crate::event::Event;
        use crate::event::decode::Decoder;

        let body = "ok 😀 done";
        let mut pending = [None, None];
        let mut prefix = Vec::new();
        let mut suffix = Vec::new();

        // Emit `\x1b[200~ok ` into prefix.
        for unit in "\x1b[200~ok ".encode_utf16() {
            let kev = key_record(true, 0, 0, unit, 0, 1);
            serialize_key_event(&kev, true, &mut pending, &mut prefix);
        }
        // Emit the emoji's surrogate pair into prefix (so the high
        // surrogate is buffered and the low surrogate flushes the full
        // UTF-8 sequence in one shot).
        for unit in "😀".encode_utf16() {
            let kev = key_record(true, 0, 0, unit, 0, 1);
            serialize_key_event(&kev, true, &mut pending, &mut prefix);
        }
        // Emit the rest into suffix.
        for unit in " done\x1b[201~".encode_utf16() {
            let kev = key_record(true, 0, 0, unit, 0, 1);
            serialize_key_event(&kev, true, &mut pending, &mut suffix);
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
