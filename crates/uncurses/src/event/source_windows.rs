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
//! INPUT_RECORD ──▶ ConsoleRecord ──▶ ConsoleInput ──▶ Decoder ──▶ Event
//! wake event ──▶ WaitForMultipleObjects ──▶ Interrupted wait
//! ```
//!
//! ## Key types
//!
//! [`WindowsWakerInner`] owns the Win32 event used by
//! [`Waker`](crate::event::Waker). The [`EventSource`] stores a
//! [`ConsoleInput`], which owns the VT-input setting and the state that spans
//! console records. The `console` module describes the translation.
#![cfg(windows)]

use super::queue::EventQueue;
use std::io;
#[cfg(feature = "async")]
use std::sync::Arc;
use std::time::Instant;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Console::{
    ENABLE_VIRTUAL_TERMINAL_INPUT, FOCUS_EVENT, GetConsoleMode, GetNumberOfConsoleInputEvents,
    INPUT_RECORD, KEY_EVENT, MOUSE_EVENT, ReadConsoleInputW, WINDOW_BUFFER_SIZE_EVENT,
};
use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, SetEvent};

use super::console::{ConsoleInput, ConsoleRecord, KeyRecord, MouseRecord};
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
            console: ConsoleInput::new(vt_input),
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

        let records = records[..read_n as usize].iter().map(console_record);
        self.feed_console_records(records, ready_at);
        Ok(read_n)
    }
}

/// Copy the fields of a console input record.
fn console_record(record: &INPUT_RECORD) -> ConsoleRecord {
    // SAFETY: `EventType` names the active member of the `Event` union.
    unsafe {
        match record.EventType as u32 {
            KEY_EVENT => {
                let kev = record.Event.KeyEvent;
                ConsoleRecord::Key(KeyRecord {
                    key_down: kev.bKeyDown != 0,
                    repeat: kev.wRepeatCount,
                    vk: kev.wVirtualKeyCode,
                    scan: kev.wVirtualScanCode,
                    ch: kev.uChar.UnicodeChar,
                    control_keys: kev.dwControlKeyState,
                })
            }
            MOUSE_EVENT => {
                let mev = record.Event.MouseEvent;
                ConsoleRecord::Mouse(MouseRecord {
                    x: mev.dwMousePosition.X,
                    y: mev.dwMousePosition.Y,
                    buttons: mev.dwButtonState,
                    control_keys: mev.dwControlKeyState,
                    flags: mev.dwEventFlags,
                })
            }
            WINDOW_BUFFER_SIZE_EVENT => {
                let size = record.Event.WindowBufferSizeEvent.dwSize;
                ConsoleRecord::Resize {
                    rows: size.Y,
                    cols: size.X,
                }
            }
            FOCUS_EVENT => ConsoleRecord::Focus(record.Event.FocusEvent.bSetFocus != 0),
            _ => ConsoleRecord::Ignored,
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Console::{
        COORD, KEY_EVENT_RECORD_0, WINDOW_BUFFER_SIZE_RECORD,
    };

    #[test]
    fn console_record_copies_key_and_resize_fields() {
        let mut record: INPUT_RECORD = unsafe { std::mem::zeroed() };
        record.EventType = KEY_EVENT as u16;
        let mut uchar: KEY_EVENT_RECORD_0 = unsafe { std::mem::zeroed() };
        uchar.UnicodeChar = 0xD83D;
        record.Event.KeyEvent.bKeyDown = 1;
        record.Event.KeyEvent.wRepeatCount = 2;
        record.Event.KeyEvent.wVirtualKeyCode = 0xE7;
        record.Event.KeyEvent.wVirtualScanCode = 3;
        record.Event.KeyEvent.uChar = uchar;
        record.Event.KeyEvent.dwControlKeyState = 0x10;
        let ConsoleRecord::Key(key) = console_record(&record) else {
            panic!("expected a key record");
        };
        assert!(key.key_down);
        assert_eq!(
            (key.repeat, key.vk, key.scan, key.ch, key.control_keys),
            (2, 0xE7, 3, 0xD83D, 0x10)
        );

        let mut record: INPUT_RECORD = unsafe { std::mem::zeroed() };
        record.EventType = WINDOW_BUFFER_SIZE_EVENT as u16;
        record.Event.WindowBufferSizeEvent = WINDOW_BUFFER_SIZE_RECORD {
            dwSize: COORD { X: 120, Y: 40 },
        };
        assert!(matches!(
            console_record(&record),
            ConsoleRecord::Resize {
                rows: 40,
                cols: 120
            }
        ));
    }
}
