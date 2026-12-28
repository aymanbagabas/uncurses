//! Unix-specific construction and readiness servicing for [`EventSource`].
//!
//! ## Purpose
//!
//! This module supplies the Unix [`EventSource::new`] implementation and the
//! platform hooks used by the shared source pump: drain the wake self-pipe, read
//! ready bytes, and surface `SIGWINCH` as [`Event::Resize`].
//!
//! ```text
//! [input fd] ─┐
//! [wake pipe] ├─▶ Poller ──▶ EventSource::fill
//! [winch pipe]┘        ├─ wake: Interrupted
//!                      ├─ input: read + decode
//!                      └─ winch: query Winsize + Resize
//! ```
//!
//! ## Key types
//!
//! `UnixWakerInner` owns *both* ends of a non-blocking self-pipe. The shared
//! [`Waker`] wraps it so other threads can interrupt blocking reads without
//! touching decoder state. Both ends live behind the same `Arc` because a
//! `Waker` may outlive its source, and writing to a pipe whose reader has
//! closed raises a synchronous `SIGPIPE`.
//!
//! ## Gotchas
//!
//! The input fd is also used for `TIOCGWINSZ`, so it should refer to the same
//! terminal whose size the caller wants. When in-band resize reports are
//! enabled, [`EventSource::set_handle_resize`] should disable the SIGWINCH path
//! to avoid duplicate resize events.
#![cfg(unix)]

use super::queue::EventQueue;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(feature = "async")]
use std::sync::Arc;
use std::time::Instant;

use super::decode::{Decoder, DecoderFlags};
use super::pending::Pending;
use super::poll::PollFd;
use super::sigwinch as winch;
use super::source::{
    DEFAULT_BUFFER_CAPACITY, DEFAULT_CLIPBOARD_IDLE_TIMEOUT, DEFAULT_ESC_TIMEOUT,
    DEFAULT_PASTE_IDLE_TIMEOUT, DEFAULT_STRING_IDLE_TIMEOUT, EventSource, Input, READY_INPUT,
    READY_SLOTS, READY_WAKE, READY_WINCH, Waker,
};
use crate::event::Event;
use crate::terminal::get_window_size;

pub(super) struct UnixWakerInner {
    /// Write end of the self-pipe. Non-blocking; closed on drop.
    tx: OwnedFd,
    /// Read end, kept here rather than in [`EventSource`] so that it cannot be
    /// closed while a `Waker` clone still holds `tx`. A write to a pipe whose
    /// reader is gone raises a *synchronous* `SIGPIPE` on the calling thread,
    /// which no error handling can intercept — invisible in a Rust binary
    /// (std sets `SIG_IGN` at startup) but fatal inside a C or Go host.
    /// `Waker` is public, `Clone` and `Send`, so it legitimately outlives the
    /// source it came from; sharing both ends behind the same `Arc` makes that
    /// safe instead of merely unlikely.
    rx: OwnedFd,
}

impl UnixWakerInner {
    pub(super) fn new() -> io::Result<Self> {
        let (rx, tx) = make_self_pipe()?;
        Ok(Self { tx, rx })
    }

    pub(super) fn clear(&self) -> io::Result<()> {
        drain_pipe(self.read_fd())
    }

    pub(super) fn read_fd(&self) -> std::os::fd::RawFd {
        self.rx.as_raw_fd()
    }

    pub(super) fn wake(&self) -> io::Result<()> {
        let buf = b"w";
        loop {
            let n = unsafe { libc::write(self.tx.as_raw_fd(), buf.as_ptr() as *const _, 1) };
            if n < 0 {
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::Interrupted => continue,
                    // Pipe full — an earlier wake byte is already pending,
                    // which is all the consumer needs.
                    io::ErrorKind::WouldBlock => return Ok(()),
                    _ => return Err(err),
                }
            }
            return Ok(());
        }
    }
}

// ---------------------------------------------------------------------------
// Unix implementation
// ---------------------------------------------------------------------------

impl<I> EventSource<I>
where
    I: Input,
{
    /// Build a new Unix event source for `input`.
    ///
    /// The handle is used both for byte reads and as the `TIOCGWINSZ` target
    /// when `SIGWINCH` fires, so it should refer to the terminal whose size the
    /// caller cares about. Construction creates two non-blocking self-pipes,
    /// subscribes to the shared SIGWINCH fan-out, and registers the input, wake,
    /// and resize fds with the selected poll backend.
    ///
    /// Timeouts start at [`DEFAULT_ESC_TIMEOUT`], [`DEFAULT_PASTE_IDLE_TIMEOUT`],
    /// [`DEFAULT_CLIPBOARD_IDLE_TIMEOUT`], and [`DEFAULT_STRING_IDLE_TIMEOUT`].
    /// Override them with
    /// [`EventSource::with_esc_timeout`], [`EventSource::with_paste_idle_timeout`],
    /// [`EventSource::with_clipboard_idle_timeout`], and
    /// [`EventSource::with_string_idle_timeout`].
    ///
    /// Resize deduplication starts from the size `input` reports here, so a
    /// `SIGWINCH` that does not actually change the size produces no
    /// [`Event::Resize`].
    ///
    /// Returns any OS error from pipe creation, fd configuration, SIGWINCH
    /// subscription, or poller construction. It does not read from `input`.
    pub fn new(input: I) -> io::Result<Self> {
        let winch_sub = winch::subscribe()?;
        let waker = Waker::new()?;

        // Watch input, wake pipe, and winch pipe — in the fixed index
        // order the pump/ingest path relies on. Detect a tty input fd up
        // front so Darwin can pick the select backend (its kqueue spins
        // on tty character devices).
        let input_fd = input.as_fd().as_raw_fd();
        let input_is_tty = unsafe { libc::isatty(input_fd) } == 1;
        // Seed the resize dedupe with the size we start at, so the first wake
        // reports a resize only if one actually happened. Without this any
        // first wake emits, including one caused by a late handler write that
        // landed in this slot's pooled pipe just after it was leased to us.
        // `None` on a non-tty, where there is no size to compare against.
        let last_size = get_window_size(input.as_fd()).ok();
        let mut fds: [PollFd; READY_SLOTS] = [-1; READY_SLOTS];
        fds[READY_INPUT] = input_fd;
        fds[READY_WAKE] = waker.poll_fd();
        fds[READY_WINCH] = winch_sub.read_fd();
        let poller = super::poll::new_poller(&fds, input_is_tty)?;

        Ok(Self {
            input,
            parser: Decoder::new(DecoderFlags::empty()),
            pending: Pending::with_capacity(DEFAULT_BUFFER_CAPACITY),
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
            winch_sub,
            last_size,
            #[cfg(test)]
            console: Default::default(),
        })
    }

    #[cfg(feature = "async")]
    pub(super) fn waiter_poller(
        &self,
        notification: &Waker,
    ) -> io::Result<Arc<dyn super::poll::Poller>> {
        let input_fd = self.input.as_fd().as_raw_fd();
        let mut fds = [-1; READY_SLOTS + 1];
        fds[READY_INPUT] = input_fd;
        fds[READY_WAKE] = self.waker.poll_fd();
        fds[READY_WINCH] = self.winch_sub.read_fd();
        fds[READY_SLOTS] = notification.poll_fd();
        super::poll::new_poller(&fds, unsafe { libc::isatty(input_fd) } == 1)
    }

    /// Read ready input bytes and run them through the decoder.
    ///
    /// Platform hook for [`EventSource::fill`]. `Interrupted` and `WouldBlock`
    /// reads are treated as a transient absence of bytes. A trailing lone Escape
    /// gets one ready continuation byte before queued events reach the caller.
    /// A zero-length read is surfaced as [`io::ErrorKind::UnexpectedEof`]. If the
    /// pending buffer is already full, it is cleared because its capacity is
    /// the hard cap on one undecoded sequence.
    pub(super) fn drain_input(&mut self, ready_at: Instant) -> io::Result<()> {
        self.read_bytes(self.pending.capacity(), ready_at)?;
        if self.parser.lone_escape_pending() && self.esc_deadline.is_some() {
            let mut ready = [false; READY_SLOTS];
            self.poller
                .poll(&mut ready, Some(std::time::Duration::ZERO))?;
            if ready[READY_INPUT] {
                // One byte resolves Escape or makes it a partial sequence, which
                // gets a readiness check before expiry. Do not drain a new burst.
                self.read_bytes(1, Instant::now())?;
            }
        }
        Ok(())
    }

    fn read_bytes(&mut self, limit: usize, ready_at: Instant) -> io::Result<()> {
        // If the buffer is full and the parser still couldn't extract
        // an event, the contract says the buffer size is the hard cap
        // on any single sequence — drop the buffer silently and resume.
        if self.pending.is_full() {
            self.pending.clear();
            self.parser.clear_escape_state();
            self.esc_deadline = None;
        }
        let spare = self.pending.spare_mut();
        let len = spare.len().min(limit);
        let n = match self.input.read(&mut spare[..len]) {
            Ok(n) => n,
            Err(e) => {
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) {
                    return Ok(());
                }
                return Err(e);
            }
        };
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "input closed"));
        }
        self.pending.advance_written(n);
        #[cfg(debug_assertions)]
        {
            let s = self.pending.slice();
            crate::trace::tee_input(&s[s.len() - n..]);
        }
        self.drain_parser(ready_at);
        Ok(())
    }

    pub(super) fn handle_winch(&mut self) -> io::Result<()> {
        drain_pipe(self.winch_sub.read_fd())?;
        // When in-band resize reporting is enabled the host disables
        // this path; the terminal delivers resizes through the decoder
        // instead, so emitting here too would duplicate every event.
        if !self.handle_resize {
            return Ok(());
        }
        let new_size = match get_window_size(self.input.as_fd()) {
            Ok(sz) => sz,
            Err(_) => return Ok(()),
        };
        if Some(new_size) == self.last_size {
            return Ok(());
        }
        self.last_size = Some(new_size);
        self.emit(Event::Resize(new_size));
        Ok(())
    }
}

pub(super) fn make_self_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pipe(2) just produced two fresh, owned fds.
    let rx = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let tx = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    set_nonblock_cloexec(rx.as_raw_fd())?;
    set_nonblock_cloexec(tx.as_raw_fd())?;
    Ok((rx, tx))
}

fn set_nonblock_cloexec(fd: i32) -> io::Result<()> {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd_flags = libc::fcntl(fd, libc::F_GETFD);
        if fd_flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(super) fn drain_pipe(fd: i32) -> io::Result<()> {
    let mut buf = [0u8; 32];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut _, buf.len()) };
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "wake pipe closed",
            ));
        } else if n < 0 {
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => return Ok(()),
                _ => return Err(error),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::SequenceKind;
    use crate::event::{KeyCode, KeyModifiers};
    use std::fs::File;
    use std::os::fd::FromRawFd;
    use std::thread;
    use std::time::Duration;
    use std::time::Instant;

    fn make_pipe() -> (File, File) {
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert_eq!(rc, 0, "pipe() failed");
        // SAFETY: pipe(2) produced two fresh, owned fds.
        let rx = unsafe { File::from_raw_fd(fds[0]) };
        let tx = unsafe { File::from_raw_fd(fds[1]) };
        (rx, tx)
    }

    fn write_byte(f: &File, byte: u8) {
        let n = unsafe { libc::write(f.as_raw_fd(), &byte as *const _ as *const _, 1) };
        assert_eq!(n, 1);
    }

    fn write_bytes(f: &File, bytes: &[u8]) {
        let n = unsafe { libc::write(f.as_raw_fd(), bytes.as_ptr() as *const _, bytes.len()) };
        assert_eq!(n, bytes.len() as isize);
    }

    fn new_reader(input: File) -> EventSource<File> {
        EventSource::new(input)
            .unwrap()
            .with_esc_timeout(Duration::from_millis(50))
    }

    #[test]
    fn read_timeout_returns_events_and_reports_timeouts_and_wakes() {
        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx);
        assert_eq!(src.read_timeout(Duration::ZERO).unwrap(), None);

        write_bytes(&tx, b"ab");
        for expected in ['a', 'b'] {
            let event = src.read_timeout(Duration::from_secs(5)).unwrap().unwrap();
            assert!(matches!(&event, Event::KeyPress(key) if key.char() == Some(expected)));
        }

        src.waker().wake().unwrap();
        assert_eq!(src.read_timeout(Duration::from_secs(5)).unwrap(), None);
    }

    #[test]
    fn vt_input_stays_enabled_and_decodes_vt_bytes() {
        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx);
        src.set_vt_input(false);
        assert!(src.vt_input());
        write_bytes(&tx, b"\x1b[A");
        assert!(src.poll(Some(Duration::from_secs(1))).unwrap());
        match src.read().unwrap() {
            Event::KeyPress(k) => assert_eq!(k.code, KeyCode::Up),
            other => panic!("unexpected event {:?}", other),
        }
    }

    #[test]
    fn reads_event_from_input_fd() {
        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx);
        write_byte(&tx, b'a');
        assert!(src.poll(Some(Duration::from_secs(1))).unwrap());
        let ev = src.read().unwrap();
        match ev {
            Event::KeyPress(k) => assert_eq!(k.code, KeyCode::Char('a')),
            other => panic!("unexpected event {:?}", other),
        }
    }

    #[test]
    fn cursor_reports_and_f3_preserve_event_order() {
        use crate::event::Key;
        use crate::layout::Position;

        let cpr = |x, y, page| Event::CursorPosition {
            position: Position::new(x, y),
            page,
        };
        let f3 = |modifiers| Event::KeyPress(Key::new(KeyCode::F(3), modifiers));
        for prefix in [b"\x1b[".as_slice(), b"\x9b".as_slice()] {
            for (body, expected) in [
                ("R", Some(vec![f3(KeyModifiers::empty())])),
                ("1R", Some(vec![f3(KeyModifiers::empty())])),
                ("1;5R", Some(vec![f3(KeyModifiers::CTRL), cpr(4, 0, 0)])),
                ("5;10R", Some(vec![cpr(9, 4, 0)])),
                ("1;17R", Some(vec![cpr(16, 0, 0)])),
                ("?1;5R", Some(vec![cpr(4, 0, 0)])),
                ("?5;10;2R", Some(vec![cpr(9, 4, 2)])),
                ("?5;10;R", Some(vec![cpr(9, 4, 0)])),
                ("?1;5;2;3R", Some(vec![cpr(4, 0, 2)])),
                ("1;2;3R", None),
                ("?R", None),
                (">1;5R", None),
                ("?1;5 R", None),
            ] {
                let mut wire = [prefix, body.as_bytes()].concat();
                let mut expected = expected.unwrap_or_else(|| {
                    vec![Event::Unknown {
                        kind: SequenceKind::Csi,
                        bytes: body.as_bytes().to_vec(),
                    }]
                });
                wire.push(b'x');
                expected.push(Event::KeyPress(Key::new(
                    KeyCode::Char('x'),
                    KeyModifiers::empty(),
                )));
                let (rx, tx) = make_pipe();
                let mut src = new_reader(rx);
                write_bytes(&tx, &wire);
                for event in expected {
                    assert!(src.poll(Some(Duration::from_secs(1))).unwrap(), "{wire:?}");
                    assert_eq!(src.read().unwrap(), event, "{wire:?}");
                }
                assert!(src.try_read().is_none(), "{wire:?}");
            }
        }
    }

    #[test]
    fn timeout_returns_none() {
        let (rx, _tx) = make_pipe();
        let mut src = new_reader(rx);
        let start = Instant::now();
        let res = src.poll(Some(Duration::from_millis(10))).unwrap();
        let elapsed = start.elapsed();
        assert!(!res);
        assert!(elapsed >= Duration::from_millis(5));
    }

    #[test]
    fn waker_interrupts_blocking_read() {
        let (rx, _tx) = make_pipe();
        let mut src = new_reader(rx);
        let waker = src.waker();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            waker.wake().unwrap();
        });
        let err = src.read().expect_err("should be Interrupted");
        handle.join().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn ready_input_preserves_a_simultaneous_wake() {
        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx);
        write_bytes(&tx, b"ab");
        src.waker().wake().unwrap();
        assert!(src.poll(Some(Duration::ZERO)).unwrap());
        for code in [KeyCode::Char('a'), KeyCode::Char('b')] {
            assert!(matches!(src.read().unwrap(), Event::KeyPress(key) if key.code == code));
        }
        assert_eq!(
            src.fill(Some(Duration::ZERO)).unwrap_err().kind(),
            io::ErrorKind::Interrupted,
        );
        src.fill(Some(Duration::ZERO)).unwrap();
        assert!(src.try_read().is_none());
    }

    #[test]
    fn wake_after_poll_snapshot_waits_for_the_next_pass() {
        use super::super::poll::Poller;
        use std::sync::Arc;

        struct WakeAfterPoll {
            poller: Arc<dyn Poller>,
            waker: Waker,
        }

        impl Poller for WakeAfterPoll {
            fn new(_: &[PollFd]) -> io::Result<Self> {
                unreachable!("wrap an existing poller")
            }

            fn poll(&self, ready: &mut [bool], timeout: Option<Duration>) -> io::Result<usize> {
                let count = self.poller.poll(ready, timeout)?;
                assert!(!ready[READY_WAKE]);
                self.waker.wake()?;
                Ok(count)
            }
        }

        for bytes in [b"".as_slice(), b"a"] {
            let (rx, tx) = make_pipe();
            let mut src = new_reader(rx);
            write_bytes(&tx, bytes);
            let poller = Arc::clone(&src.poller);
            src.poller = Arc::new(WakeAfterPoll {
                poller: Arc::clone(&poller),
                waker: src.waker(),
            });
            let result = src.fill(Some(Duration::ZERO));
            result.unwrap();
            if !bytes.is_empty() {
                assert!(
                    matches!(src.try_read(), Some(Event::KeyPress(key)) if key.code == KeyCode::Char('a'))
                );
            }
            src.poller = poller;
            assert_eq!(
                src.fill(Some(Duration::ZERO)).unwrap_err().kind(),
                io::ErrorKind::Interrupted,
            );
            src.fill(Some(Duration::ZERO)).unwrap();
            assert!(src.try_read().is_none());
        }
    }

    #[test]
    fn ready_resize_preserves_a_simultaneous_wake() {
        let Some((_master, slave)) = crate::testutil::open_pty_pair() else {
            eprintln!("skipping resize/wake regression: no usable PTY");
            return;
        };
        let mut src = new_reader(slave);
        src.last_size = None;
        assert_eq!(unsafe { libc::raise(libc::SIGWINCH) }, 0);
        src.waker().wake().unwrap();
        assert!(src.poll(Some(Duration::ZERO)).unwrap());
        assert!(matches!(src.try_read(), Some(Event::Resize(_))));
        assert_eq!(
            src.fill(Some(Duration::ZERO)).unwrap_err().kind(),
            io::ErrorKind::Interrupted,
        );
        src.fill(Some(Duration::ZERO)).unwrap();
        assert!(src.try_read().is_none());
    }

    #[test]
    fn repeated_wakes_do_not_starve_input() {
        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx);
        let waker = src.waker();
        for _ in 0..100 {
            write_byte(&tx, b'x');
            waker.wake().unwrap();
            assert!(src.poll(Some(Duration::ZERO)).unwrap());
            assert!(
                matches!(src.try_read(), Some(Event::KeyPress(key)) if key.code == KeyCode::Char('x'))
            );
        }
        assert_eq!(
            src.fill(Some(Duration::ZERO)).unwrap_err().kind(),
            io::ErrorKind::Interrupted,
        );
        src.fill(Some(Duration::ZERO)).unwrap();
        assert!(src.try_read().is_none());
    }

    #[test]
    fn queued_events_preserve_wakes_in_poll_and_read() {
        for use_poll in [false, true] {
            let (rx, tx) = make_pipe();
            let mut src = new_reader(rx);
            write_bytes(&tx, b"ab");
            assert!(src.poll(Some(Duration::ZERO)).unwrap());
            src.waker().wake().unwrap();
            let event = if use_poll {
                assert!(src.poll(Some(Duration::ZERO)).unwrap());
                src.try_read().unwrap()
            } else {
                src.read().unwrap()
            };
            assert!(matches!(event, Event::KeyPress(k) if k.code == KeyCode::Char('a')));
            assert!(
                matches!(src.try_read(), Some(Event::KeyPress(k)) if k.code == KeyCode::Char('b'))
            );
            assert_eq!(
                src.fill(Some(Duration::ZERO)).unwrap_err().kind(),
                io::ErrorKind::Interrupted,
            );
            src.fill(Some(Duration::ZERO)).unwrap();

            src.waker().wake().unwrap();
            assert_eq!(src.read().unwrap_err().kind(), io::ErrorKind::Interrupted);
            src.fill(Some(Duration::ZERO)).unwrap();
        }
    }

    #[test]
    fn escape_before_a_partial_utf8_character_times_out() {
        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx);
        write_bytes(&tx, b"\x1b\xc3");
        let started = Instant::now();
        let event = src.read_timeout(Duration::from_secs(5)).unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(matches!(&event, Event::KeyPress(key) if key.code == KeyCode::Escape));
        // The partial character is reported as raw bytes, as without the Escape.
        let event = src.read_timeout(Duration::ZERO).unwrap().unwrap();
        assert!(
            matches!(&event, Event::Unknown { bytes, .. } if bytes == b"\xc3"),
            "{event:?}"
        );
    }

    #[test]
    fn set_esc_timeout_moves_a_waiting_escape_deadline() {
        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx).with_esc_timeout(Duration::from_secs(60));
        write_byte(&tx, 0x1b);
        assert!(!src.poll(Some(Duration::ZERO)).unwrap());
        let deadline = src.esc_deadline.unwrap();

        src.set_esc_timeout(Duration::from_secs(30));
        assert_eq!(src.esc_timeout(), Duration::from_secs(30));
        assert_eq!(src.esc_deadline, Some(deadline - Duration::from_secs(30)));

        // A zero timeout makes the waiting Escape due on the next poll.
        src.set_esc_timeout(Duration::ZERO);
        assert!(src.poll(Some(Duration::ZERO)).unwrap());
        let event = src.try_read().unwrap();
        assert!(matches!(&event, Event::KeyPress(key) if key.code == KeyCode::Escape));
    }

    #[test]
    fn set_esc_timeout_to_zero_reads_a_waiting_continuation_first() {
        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx).with_esc_timeout(Duration::from_secs(60));
        write_byte(&tx, 0x1b);
        assert!(!src.poll(Some(Duration::ZERO)).unwrap());
        write_byte(&tx, b'a');
        src.set_esc_timeout(Duration::ZERO);
        let event = src.read_timeout(Duration::ZERO).unwrap().unwrap();
        let key = event.as_key().unwrap();
        assert_eq!(key.code, KeyCode::Char('a'));
        assert_eq!(key.modifiers, KeyModifiers::ALT);
        assert!(src.try_read().is_none());
    }

    #[test]
    fn zero_esc_timeout_resolves_by_readiness() {
        let read_now = |bytes: &[u8]| {
            let (rx, tx) = make_pipe();
            let mut src = new_reader(rx).with_esc_timeout(Duration::ZERO);
            write_bytes(&tx, bytes);
            assert!(src.poll(Some(Duration::ZERO)).unwrap(), "{bytes:?}");
            let mut keys = Vec::new();
            while let Some(event) = src.try_read() {
                let key = event.as_key().unwrap();
                keys.push((key.code, key.modifiers));
            }
            (src, tx, keys)
        };

        // A lone Escape resolves in the poll that reads it.
        let (mut src, tx, keys) = read_now(b"\x1b");
        assert_eq!(keys, [(KeyCode::Escape, KeyModifiers::empty())]);
        // A later key stays a separate key.
        write_byte(&tx, b'a');
        assert!(src.poll(Some(Duration::ZERO)).unwrap());
        let key = src.try_read().unwrap();
        let key = key.as_key().unwrap();
        assert_eq!(
            (key.code, key.modifiers),
            (KeyCode::Char('a'), KeyModifiers::empty())
        );

        // Input in the same write continues the Escape.
        let (_, _, keys) = read_now(b"\x1ba");
        assert_eq!(keys, [(KeyCode::Char('a'), KeyModifiers::ALT)]);
        let (_, _, keys) = read_now(b"\x1b[A");
        assert_eq!(keys, [(KeyCode::Up, KeyModifiers::empty())]);
    }

    #[test]
    fn expired_sequences_preserve_wakes() {
        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx).with_esc_timeout(Duration::ZERO);
        write_bytes(&tx, b"\x1b[");
        assert!(!src.poll(Some(Duration::ZERO)).unwrap());
        src.waker().wake().unwrap();
        assert!(src.poll(Some(Duration::ZERO)).unwrap());
        assert!(src.try_read().is_some());
        while src.try_read().is_some() {}
        assert_eq!(
            src.fill(Some(Duration::ZERO)).unwrap_err().kind(),
            io::ErrorKind::Interrupted,
        );
        src.fill(Some(Duration::ZERO)).unwrap();
    }

    #[test]
    fn wakes_coalesce_and_try_read_leaves_them_pending() {
        let (rx, _tx) = make_pipe();
        let mut src = new_reader(rx);
        for _ in 0..10 {
            src.waker().wake().unwrap();
        }
        src.unread(Event::PasteStart);
        assert_eq!(src.try_read(), Some(Event::PasteStart));
        assert_eq!(src.read().unwrap_err().kind(), io::ErrorKind::Interrupted);
        src.fill(Some(Duration::ZERO)).unwrap();
        src.waker().wake().unwrap();
        assert_eq!(src.read().unwrap_err().kind(), io::ErrorKind::Interrupted);
        src.fill(Some(Duration::ZERO)).unwrap();
    }

    #[test]
    fn eof_and_expired_input_take_priority_over_wakes() {
        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx).with_esc_timeout(Duration::ZERO);
        write_bytes(&tx, b"\x1b[");
        assert!(!src.poll(Some(Duration::ZERO)).unwrap());
        drop(tx);
        // Concurrent fork tests can briefly retain the pipe's write end.
        let eof = super::super::poll::new_poller(&[src.input.as_raw_fd()], false).unwrap();
        assert_eq!(
            eof.poll(&mut [false], Some(Duration::from_secs(2)))
                .unwrap(),
            1
        );
        src.waker().wake().unwrap();
        assert!(src.poll(Some(Duration::ZERO)).unwrap());
        assert!(src.try_read().is_some());
        while src.try_read().is_some() {}
        assert_eq!(src.read().unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(src.read().unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        let mut ready = [false; READY_SLOTS];
        src.poller.poll(&mut ready, Some(Duration::ZERO)).unwrap();
        assert!(ready[READY_WAKE]);
    }

    #[test]
    fn ready_resize_and_input_both_survive_a_wake() {
        let Some((master, slave)) = crate::testutil::open_pty_pair() else {
            eprintln!("skipping resize/input/wake regression: no usable PTY");
            return;
        };
        let mut raw = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut raw) }, 0);
        unsafe { libc::cfmakeraw(&mut raw) };
        assert_eq!(
            unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &raw) },
            0
        );
        let mut src = new_reader(slave);
        src.last_size = None;
        write_byte(&master, b'x');
        // A PTY write can return before the slave becomes readable.
        let input = super::super::poll::new_poller(&[src.input.as_raw_fd()], true).unwrap();
        assert_eq!(
            input
                .poll(&mut [false], Some(Duration::from_secs(2)))
                .unwrap(),
            1
        );
        assert_eq!(unsafe { libc::raise(libc::SIGWINCH) }, 0);
        src.waker().wake().unwrap();
        assert!(src.poll(Some(Duration::from_secs(1))).unwrap());
        assert!(matches!(src.try_read(), Some(Event::Resize(_))));
        assert!(matches!(src.read().unwrap(), Event::KeyPress(k) if k.code == KeyCode::Char('x')));
        assert_eq!(
            src.fill(Some(Duration::ZERO)).unwrap_err().kind(),
            io::ErrorKind::Interrupted,
        );
        src.fill(Some(Duration::ZERO)).unwrap();
        assert!(src.try_read().is_none());
    }

    #[test]
    fn simultaneous_wake_preserves_partial_input() {
        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx);
        write_bytes(&tx, b"\x1b[");
        src.waker().wake().unwrap();
        let error = src.fill(Some(Duration::ZERO)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(src.pending.slice(), b"\x1b[");
        write_byte(&tx, b'A');
        assert!(src.poll(Some(Duration::ZERO)).unwrap());
        assert!(matches!(src.try_read(), Some(Event::KeyPress(key)) if key.code == KeyCode::Up));
    }

    #[test]
    fn queued_escape_continuation_survives_batch_boundary() {
        struct ShortReads(File);

        impl std::os::fd::AsFd for ShortReads {
            fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
                self.0.as_fd()
            }
        }

        impl std::io::Read for ShortReads {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let len = buf.len().min(64);
                self.0.read(&mut buf[..len])
            }
        }

        let (rx, tx) = make_pipe();
        let mut src = EventSource::new(ShortReads(rx))
            .unwrap()
            .with_esc_timeout(Duration::ZERO);
        write_bytes(&tx, &b"\x1b[B".repeat(29));
        src.waker().wake().unwrap();
        assert!(src.poll(Some(Duration::ZERO)).unwrap());
        for _ in 0..29 {
            assert!(src.poll(Some(Duration::from_secs(1))).unwrap());
            assert!(
                matches!(src.read().unwrap(), Event::KeyPress(key) if key.code == KeyCode::Down)
            );
        }
        assert!(src.try_read().is_none());
        assert_eq!(
            src.fill(Some(Duration::ZERO)).unwrap_err().kind(),
            io::ErrorKind::Interrupted,
        );
    }

    #[test]
    fn esc_resolves_before_late_continuation_byte() {
        // A buffered partial ESC whose deadline elapses must resolve to a
        // bare Esc before a continuation byte that arrives afterward is
        // read, so the two never merge into an Alt-modified key.
        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx); // 50ms esc timeout
        write_bytes(&tx, b"\x1b");
        // Drain the lone ESC so its disambiguation deadline is armed; the
        // queue stays empty because the sequence is still partial.
        assert!(!src.poll(Some(Duration::from_millis(0))).unwrap());
        // Let the deadline elapse without draining, then deliver a byte
        // that would otherwise complete an ESC-prefixed sequence.
        thread::sleep(Duration::from_millis(80));
        write_bytes(&tx, b"a");
        let first = src.read().unwrap();
        assert!(
            matches!(&first, Event::KeyPress(k) if k.code == KeyCode::Escape),
            "expected bare Esc, got {:?}",
            first
        );
        let second = src.read().unwrap();
        assert!(
            matches!(&second, Event::KeyPress(k) if k.code == KeyCode::Char('a')),
            "expected 'a', got {:?}",
            second
        );
    }

    #[test]
    fn ambiguous_introducers_expire_as_alt_keys() {
        use crate::event::{Key, KeyModifiers};

        for flags in [DecoderFlags::empty(), DecoderFlags::CTRL_OPEN_BRACKET] {
            for byte in b"[O]P_X^" {
                let (rx, tx) = make_pipe();
                let mut src = new_reader(rx)
                    .with_esc_timeout(Duration::ZERO)
                    .with_decoder_flags(flags);
                write_bytes(&tx, &[0x1b, *byte]);
                src.fill(Some(Duration::ZERO)).unwrap();
                assert!(src.try_read().is_none());
                src.fill(Some(Duration::ZERO)).unwrap();
                assert_eq!(
                    src.try_read(),
                    Some(Event::KeyPress(
                        Key::new(KeyCode::Char(*byte as char), KeyModifiers::ALT).normalized()
                    )),
                );
                assert!(src.try_read().is_none());
            }
        }
    }

    #[test]
    fn expired_input_is_delivered_before_eof() {
        use crate::event::{Key, KeyModifiers};

        for (input, expected) in [
            (
                b"\x1b[".as_slice(),
                Some(Event::KeyPress(Key::new(
                    KeyCode::Char('['),
                    KeyModifiers::ALT,
                ))),
            ),
            (b"\x1b]q", None),
        ] {
            for expired in [false, true] {
                let (rx, tx) = make_pipe();
                let timeout = if expired {
                    Duration::ZERO
                } else {
                    Duration::from_secs(60)
                };
                let mut src = new_reader(rx).with_esc_timeout(timeout);
                write_bytes(&tx, input);
                assert!(!src.poll(Some(Duration::ZERO)).unwrap());
                drop(tx);

                if expired && let Some(expected) = &expected {
                    assert_eq!(&src.read().unwrap(), expected);
                }
                assert_eq!(src.read().unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
                assert!(src.try_read().is_none());
            }
        }
    }

    #[test]
    fn expired_input_is_delivered_before_other_read_errors() {
        use crate::event::{Key, KeyModifiers};

        struct ErrorAfterRead {
            input: File,
            fail: bool,
        }

        impl std::os::fd::AsFd for ErrorAfterRead {
            fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
                self.input.as_fd()
            }
        }

        impl std::io::Read for ErrorAfterRead {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.fail {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                self.fail = true;
                self.input.read(buf)
            }
        }

        for (input, expected) in [
            (
                b"\x1b[".as_slice(),
                Some(Event::KeyPress(Key::new(
                    KeyCode::Char('['),
                    KeyModifiers::ALT,
                ))),
            ),
            (b"\x1b]q", None),
        ] {
            let (rx, tx) = make_pipe();
            let mut src = EventSource::new(ErrorAfterRead {
                input: rx,
                fail: false,
            })
            .unwrap()
            .with_esc_timeout(Duration::ZERO);
            write_bytes(&tx, input);
            assert!(!src.poll(Some(Duration::ZERO)).unwrap());
            write_byte(&tx, b'x');

            if let Some(expected) = expected {
                assert_eq!(src.read().unwrap(), expected);
            }
            assert_eq!(src.read().unwrap_err().raw_os_error(), Some(libc::EIO));
            assert!(src.try_read().is_none());
        }
    }

    #[test]
    fn expired_introducers_preserve_following_keys() {
        use crate::event::{Key, KeyModifiers};

        for intro in b"[]OP_X^" {
            for (next, key) in [
                (
                    b"\x1b[A".as_slice(),
                    Key::new(KeyCode::Up, KeyModifiers::empty()),
                ),
                (
                    b"\x1ba".as_slice(),
                    Key::new(KeyCode::Char('a'), KeyModifiers::ALT),
                ),
            ] {
                let (rx, tx) = make_pipe();
                let mut src = new_reader(rx);
                write_bytes(&tx, &[0x1b, *intro]);
                src.fill(Some(Duration::ZERO)).unwrap();
                src.esc_deadline = Some(Instant::now() - Duration::from_secs(1));
                write_bytes(&tx, next);
                assert_eq!(
                    src.read().unwrap(),
                    Event::KeyPress(
                        Key::new(KeyCode::Char(*intro as char), KeyModifiers::ALT).normalized()
                    ),
                    "intro={intro:#x}, next={next:?}",
                );
                assert_eq!(src.read().unwrap(), Event::KeyPress(key.normalized()));
                assert!(src.try_read().is_none());
            }
        }
    }

    #[test]
    fn escape_before_incomplete_sequences_has_separate_timeout() {
        use crate::event::{Key, KeyModifiers};

        for (prefix, suffix, expected) in [
            (
                b"\x1b\x1b[20".as_slice(),
                b"0~first split\nsecond split\x1b[201~".as_slice(),
                vec![
                    Event::PasteStart,
                    Event::PasteChunk(b"first split\nsecond split".to_vec()),
                    Event::PasteEnd { complete: true },
                ],
            ),
            (
                b"\x1b\x1bO",
                b"A",
                vec![Event::KeyPress(Key::new(
                    KeyCode::Up,
                    KeyModifiers::empty(),
                ))],
            ),
        ] {
            let (rx, tx) = make_pipe();
            let mut src = new_reader(rx).with_esc_timeout(Duration::from_secs(60));
            write_bytes(&tx, prefix);
            assert!(!src.poll(Some(Duration::ZERO)).unwrap());
            src.esc_deadline = Some(Instant::now() - Duration::from_secs(1));
            assert!(src.poll(Some(Duration::ZERO)).unwrap());
            assert_eq!(
                src.try_read(),
                Some(Event::KeyPress(Key::new(
                    KeyCode::Escape,
                    KeyModifiers::empty()
                ))),
                "{prefix:?}"
            );
            assert_eq!(src.try_read(), None, "{prefix:?}");
            assert!(!src.poll(Some(Duration::ZERO)).unwrap(), "{prefix:?}");
            write_bytes(&tx, suffix);
            let mut events = Vec::new();
            while src.poll(Some(Duration::ZERO)).unwrap() {
                events.push(src.try_read().unwrap());
            }
            assert_eq!(events, expected, "{prefix:?}");
        }
    }

    #[test]
    fn ready_csi_continuation_does_not_inherit_an_expired_escape_prefix() {
        use crate::event::{Key, KeyModifiers};

        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx).with_esc_timeout(Duration::from_secs(60));
        write_bytes(&tx, b"\x1b\x1b[");
        assert!(!src.poll(Some(Duration::ZERO)).unwrap());

        src.esc_deadline = Some(Instant::now() - Duration::from_secs(1));
        write_bytes(&tx, b"A");
        for code in [KeyCode::Escape, KeyCode::Up] {
            assert!(src.poll(Some(Duration::ZERO)).unwrap());
            assert_eq!(
                src.try_read(),
                Some(Event::KeyPress(Key::new(code, KeyModifiers::empty())))
            );
        }
        assert!(src.try_read().is_none());
    }

    #[test]
    fn escape_prefix_preserves_alt_keys_before_timeout() {
        use crate::event::{Key, KeyModifiers};

        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx).with_esc_timeout(Duration::from_secs(60));
        write_bytes(&tx, b"\x1b\x1b[20");
        assert!(!src.poll(Some(Duration::ZERO)).unwrap());
        write_bytes(&tx, b"~");
        assert!(src.poll(Some(Duration::ZERO)).unwrap());
        assert_eq!(
            src.try_read(),
            Some(Event::KeyPress(Key::new(KeyCode::F(9), KeyModifiers::ALT))),
        );
        assert_eq!(src.try_read(), None);
    }

    #[test]
    fn escape_before_sequence_respects_ctrl_open_bracket() {
        use crate::event::{Key, KeyModifiers};

        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx)
            .with_esc_timeout(Duration::ZERO)
            .with_decoder_flags(DecoderFlags::CTRL_OPEN_BRACKET);
        write_bytes(&tx, b"\x1b\x1bO");
        assert!(!src.poll(Some(Duration::ZERO)).unwrap());
        assert!(src.poll(Some(Duration::ZERO)).unwrap());
        assert_eq!(
            src.try_read(),
            Some(Event::KeyPress(
                Key::new(KeyCode::Char('['), KeyModifiers::CTRL).normalized()
            ))
        );
        write_bytes(&tx, b"A");
        assert!(src.poll(Some(Duration::ZERO)).unwrap());
        assert_eq!(
            src.try_read(),
            Some(Event::KeyPress(Key::new(
                KeyCode::Up,
                KeyModifiers::empty()
            )))
        );
    }

    #[test]
    fn separate_sequence_expires_only_after_its_own_timeout() {
        use crate::event::{Key, KeyModifiers};

        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx).with_esc_timeout(Duration::from_secs(60));
        write_bytes(&tx, b"\x1b\x1bO");
        assert!(!src.poll(Some(Duration::ZERO)).unwrap());
        src.esc_deadline = Some(Instant::now() - Duration::from_secs(1));
        assert!(src.poll(Some(Duration::ZERO)).unwrap());
        assert_eq!(
            src.try_read(),
            Some(Event::KeyPress(Key::new(
                KeyCode::Escape,
                KeyModifiers::empty()
            ))),
        );
        assert!(!src.poll(Some(Duration::ZERO)).unwrap());
        src.esc_deadline = Some(Instant::now() - Duration::from_secs(1));
        assert!(src.poll(Some(Duration::ZERO)).unwrap());
        assert_eq!(
            src.try_read(),
            Some(Event::KeyPress(
                Key::new(KeyCode::Char('O'), KeyModifiers::ALT).normalized()
            )),
        );
        assert_eq!(src.try_read(), None);
    }

    #[test]
    fn expired_escape_prefix_and_sequence_are_delivered_before_eof() {
        use crate::event::{Key, KeyModifiers};

        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx).with_esc_timeout(Duration::from_secs(60));
        write_bytes(&tx, b"\x1b\x1b[");
        assert!(!src.poll(Some(Duration::ZERO)).unwrap());
        src.esc_deadline = Some(Instant::now() - Duration::from_secs(1));
        drop(tx);
        assert_eq!(
            src.read().unwrap(),
            Event::KeyPress(Key::new(KeyCode::Escape, KeyModifiers::empty()))
        );
        assert_eq!(
            src.read().unwrap(),
            Event::KeyPress(Key::new(KeyCode::Char('['), KeyModifiers::ALT).normalized())
        );
        assert_eq!(src.read().unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn separated_sequence_is_delivered_before_later_eof() {
        use crate::event::{Key, KeyModifiers};

        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx).with_esc_timeout(Duration::from_secs(60));
        write_bytes(&tx, b"\x1b\x1b[");
        assert!(!src.poll(Some(Duration::ZERO)).unwrap());
        src.esc_deadline = Some(Instant::now() - Duration::from_secs(1));
        assert!(src.poll(Some(Duration::ZERO)).unwrap());
        assert_eq!(
            src.try_read(),
            Some(Event::KeyPress(Key::new(
                KeyCode::Escape,
                KeyModifiers::empty()
            )))
        );
        drop(tx);
        assert_eq!(
            src.read().unwrap(),
            Event::KeyPress(Key::new(KeyCode::Char('['), KeyModifiers::ALT).normalized())
        );
        assert_eq!(src.read().unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn separated_short_string_does_not_emit_an_event_at_eof() {
        use crate::event::{Key, KeyModifiers};

        for intro in *b"]P_X^" {
            let (rx, tx) = make_pipe();
            let mut src = new_reader(rx).with_esc_timeout(Duration::from_secs(60));
            write_bytes(&tx, &[0x1b, 0x1b, intro]);
            assert!(!src.poll(Some(Duration::ZERO)).unwrap());
            src.esc_deadline = Some(Instant::now() - Duration::from_secs(1));
            assert!(src.poll(Some(Duration::ZERO)).unwrap());
            assert_eq!(
                src.try_read(),
                Some(Event::KeyPress(Key::new(
                    KeyCode::Escape,
                    KeyModifiers::empty()
                )))
            );
            write_bytes(&tx, b"x");
            assert!(!src.poll(Some(Duration::ZERO)).unwrap());
            drop(tx);
            assert_eq!(
                src.read().unwrap_err().kind(),
                io::ErrorKind::UnexpectedEof,
                "{intro:?}"
            );
            assert!(src.try_read().is_none());
        }
    }

    #[test]
    fn escape_prefix_leaves_room_for_a_full_size_sequence() {
        use crate::event::{Key, KeyModifiers};

        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx).with_esc_timeout(Duration::from_secs(60));
        let mut input = b"\x1b\x1b[".to_vec();
        input.resize(DEFAULT_BUFFER_CAPACITY, b'0');
        for chunk in input.chunks(1024) {
            write_bytes(&tx, chunk);
            assert!(!src.poll(Some(Duration::ZERO)).unwrap());
        }

        write_bytes(&tx, b"z");
        assert_eq!(
            src.read().unwrap(),
            Event::KeyPress(Key::new(KeyCode::Escape, KeyModifiers::empty()))
        );
        let mut body = input.split_off(3);
        body.push(b'z');
        assert_eq!(
            src.try_read(),
            Some(Event::Unknown {
                kind: SequenceKind::Csi,
                bytes: body,
            })
        );
        assert!(src.try_read().is_none());
    }

    #[test]
    fn nested_escape_prefixes_share_the_expired_deadline() {
        use crate::event::{Key, KeyModifiers};

        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx).with_esc_timeout(Duration::from_secs(60));
        write_bytes(&tx, b"\x1b\x1b\x1b\x1b[20");
        assert!(!src.poll(Some(Duration::ZERO)).unwrap());
        src.esc_deadline = Some(Instant::now() - Duration::from_secs(1));
        assert!(src.poll(Some(Duration::ZERO)).unwrap());
        assert_eq!(
            src.try_read(),
            Some(Event::KeyPress(Key::new(
                KeyCode::Escape,
                KeyModifiers::empty()
            )))
        );
        assert_eq!(
            src.try_read(),
            Some(Event::KeyPress(Key::new(
                KeyCode::Escape,
                KeyModifiers::ALT
            )))
        );
        assert_eq!(src.try_read(), None);
        write_bytes(&tx, b"0~x\x1b[201~");
        assert_eq!(src.read().unwrap(), Event::PasteStart);
        assert_eq!(src.read().unwrap(), Event::PasteChunk(b"x".to_vec()));
        assert_eq!(src.read().unwrap(), Event::PasteEnd { complete: true });
    }

    #[test]
    fn expired_prefixes_match_bare_escape_decoding() {
        for flags in [DecoderFlags::empty(), DecoderFlags::CTRL_OPEN_BRACKET] {
            for count in 1..=6 {
                let mut decoder = Decoder::new(flags);
                assert!(decoder.parse(&vec![0x1b; count]).is_empty());
                let expected = decoder.drain();

                let (rx, tx) = make_pipe();
                let mut src = new_reader(rx)
                    .with_esc_timeout(Duration::ZERO)
                    .with_decoder_flags(flags);
                let mut input = vec![0x1b; count + 1];
                input.extend_from_slice(b"[20");
                write_bytes(&tx, &input);
                assert!(!src.poll(Some(Duration::ZERO)).unwrap());
                assert!(src.poll(Some(Duration::ZERO)).unwrap());
                assert_eq!(
                    std::iter::from_fn(|| src.try_read()).collect::<Vec<_>>(),
                    expected,
                    "flags={flags:?}, count={count}"
                );
            }
        }
    }

    #[test]
    fn nested_bare_escapes_resolve_together() {
        use crate::event::{Key, KeyModifiers};

        let alt_escape = Event::KeyPress(Key::new(KeyCode::Escape, KeyModifiers::ALT));
        let escape = Event::KeyPress(Key::new(KeyCode::Escape, KeyModifiers::empty()));
        for (input, expected) in [
            (b"\x1b\x1b".as_slice(), vec![alt_escape.clone()]),
            (b"\x1b\x1b\x1b", vec![escape, alt_escape]),
        ] {
            let (rx, tx) = make_pipe();
            let mut src = new_reader(rx).with_esc_timeout(Duration::ZERO);
            write_bytes(&tx, input);
            assert!(!src.poll(Some(Duration::ZERO)).unwrap());
            assert!(src.poll(Some(Duration::ZERO)).unwrap());
            assert_eq!(
                std::iter::from_fn(|| src.try_read()).collect::<Vec<_>>(),
                expected,
                "{input:?}"
            );
        }
    }

    #[test]
    fn ready_continuations_refresh_sequence_deadlines() {
        use crate::event::{Key, KeyModifiers};

        for prefix in [b"\x1b[".as_slice(), b"\x9b"] {
            for overdue in [false, true] {
                let (rx, tx) = make_pipe();
                let mut src = new_reader(rx);
                write_bytes(&tx, prefix);
                src.fill(Some(Duration::ZERO)).unwrap();
                for fragment in [b"1".as_slice(), b";", b"2"] {
                    let old = if overdue {
                        Instant::now() - Duration::from_secs(1)
                    } else {
                        Instant::now() + Duration::from_secs(1)
                    };
                    src.esc_deadline = Some(old);
                    write_bytes(&tx, fragment);
                    src.fill(Some(Duration::ZERO)).unwrap();
                    assert!(src.try_read().is_none(), "{fragment:?}");
                    let new = src.esc_deadline.unwrap();
                    assert!(if overdue { new > old } else { new < old });
                }
                write_bytes(&tx, b"A");
                src.fill(Some(Duration::ZERO)).unwrap();
                assert_eq!(
                    src.try_read(),
                    Some(Event::KeyPress(Key::new(KeyCode::Up, KeyModifiers::SHIFT))),
                );
                assert!(src.try_read().is_none());
            }
        }
    }

    #[test]
    fn delayed_read_does_not_extend_escape_prefix_deadline() {
        use crate::event::{Key, KeyModifiers};

        const TIMEOUT: Duration = Duration::from_millis(100);

        struct DelaySecondRead {
            input: File,
            reads: usize,
            second_read_at: Option<Instant>,
        }

        impl std::os::fd::AsFd for DelaySecondRead {
            fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
                self.input.as_fd()
            }
        }

        impl std::io::Read for DelaySecondRead {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let n = self.input.read(buf)?;
                self.reads += 1;
                if self.reads == 2 {
                    self.second_read_at = Some(Instant::now());
                    thread::sleep(TIMEOUT);
                }
                Ok(n)
            }
        }

        let (rx, tx) = make_pipe();
        let mut src = EventSource::new(DelaySecondRead {
            input: rx,
            reads: 0,
            second_read_at: None,
        })
        .unwrap()
        .with_esc_timeout(TIMEOUT);
        write_bytes(&tx, b"\x1b\x1b[");
        assert!(!src.poll(Some(Duration::ZERO)).unwrap());

        src.esc_deadline = Some(Instant::now() + Duration::from_secs(60));
        write_bytes(&tx, b"20");
        assert!(!src.poll(Some(Duration::ZERO)).unwrap());
        assert!(
            src.esc_deadline.unwrap() <= src.input.second_read_at.unwrap() + TIMEOUT,
            "the deadline must start before the read delay"
        );

        write_bytes(&tx, b"~");
        for code in [KeyCode::Escape, KeyCode::F(9)] {
            assert!(src.poll(Some(Duration::ZERO)).unwrap());
            assert_eq!(
                src.try_read(),
                Some(Event::KeyPress(Key::new(code, KeyModifiers::empty())))
            );
        }
        assert!(src.try_read().is_none());
    }

    #[test]
    fn control_string_bodies_wait_across_reads_and_timeouts() {
        for (introducer, c1, expected) in [
            (b']', 0x9d, SequenceKind::Osc),
            (b'P', 0x90, SequenceKind::Dcs),
            (b'_', 0x9f, SequenceKind::Apc),
            (b'X', 0x98, SequenceKind::Sos),
            (b'^', 0x9e, SequenceKind::Pm),
        ] {
            let expected = Event::Unknown {
                kind: expected,
                bytes: b"qqqq".to_vec(),
            };
            for prefix in [vec![0x1b, introducer], vec![c1]] {
                for ending in [b"\x1b\\".as_slice(), b"\x9c"] {
                    let (rx, tx) = make_pipe();
                    let mut src = new_reader(rx).with_esc_timeout(Duration::ZERO);
                    write_bytes(&tx, &[prefix.as_slice(), b"q"].concat());
                    src.fill(Some(Duration::ZERO)).unwrap();
                    src.fill(Some(Duration::ZERO)).unwrap();
                    assert!(src.try_read().is_none(), "{prefix:?}");
                    assert_eq!(src.effective_timeout(None), None);
                    for fragment in [b"qqq".as_slice(), &ending[..ending.len() - 1]] {
                        if !fragment.is_empty() {
                            write_bytes(&tx, fragment);
                        }
                        src.fill(Some(Duration::ZERO)).unwrap();
                        src.fill(Some(Duration::ZERO)).unwrap();
                        assert!(src.try_read().is_none(), "{prefix:?}");
                    }
                    write_bytes(&tx, &ending[ending.len() - 1..]);
                    assert_eq!(src.read().unwrap(), expected);
                    write_bytes(&tx, b"\x1b");
                    assert_eq!(
                        src.read().unwrap(),
                        Event::KeyPress(crate::event::Key::new(
                            KeyCode::Escape,
                            crate::event::KeyModifiers::empty()
                        )),
                    );
                    assert!(src.try_read().is_none());
                }
            }
        }
    }

    #[test]
    fn large_clipboard_reply_keeps_payload_out_of_keyboard_events() {
        use std::io::Write;

        let (rx, mut tx) = make_pipe();
        let mut src = new_reader(rx);
        let writer = thread::spawn(move || -> io::Result<()> {
            tx.write_all(b"\x1b]52;c;")?;
            tx.write_all(&vec![b'A'; 1024 * 1024])?;
            tx.write_all(b"\x1b\\x")
        });
        assert_eq!(
            src.read().unwrap(),
            Event::ClipboardStart {
                selection: crate::event::ClipboardSelection::System,
            }
        );
        let mut bytes = 0;
        let mut chunks = 0;
        loop {
            match src.read().unwrap() {
                Event::ClipboardChunk(chunk) => {
                    assert!(chunk.iter().all(|&b| b == b'A'));
                    bytes += chunk.len();
                    chunks += 1;
                }
                Event::ClipboardEnd { complete: true } => break,
                event => panic!("unexpected clipboard event: {event:?}"),
            }
        }
        assert_eq!(bytes, 1024 * 1024);
        assert!(chunks > 1);
        assert!(
            matches!(src.read().unwrap(), Event::KeyPress(key) if key.code == KeyCode::Char('x'))
        );
        writer.join().unwrap().unwrap();
    }

    #[test]
    fn transfer_eof_delivers_remaining_bytes_and_incomplete_end_before_error() {
        for clipboard in [false, true] {
            for tail in [b"".as_slice(), b"\x1b", b"\xf0\x9f"] {
                let (rx, tx) = make_pipe();
                let mut src = new_reader(rx).with_esc_timeout(Duration::ZERO);
                let header = if clipboard {
                    b"\x1b]52;c;".as_slice()
                } else {
                    b"\x1b[200~"
                };
                write_bytes(&tx, &[header, b"QQ==", tail].concat());
                drop(tx);
                let start = src.read().unwrap();
                assert!(if clipboard {
                    matches!(start, Event::ClipboardStart { .. })
                } else {
                    start == Event::PasteStart
                });
                let mut payload = Vec::new();
                loop {
                    match src.read().unwrap() {
                        Event::ClipboardChunk(bytes) if clipboard => payload.extend(bytes),
                        Event::PasteChunk(bytes) if !clipboard => payload.extend(bytes),
                        Event::ClipboardEnd { complete: false } if clipboard => break,
                        Event::PasteEnd { complete: false } if !clipboard => break,
                        event => panic!("unexpected transfer event: {event:?}"),
                    }
                }
                assert_eq!(payload, [b"QQ==".as_slice(), tail].concat());
                assert_eq!(src.read().unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
            }
        }
    }

    #[test]
    fn string_eof_delivers_remaining_bytes_and_incomplete_end_before_error() {
        for tail in [b"".as_slice(), b"\x1b", b"\xf0\x9f"] {
            let (rx, tx) = make_pipe();
            let mut src = new_reader(rx).with_esc_timeout(Duration::ZERO);
            let body = [&[b'q'; 4097][..], tail].concat();
            let wire = [b"\x1bP".as_slice(), &body].concat();
            // The pipe can hold less than the whole string.
            let writer = thread::spawn(move || write_bytes(&tx, &wire));
            assert_eq!(
                src.read().unwrap(),
                Event::StringStart {
                    kind: SequenceKind::Dcs
                }
            );
            let mut received = Vec::new();
            loop {
                match src.read().unwrap() {
                    Event::StringChunk(bytes) => received.extend(bytes),
                    Event::StringEnd { complete: false } => break,
                    event => panic!("unexpected string event: {event:?}"),
                }
            }
            writer.join().unwrap();
            assert_eq!(received, body);
            assert_eq!(src.read().unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        }
    }

    #[test]
    fn string_recovery_flushes_retained_bytes_before_new_keys() {
        for manual in [false, true] {
            let (rx, tx) = make_pipe();
            let mut src = new_reader(rx).with_string_idle_timeout(None);
            let body = vec![b'q'; 4097];
            src.feed_bytes(&[b"\x1b]".as_slice(), &body, b"\x1b"].concat());
            assert_eq!(
                src.try_read(),
                Some(Event::StringStart {
                    kind: SequenceKind::Osc
                })
            );
            assert_eq!(src.try_read(), Some(Event::StringChunk(body)));
            assert!(src.try_read().is_none());
            if manual {
                src.end_string();
            } else {
                src.set_string_idle_timeout(Some(Duration::ZERO));
            }
            write_bytes(&tx, b"x");
            assert_eq!(src.read().unwrap(), Event::StringChunk(b"\x1b".to_vec()));
            assert_eq!(src.read().unwrap(), Event::StringEnd { complete: false });
            assert!(matches!(src.read().unwrap(), Event::KeyPress(key)
                if key.code == KeyCode::Char('x')));
        }
    }

    #[test]
    fn string_idle_deadline_bounds_a_blocking_wait() {
        let (rx, _tx) = make_pipe();
        let mut src = new_reader(rx).with_string_idle_timeout(Some(Duration::from_millis(40)));
        src.feed_bytes(&[b"\x1bP".as_slice(), &[b'q'; 4097]].concat());
        assert!(matches!(src.try_read(), Some(Event::StringStart { .. })));
        assert!(matches!(src.try_read(), Some(Event::StringChunk(_))));
        assert!(src.poll(Some(Duration::from_secs(1))).unwrap());
        assert_eq!(src.try_read(), Some(Event::StringEnd { complete: false }));
        assert!(src.try_read().is_none());
        assert_eq!(src.effective_timeout(None), None);
    }

    #[test]
    fn transfer_recovery_flushes_retained_bytes_before_new_keys() {
        for clipboard in [false, true] {
            for manual in [false, true] {
                let (rx, tx) = make_pipe();
                let mut src = new_reader(rx)
                    .with_paste_idle_timeout(None)
                    .with_clipboard_idle_timeout(None);
                let header = if clipboard {
                    b"\x1b]52;c;".as_slice()
                } else {
                    b"\x1b[200~"
                };
                src.feed_bytes(&[header, b"data\x1b"].concat());
                assert!(src.try_read().is_some());
                let chunk = if clipboard {
                    Event::ClipboardChunk(b"data".to_vec())
                } else {
                    Event::PasteChunk(b"data".to_vec())
                };
                assert_eq!(src.try_read(), Some(chunk));
                assert!(src.try_read().is_none());
                match (clipboard, manual) {
                    (true, true) => src.end_clipboard(),
                    (false, true) => src.end_paste(),
                    (true, false) => src.set_clipboard_idle_timeout(Some(Duration::ZERO)),
                    (false, false) => src.set_paste_idle_timeout(Some(Duration::ZERO)),
                }
                write_bytes(&tx, b"x");
                let chunk = if clipboard {
                    Event::ClipboardChunk(b"\x1b".to_vec())
                } else {
                    Event::PasteChunk(b"\x1b".to_vec())
                };
                let end = if clipboard {
                    Event::ClipboardEnd { complete: false }
                } else {
                    Event::PasteEnd { complete: false }
                };
                assert_eq!(src.read().unwrap(), chunk);
                assert_eq!(src.read().unwrap(), end);
                assert!(matches!(src.read().unwrap(), Event::KeyPress(key)
                            if key.code == KeyCode::Char('x')));
                src.end_clipboard();
                src.end_paste();
                assert!(src.try_read().is_none());
            }
        }
    }

    #[test]
    fn transfer_expiry_during_readiness_wait_precedes_new_keys() {
        use crate::event::poll::Poller;
        use std::sync::Arc;

        struct InputAfterTimeout {
            poller: Arc<dyn Poller>,
            writer: File,
        }

        impl Poller for InputAfterTimeout {
            fn new(_: &[PollFd]) -> io::Result<Self> {
                unreachable!("wrap an existing poller")
            }

            fn poll(&self, ready: &mut [bool], timeout: Option<Duration>) -> io::Result<usize> {
                // Simulate input arriving as the timed wait returns to its caller.
                thread::sleep(timeout.expect("active transfer deadline"));
                write_bytes(&self.writer, b"x");
                self.poller.poll(ready, Some(Duration::ZERO))
            }
        }

        for clipboard in [false, true] {
            let (rx, tx) = make_pipe();
            let timeout = Some(Duration::from_millis(40));
            let mut src = new_reader(rx)
                .with_paste_idle_timeout(timeout)
                .with_clipboard_idle_timeout(timeout);
            src.poller = Arc::new(InputAfterTimeout {
                poller: Arc::clone(&src.poller),
                writer: tx,
            });
            src.feed_bytes(if clipboard {
                b"\x1b]52;c;"
            } else {
                b"\x1b[200~"
            });
            assert!(src.try_read().is_some());
            src.fill(Some(Duration::from_secs(1))).unwrap();
            let end = if clipboard {
                Event::ClipboardEnd { complete: false }
            } else {
                Event::PasteEnd { complete: false }
            };
            assert_eq!(src.try_read(), Some(end));
            assert!(matches!(src.try_read(), Some(Event::KeyPress(key))
                if key.code == KeyCode::Char('x')));
            assert!(src.try_read().is_none());
        }
    }

    #[test]
    fn clipboard_idle_deadline_bounds_a_blocking_wait_after_the_header() {
        let (rx, _tx) = make_pipe();
        let mut src = new_reader(rx).with_clipboard_idle_timeout(Some(Duration::from_millis(40)));
        src.feed_bytes(b"\x1b]52;c;");
        assert!(matches!(src.try_read(), Some(Event::ClipboardStart { .. })));
        assert!(src.poll(Some(Duration::from_secs(1))).unwrap());
        assert_eq!(
            src.try_read(),
            Some(Event::ClipboardEnd { complete: false })
        );
        assert!(src.try_read().is_none());
        assert_eq!(src.effective_timeout(None), None);
    }

    #[test]
    fn caller_timeout_preserves_an_idle_osc_reply() {
        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx)
            .with_esc_timeout(Duration::ZERO)
            .with_clipboard_idle_timeout(None);
        write_bytes(&tx, b"\x1b]52;c;Zm9v");
        assert!(matches!(src.read().unwrap(), Event::ClipboardStart { .. }));
        assert_eq!(src.read().unwrap(), Event::ClipboardChunk(b"Zm9v".to_vec()));
        src.waker().wake().unwrap();
        assert_eq!(src.read().unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert!(!src.poll(Some(Duration::ZERO)).unwrap());
        assert!(!src.poll(Some(Duration::from_millis(2100))).unwrap());
        assert!(src.try_read().is_none());
        write_bytes(&tx, b"\x1b\\");
        assert_eq!(src.read().unwrap(), Event::ClipboardEnd { complete: true },);
    }

    #[test]
    fn osc_payloads_wait_for_terminator_after_escape_timeout() {
        for prefix in [b"\x1b]".as_slice(), b"\x9d"] {
            for ending in [b"\x1b\\".as_slice(), b"\x07", b"\x9c"] {
                for (body, expected) in [
                    (
                        b"72;t=r:x=1;qqqq".as_slice(),
                        Event::DragDrop {
                            options: vec![("t".into(), "r".into()), ("x".into(), "1".into())],
                            payload: b"qqqq".to_vec(),
                        },
                    ),
                    (
                        b"999;qqqq",
                        Event::Unknown {
                            kind: SequenceKind::Osc,
                            bytes: b"999;qqqq".to_vec(),
                        },
                    ),
                ] {
                    let (rx, tx) = make_pipe();
                    let mut src = new_reader(rx).with_esc_timeout(Duration::ZERO);
                    write_bytes(&tx, &[prefix, body].concat());
                    src.fill(Some(Duration::ZERO)).unwrap();
                    src.fill(Some(Duration::ZERO)).unwrap();
                    let events: Vec<_> = std::iter::from_fn(|| src.try_read()).collect();
                    assert!(
                        events.is_empty(),
                        "partial OSC payload escaped as input: {events:?}"
                    );
                    write_bytes(&tx, ending);
                    assert_eq!(src.read().unwrap(), expected);
                    assert!(src.try_read().is_none());
                }
            }
        }
    }

    #[test]
    fn escape_sequence_interrupts_a_string() {
        use crate::event::{Key, KeyModifiers};

        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx).with_esc_timeout(Duration::ZERO);
        write_bytes(&tx, b"\x1b]qqqq\x1b");
        src.fill(Some(Duration::ZERO)).unwrap();
        src.fill(Some(Duration::ZERO)).unwrap();
        assert!(src.try_read().is_none());
        write_bytes(&tx, b"[A");
        src.fill(Some(Duration::ZERO)).unwrap();
        assert_eq!(
            src.try_read(),
            Some(Event::Unknown {
                kind: SequenceKind::Raw,
                bytes: b"\x1b]qqqq".to_vec(),
            })
        );
        assert_eq!(
            src.try_read(),
            Some(Event::KeyPress(Key::new(
                KeyCode::Up,
                KeyModifiers::empty()
            ))),
        );
        assert!(src.try_read().is_none());
        assert_eq!(src.effective_timeout(None), None);
    }

    #[test]
    fn paste_idle_timeout_synthesizes_paste_end() {
        let (rx, tx) = make_pipe();
        let mut src = EventSource::new(rx)
            .unwrap()
            .with_paste_idle_timeout(Some(Duration::from_millis(40)));
        write_bytes(&tx, b"\x1b[200~hello");
        // Drain PasteStart + initial chunk.
        let mut got_start = false;
        let mut got_chunk = false;
        for _ in 0..4 {
            if !src.poll(Some(Duration::from_millis(20))).unwrap() {
                break;
            }
            while let Some(ev) = src.try_read() {
                match ev {
                    Event::PasteStart => got_start = true,
                    Event::PasteChunk(b) => {
                        assert_eq!(b, b"hello".to_vec());
                        got_chunk = true;
                    }
                    other => panic!("unexpected pre-timeout event {:?}", other),
                }
            }
            if got_start && got_chunk {
                break;
            }
        }
        assert!(got_start && got_chunk);

        // Now stop sending data and wait past the paste-idle deadline.
        let start = Instant::now();
        assert!(src.poll(Some(Duration::from_secs(5))).unwrap());
        let ev = src.read().unwrap();
        let elapsed = start.elapsed();
        assert_eq!(ev, Event::PasteEnd { complete: false });
        assert!(
            elapsed < Duration::from_millis(500),
            "elapsed = {:?}",
            elapsed
        );
    }

    #[test]
    fn paste_completes_when_terminator_arrives_within_idle_window() {
        let (rx, tx) = make_pipe();
        let mut src = EventSource::new(rx)
            .unwrap()
            .with_paste_idle_timeout(Some(Duration::from_millis(500)));
        write_bytes(&tx, b"\x1b[200~hi");
        let _ = src.poll(Some(Duration::from_millis(50))).unwrap();
        while src.try_read().is_some() {}
        let deadline = src.paste_deadline.expect("open paste has an idle deadline");
        // Sub-timeout pause, then deliver the terminator.
        thread::sleep(Duration::from_millis(50));
        write_bytes(&tx, b"\x1b[201~");
        assert!(src.poll(Some(Duration::from_millis(100))).unwrap());
        let mut saw_end = false;
        while let Some(ev) = src.try_read() {
            if matches!(ev, Event::PasteEnd { complete: true }) {
                saw_end = true;
            }
        }
        if !saw_end {
            // Drain another pump cycle if necessary.
            let _ = src.poll(Some(Duration::from_millis(50))).unwrap();
            while let Some(ev) = src.try_read() {
                if matches!(ev, Event::PasteEnd { complete: true }) {
                    saw_end = true;
                }
            }
        }
        assert!(saw_end, "expected PasteEnd within the idle window");
        assert!(Instant::now() < deadline, "paste idle deadline expired");
    }

    #[test]
    fn explicit_end_paste_recovers_stream() {
        let (rx, tx) = make_pipe();
        let mut src = EventSource::new(rx).unwrap().with_paste_idle_timeout(None);
        write_bytes(&tx, b"\x1b[200~stuck");
        let _ = src.poll(Some(Duration::from_millis(50))).unwrap();
        while src.try_read().is_some() {}

        // No terminator will arrive; force-exit.
        src.end_paste();
        let ev = src.try_read().expect("PasteEnd should be queued");
        assert_eq!(ev, Event::PasteEnd { complete: false });

        // Subsequent bytes parse as normal input again.
        write_bytes(&tx, b"a");
        assert!(src.poll(Some(Duration::from_secs(1))).unwrap());
        let ev = src.read().unwrap();
        assert!(matches!(
            ev,
            Event::KeyPress(ref k) if k.code == KeyCode::Char('a')
        ));
    }

    #[test]
    fn paste_idle_timeout_disabled_blocks_indefinitely() {
        let (rx, tx) = make_pipe();
        let mut src = EventSource::new(rx).unwrap().with_paste_idle_timeout(None);
        write_bytes(&tx, b"\x1b[200~partial");
        let _ = src.poll(Some(Duration::from_millis(50))).unwrap();
        while src.try_read().is_some() {}
        assert!(src.parser.in_paste());
        assert_eq!(src.paste_deadline, None);

        // With the safety net disabled, a long-but-finite caller
        // timeout should expire without synthesising PasteEnd.
        let res = src.poll(Some(Duration::from_millis(80))).unwrap();
        assert!(!res, "should time out, not synthesise PasteEnd");
        assert!(src.try_read().is_none());
    }

    /// The flags reach the decoder, and what they change is which key a byte
    /// is called. `0x0d` is `enter` by default and `ctrl+m` when a caller
    /// asks for that reading.
    #[test]
    fn the_decoder_flags_a_caller_chose_are_the_ones_used() {
        use crate::event::DecoderFlags;

        let (rx, tx) = make_pipe();
        let mut src = EventSource::new(rx).unwrap();
        write_byte(&tx, 0x0d);
        assert!(src.poll(Some(Duration::from_secs(1))).unwrap());
        let Event::KeyPress(k) = src.read().unwrap() else {
            panic!("expected a key")
        };
        assert_eq!(k.code, KeyCode::Enter, "the reading a terminal means");

        let (rx, tx) = make_pipe();
        let mut src = EventSource::new(rx)
            .unwrap()
            .with_decoder_flags(DecoderFlags::CTRL_M);
        assert_eq!(src.decoder_flags(), DecoderFlags::CTRL_M);
        write_byte(&tx, 0x0d);
        assert!(src.poll(Some(Duration::from_secs(1))).unwrap());
        let Event::KeyPress(k) = src.read().unwrap() else {
            panic!("expected a key")
        };
        assert_eq!(k.code, KeyCode::Char('m'));
        assert_eq!(k.modifiers, crate::event::KeyModifiers::CTRL);
    }

    /// `0x1b` is the Escape key and `ctrl+[` both, and an application that
    /// asked for the Ctrl reading gets it for a real lone `ESC`: the one the
    /// source resolves itself once the escape deadline passes, which is the
    /// only way that byte ever arrives alone.
    #[test]
    fn a_lone_escape_from_the_terminal_follows_the_flag() {
        use crate::event::DecoderFlags;

        let (rx, tx) = make_pipe();
        let mut src = EventSource::new(rx)
            .unwrap()
            .with_esc_timeout(Duration::from_millis(20))
            .with_decoder_flags(DecoderFlags::CTRL_OPEN_BRACKET);
        write_byte(&tx, 0x1b);
        // The first poll buffers it; the deadline is what resolves it, so
        // give the source long enough to reach its own.
        let _ = src.poll(Some(Duration::from_millis(50))).unwrap();
        assert!(src.poll(Some(Duration::from_secs(1))).unwrap());
        let Event::KeyPress(k) = src.read().unwrap() else {
            panic!("expected a key")
        };
        assert_eq!(k.code, KeyCode::Char('['));
        assert_eq!(k.modifiers, crate::event::KeyModifiers::CTRL);
    }

    /// The same choice on a source already in use, which is the seam
    /// [`Program::init`](crate::program::Program::init) reaches
    /// through when it carries `ProgramOptions::legacy_keys`.
    #[test]
    fn the_flags_can_be_chosen_on_a_source_already_built() {
        use crate::event::DecoderFlags;

        let (rx, tx) = make_pipe();
        let mut src = EventSource::new(rx).unwrap();
        assert!(
            src.decoder_flags().is_empty(),
            "a source reads each as the named key until told otherwise"
        );
        src.set_decoder_flags(DecoderFlags::CTRL_I);
        write_byte(&tx, 0x09);
        assert!(src.poll(Some(Duration::from_secs(1))).unwrap());
        let Event::KeyPress(k) = src.read().unwrap() else {
            panic!("expected a key")
        };
        assert_eq!(k.code, KeyCode::Char('i'));
        assert_eq!(k.modifiers, crate::event::KeyModifiers::CTRL);
    }

    #[test]
    fn esc_deadline_does_not_fire_during_paste() {
        // Pre-fix latent bug: while in paste, a partial ESC at the
        // head of the pending buffer must not synthesise Key(Esc).
        let (rx, tx) = make_pipe();
        let mut src = EventSource::new(rx)
            .unwrap()
            .with_esc_timeout(Duration::from_millis(20))
            .with_paste_idle_timeout(Some(Duration::from_secs(5)));
        write_bytes(&tx, b"\x1b[200~body");
        let _ = src.poll(Some(Duration::from_millis(50))).unwrap();
        while src.try_read().is_some() {}

        // Send only the beginning of the terminator: a partial ESC
        // sequence at the head of pending. The esc_timeout (20 ms)
        // must NOT fire — only the paste timeout (5 s) governs here.
        write_bytes(&tx, b"\x1b[20");
        let _ = src.poll(Some(Duration::from_millis(80))).unwrap();
        let mut saw_esc = false;
        while let Some(ev) = src.try_read() {
            if matches!(ev, Event::KeyPress(ref k) if k.code == KeyCode::Escape) {
                saw_esc = true;
            }
        }
        assert!(!saw_esc, "esc deadline must not fire during paste");

        // Complete the terminator: paste ends cleanly.
        write_bytes(&tx, b"1~");
        assert!(src.poll(Some(Duration::from_secs(1))).unwrap());
        let mut saw_end = false;
        while let Some(ev) = src.try_read() {
            if matches!(ev, Event::PasteEnd { complete: true }) {
                saw_end = true;
            }
        }
        assert!(saw_end);
    }

    #[test]
    fn esc_deadline_tightens_long_caller_timeout() {
        let (rx, tx) = make_pipe();
        let mut src = EventSource::new(rx)
            .unwrap()
            .with_esc_timeout(Duration::from_millis(20));
        write_byte(&tx, 0x1b);
        let start = Instant::now();
        assert!(src.poll(Some(Duration::from_secs(60))).unwrap());
        let ev = src.read().unwrap();
        let elapsed = start.elapsed();
        assert!(matches!(ev, Event::KeyPress(k) if k.code == KeyCode::Escape));
        assert!(
            elapsed < Duration::from_millis(500),
            "elapsed = {:?}",
            elapsed
        );
    }

    #[test]
    fn paste_end_after_chunk_is_delivered_without_extra_input() {
        // Regression: when a paste body and its closing terminator arrive
        // in the same read, the decoder returns the chunk first and queues
        // PasteEnd on its internal pending list. The source must drain that
        // queued event in the same drain pass — otherwise PasteEnd would
        // stall until the next byte showed up.
        let (rx, tx) = make_pipe();
        let mut src = new_reader(rx);
        write_bytes(&tx, b"\x1b[200~hello\x1b[201~");
        assert!(src.poll(Some(Duration::from_secs(1))).unwrap());
        assert!(matches!(src.read().unwrap(), Event::PasteStart));
        assert!(matches!(src.read().unwrap(), Event::PasteChunk(ref b) if b == b"hello"));
        assert!(matches!(
            src.read().unwrap(),
            Event::PasteEnd { complete: true }
        ));
    }

    #[test]
    fn handle_resize_false_suppresses_sigwinch_resize_event() {
        // With resize handling disabled (the host has enabled in-band
        // reports), a SIGWINCH must drain its wake pipe but surface no
        // Event::Resize — the decoder delivers resizes in-band instead.
        let stderr_fd = 2;
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        let probe = unsafe { libc::ioctl(stderr_fd, libc::TIOCGWINSZ, &mut ws) };
        if probe < 0 {
            return;
        }
        let stderr_dup = unsafe { libc::dup(stderr_fd) };
        assert!(stderr_dup >= 0);
        let stderr_file = unsafe { File::from_raw_fd(stderr_dup) };
        let mut src = new_reader(stderr_file);
        assert!(src.handle_resize());
        src.set_handle_resize(false);
        assert!(!src.handle_resize());
        src.last_size = None;
        unsafe { libc::raise(libc::SIGWINCH) };
        // No event is produced; the poll runs to its (short) timeout.
        assert!(!src.poll(Some(Duration::from_millis(50))).unwrap());
        assert!(src.try_read().is_none());
    }

    /// The constructor seeds `last_size`, so a `SIGWINCH` that does not change
    /// the size must not surface an event. That is what keeps a stray wake on a
    /// recycled pool pipe from being mistaken for a resize.
    #[cfg(not(target_os = "l4re"))]
    #[test]
    fn sigwinch_dedups_unchanged_size() {
        let Some((master, _slave)) = crate::testutil::open_pty_pair() else {
            return;
        };
        // Probe independently of the code under test: illumos ptys are STREAMS
        // devices and a bare master does not answer TIOCGWINSZ. Skipping on the
        // probe rather than on `last_size` keeps the assertion below meaningful
        // everywhere the ioctl does work.
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCGWINSZ, &mut ws) } < 0 {
            return;
        }

        let mut src = new_reader(master);
        assert!(
            src.last_size.is_some(),
            "constructor did not seed the resize dedupe from the input fd"
        );

        unsafe { libc::raise(libc::SIGWINCH) };
        assert!(
            !src.poll(Some(Duration::from_millis(50))).unwrap(),
            "an unchanged size surfaced a resize event"
        );
        assert!(src.try_read().is_none());
    }
}
