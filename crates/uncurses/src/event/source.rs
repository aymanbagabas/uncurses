//! Wakeable event source shared by synchronous and asynchronous readers.
//!
//! ## Purpose
//!
//! [`EventSource`] owns the input handle, waits for platform readiness, feeds a
//! [`Decoder`], and queues typed [`Event`] values. It is the entry
//! point for applications that want blocking, timeout-based, or wakeable event
//! reads.
//!
//! ```text
//! input fd / HANDLE ─┬─▶ Poller ── ready ──▶ read bytes ──▶ Decoder
//! wake handle ───────┤                         │              │
//! SIGWINCH pipe ─────┘                         └──────────────┴─▶ queue
//!      (Unix only)        deadlines: ESC, paste idle, clipboard idle
//! ```
//!
//! ## Key types
//!
//! * [`Input`] describes the platform capabilities required from an input
//!   handle.
//! * [`EventSource`] stores the decoder, bounded pending-byte buffer, readiness
//!   poller, event queue, timeout deadlines, and resize state.
//! * [`Waker`] is a cloneable handle that interrupts an in-progress wait from
//!   another thread.
//!
//! ## Lifecycle
//!
//! Construct with [`EventSource::new`]. Call
//! [`EventSource::poll`] to wait up to a timeout, drain queued events with
//! [`EventSource::try_read`], or call [`EventSource::read`] to block until one
//! event arrives. [`EventSource::unread`] can put an unrelated event back while
//! code waits for a specific terminal reply.
//!
//! ## Gotchas
//!
//! [`EventSource::try_read`] is purely non-blocking: it only pops the queue.
//! [`EventSource::poll`] performs I/O and timeout handling. The effective poll
//! wait is shortened when a partial sequence, string, or paste has an internal
//! deadline, so a long caller timeout does not delay disambiguation.
//! Win32 repeats stay compact in the queue. Each read expands one occurrence,
//! with repeat metadata on additional key-down occurrences in the same record.
use std::io;
use std::io::Read;
use std::sync::Arc;
#[cfg(feature = "async")]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::fd::AsFd;
#[cfg(windows)]
use std::os::windows::io::AsHandle;

use super::decode::{Decoder, DecoderFlags};
use super::pending::Pending;
#[cfg(any(unix, windows))]
use super::poll::Poller;
use super::queue::EventQueue;
#[cfg(unix)]
use super::sigwinch as winch;
#[cfg(unix)]
use super::source_unix::UnixWakerInner;
#[cfg(windows)]
use super::source_windows::WindowsWakerInner;
use crate::event::{Event, SequenceKind};
#[cfg(unix)]
use crate::terminal::Winsize;

/// Platform-specific capabilities required from a Unix event input handle.
///
/// The handle must implement [`Read`], expose an fd through [`AsFd`], and be
/// safe to move to the helper thread used by async streams. Any type satisfying
/// those bounds implements this trait automatically.
///
/// Users normally do not implement this trait manually; pass the input half
/// returned by the terminal API to [`EventSource::new`].
#[cfg(unix)]
pub trait Input: Read + AsFd + Send {}
#[cfg(unix)]
impl<T: Read + AsFd + Send> Input for T {}

/// Platform-specific capabilities required from a Windows event input handle.
///
/// The handle must implement [`Read`], expose a console `HANDLE` through
/// [`AsHandle`], and be safe to move to the helper thread used by async streams.
/// Any type satisfying those bounds implements this trait automatically.
///
/// Users normally do not implement this trait manually; pass the input half
/// returned by the terminal API to [`EventSource::new`].
#[cfg(windows)]
pub trait Input: Read + AsHandle + Send {}
#[cfg(windows)]
impl<T: Read + AsHandle + Send> Input for T {}

/// Default read buffer capacity. Paste, clipboard, and long string bodies
/// stream through it; other sequences must fit. The buffer is allocated once
/// at construction.
pub(super) const DEFAULT_BUFFER_CAPACITY: usize = 8192;

// The decoder streams a control string before it fills this much space.
const _: () = assert!(DEFAULT_BUFFER_CAPACITY >= super::decode::STRING_BUFFER_LEN);

/// Readiness slots the platform poller reports, in fixed index order.
/// Unix watches `[input, wake, winch]`; Windows watches `[input, wake]`
/// (resize arrives as a console input record, so there is no winch fd).
#[cfg(unix)]
pub(super) const READY_SLOTS: usize = 3;
#[cfg(windows)]
pub(super) const READY_SLOTS: usize = 2;
/// Index of the input handle in the readiness slice.
#[cfg(any(unix, windows))]
pub(super) const READY_INPUT: usize = 0;
/// Index of the wake handle in the readiness slice.
#[cfg(any(unix, windows))]
pub(super) const READY_WAKE: usize = 1;
/// Index of the SIGWINCH pipe in the readiness slice (Unix only).
#[cfg(unix)]
pub(super) const READY_WINCH: usize = 2;

/// Default escape-sequence timeout.
///
/// When the pending buffer holds a partial `ESC`-prefixed sequence or 8-bit C1
/// introducer and no continuation arrives within this window, the source asks
/// the decoder to resolve the buffered bytes as best-effort events. This is how
/// a physical Escape key is distinguished from an Alt-prefixed key or CSI-style
/// control sequence.
/// Fresh input resets the deadline while a sequence remains incomplete.
/// When an Escape precedes an incomplete sequence, the timeout resolves the
/// Escape first. The remaining sequence then gets its own timeout.
/// Once bytes follow an OSC, DCS, APC, SOS, or PM introducer, the string waits
/// for its terminator or an interrupting Escape sequence.
/// Recognized clipboard headers switch to the separate clipboard idle timeout.
/// An introducer alone still uses the Escape timeout.
/// A timed-out two-byte introducer such as `ESC ]` resolves to `Alt+]`.
///
/// Applications that prefer more responsive Escape handling can lower this
/// value with [`EventSource::with_esc_timeout`]; applications that need to
/// tolerate slow byte delivery can raise it.
pub const DEFAULT_ESC_TIMEOUT: Duration = Duration::from_millis(50);

/// Default bracketed-paste idle timeout.
///
/// When a paste has been opened (a `PasteStart` was emitted) and no
/// further input arrives within this window, the source flushes retained bytes
/// as a final `PasteChunk`, then emits `PasteEnd { complete: false }`
/// and clears the decoder's paste state. Guards against terminators
/// that never arrive (truncated stream, malformed input).
pub const DEFAULT_PASTE_IDLE_TIMEOUT: Duration = Duration::from_secs(2);

/// Default OSC 52 clipboard idle timeout.
///
/// After a recognized header, two seconds without input ends the reply with
/// `ClipboardEnd { complete: false }`. Retained bytes precede that event.
pub const DEFAULT_CLIPBOARD_IDLE_TIMEOUT: Duration = Duration::from_secs(2);

/// Default idle timeout for a streamed control string.
///
/// After [`Event::StringStart`], two seconds without input ends the string
/// with `StringEnd { complete: false }`. Retained bytes precede that event.
pub const DEFAULT_STRING_IDLE_TIMEOUT: Duration = Duration::from_secs(2);

/// Cloneable handle that interrupts an in-progress [`EventSource::poll`] or
/// [`EventSource::read`].
///
/// A waker is bound to one source. A pending wake ends its next wait.
/// Ready events, including resizes, take priority and leave the wake pending.
/// Without an event, [`EventSource::read`] returns `Interrupted` and
/// [`EventSource::poll`] returns `false`. Concurrent wake calls may coalesce.
///
/// For cancellation, set a shared flag before waking the source and check
/// that flag after every read result, including successful events.
/// The handle is cheap to clone and can be sent to other threads.
#[derive(Clone)]
pub struct Waker {
    #[cfg(unix)]
    inner: Arc<UnixWakerInner>,
    #[cfg(windows)]
    inner: Arc<WindowsWakerInner>,
    #[cfg(not(any(unix, windows)))]
    _phantom: std::marker::PhantomData<()>,
}

impl Waker {
    pub(super) fn new() -> io::Result<Self> {
        #[cfg(unix)]
        return Ok(Self::from_unix_inner(Arc::new(UnixWakerInner::new()?)));
        #[cfg(windows)]
        return Ok(Self::from_windows_inner(
            Arc::new(WindowsWakerInner::new()?),
        ));
    }

    pub(super) fn poll_fd(&self) -> super::poll::PollFd {
        #[cfg(unix)]
        return self.inner.read_fd();
        #[cfg(windows)]
        return self.inner.raw_handle();
    }

    /// Clear a wake after the poller reports its handle ready.
    pub(super) fn clear(&self) -> io::Result<()> {
        self.inner.clear()
    }

    #[cfg(unix)]
    pub(super) fn from_unix_inner(inner: Arc<UnixWakerInner>) -> Self {
        Self { inner }
    }

    #[cfg(windows)]
    pub(super) fn from_windows_inner(inner: Arc<WindowsWakerInner>) -> Self {
        Self { inner }
    }

    /// Interrupt the [`EventSource`] this waker is bound to.
    ///
    /// Ready events take priority and leave the wake pending. Without an
    /// event, [`EventSource::poll`] returns `Ok(false)` and [`EventSource::read`]
    /// returns [`io::ErrorKind::Interrupted`]. Input errors still surface.
    /// A wake before a wait remains pending until the source services it.
    ///
    /// The wake does not enqueue an [`Event`] or discard partial input.
    /// `EventStream` retries after a wake; its next item is an event
    /// or an error. Use a separate async signal for application cancellation.
    ///
    /// Returns any platform error produced while signalling the wake handle.
    pub fn wake(&self) -> io::Result<()> {
        #[cfg(any(unix, windows))]
        {
            self.inner.wake()
        }
        #[cfg(not(any(unix, windows)))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "waker not supported on this platform",
            ))
        }
    }
}

/// Wakeable event source backed by a platform readiness primitive.
///
/// `EventSource` is the synchronous owner of terminal input. It stores pending
/// bytes, a `Decoder`, an event queue, deadline state for ambiguous `ESC`
/// prefixes, bracketed pastes, and clipboard replies, and the platform handles for
/// wakeups and resize notifications.
///
/// Construct it with [`EventSource::new`]. Use [`EventSource::poll`] to perform
/// I/O and wait for queued events, [`EventSource::try_read`] to pop an already
/// queued event, or [`EventSource::read`] to block until one event is available.
/// The type is generic over the platform [`Input`] handle.
pub struct EventSource<I>
where
    I: Input,
{
    /// Owned input handle. Used both as the byte source (`Read`) and, on
    /// Unix, as the readiness target (its fd is registered with the
    /// [`super::poll::Poller`]).
    #[cfg_attr(windows, allow(dead_code))]
    pub(super) input: I,

    pub(super) parser: Decoder,
    /// Bounded read buffer. The unread slice is `pending.slice()`; new
    /// input is written into `pending.spare_mut()`. `pending.capacity()`
    /// bounds retained input and is never resized.
    pub(super) pending: Pending,
    pub(super) esc_timeout: Duration,
    /// Wall-clock instant at which a buffered partial escape sequence
    /// should be force-resolved (typically as a bare `Esc` keypress).
    pub(super) esc_deadline: Option<Instant>,
    /// Idle timeout applied while the decoder is in a bracketed paste.
    /// `None` disables the safety net.
    pub(super) paste_idle_timeout: Option<Duration>,
    /// Wall-clock instant at which an open paste should be
    /// force-closed (synthesised `PasteEnd`).
    pub(super) paste_deadline: Option<Instant>,
    pub(super) clipboard_idle_timeout: Option<Duration>,
    pub(super) clipboard_deadline: Option<Instant>,
    pub(super) string_idle_timeout: Option<Duration>,
    pub(super) string_deadline: Option<Instant>,
    /// Allocated by the first async waiter. Odd while the source drains input.
    #[cfg(feature = "async")]
    pub(super) input_generation: Option<Arc<AtomicUsize>>,
    #[cfg(feature = "async")]
    pub(super) deadline_wakers: Vec<std::sync::Weak<super::stream::DeadlineWake>>,
    pub(super) queue: EventQueue,
    pub(super) pending_error: Option<io::Error>,
    pub(super) waker: Waker,
    /// Whether the source delivers [`Event::Resize`] from the
    /// out-of-band kernel resize notification (`SIGWINCH` on Unix).
    /// Defaults to `true`. Set to `false` when in-band resize reports
    /// (DEC mode 2048) are enabled so resizes arrive solely through the
    /// decoder and are not duplicated. No effect on Windows, where resize
    /// is always delivered from console input records.
    pub(super) handle_resize: bool,

    // --- Unix-only state ---
    /// Shared readiness poller watching `[input, wake_rx, winch_rx]` (in
    /// that index order). Held behind `Arc` so an [`super::EventStream`]
    /// reader thread can wait on it lock-free while the source's decode
    /// state is mutated under a separate lock.
    #[cfg(unix)]
    pub(super) poller: Arc<dyn Poller>,
    /// Active SIGWINCH subscription, and owner of the pipe the handler wakes.
    /// The pipe is leased from a process-lifetime pool rather than owned here,
    /// so no descriptor the handler may be about to write to can be closed —
    /// see the `PIPES` pool in the sigwinch module.
    #[cfg(unix)]
    pub(super) winch_sub: winch::Subscription,
    #[cfg(unix)]
    pub(super) last_size: Option<Winsize>,

    // --- Windows-only state ---
    /// Shared readiness poller watching `[input_handle, wake_event]` (in
    /// that index order). Held behind `Arc` so an [`super::EventStream`]
    /// reader thread can wait on it lock-free while the source's decode
    /// state is mutated under a separate lock.
    #[cfg(windows)]
    pub(super) poller: Arc<dyn Poller>,
    /// Console record translation state. Unix tests use it to run the Windows
    /// record path.
    #[cfg(any(windows, test))]
    pub(super) console: super::console::ConsoleInput,
}

// Drop ordering note for Unix: the winch pipe is leased from a
// process-lifetime pool and is never closed, so dropping the subscription
// only frees the slot. Field drop order is therefore not load-bearing here.

// ---------------------------------------------------------------------------
// Shared methods (platform-agnostic)
// ---------------------------------------------------------------------------

impl<I> EventSource<I>
where
    I: Input,
{
    /// Return whether VT input serialization is enabled.
    ///
    /// Unix input is always VT bytes, so this returns `true` on Unix.
    pub fn vt_input(&self) -> bool {
        #[cfg(windows)]
        return self.console.vt_input();
        #[cfg(not(windows))]
        true
    }

    /// Select how console key records are serialized.
    ///
    /// On Windows, set `enabled` to match the console's
    /// `ENABLE_VIRTUAL_TERMINAL_INPUT` bit. With `false`, native console keys
    /// go through the win32-input decoder. With `true`, character records
    /// supply VT input. [`EventSource::new`] reads the initial value from the
    /// console mode, and [`has_vt_input`](crate::terminal::has_vt_input)
    /// reads it from a saved [`State`](crate::terminal::State).
    ///
    /// Update this setting after a successful console mode change and before
    /// the next read. This method changes only serialization, not console modes
    /// or decoder flags. A change discards incomplete UTF-16 pairs.
    ///
    /// Unix input is always VT bytes, so this method has no effect on Unix.
    /// Portable code can call it on every platform.
    pub fn set_vt_input(&mut self, enabled: bool) {
        #[cfg(windows)]
        self.apply_vt_input(enabled);
        #[cfg(not(windows))]
        let _ = enabled;
    }

    /// Return the configured escape-sequence timeout.
    ///
    /// This is the duration used to disambiguate a physical Escape key from an
    /// Alt-prefixed key or a partial control sequence. Reading it has no side
    /// effects and never performs I/O.
    pub fn esc_timeout(&self) -> Duration {
        self.esc_timeout
    }

    /// Set the escape-sequence timeout.
    ///
    /// `timeout` is how long the source waits for a continuation byte before a
    /// buffered partial escape sequence is force-resolved. The default is
    /// [`DEFAULT_ESC_TIMEOUT`]. Fresh input resets the deadline for incomplete
    /// sequences. Ready continuation bytes take priority over their expiry.
    /// A lone Escape expires before the next read once its deadline passes.
    ///
    /// A zero duration resolves by readiness, not by time. A lone Escape
    /// resolves in the poll that reads it when no continuation is ready, and
    /// input that is already readable continues it, as in `ESC a` or `ESC [ A`
    /// in one write. Other ambiguous prefixes resolve when a poll finds no
    /// continuation input.
    /// String bodies wait for their terminators regardless of this timeout.
    ///
    /// This is a consuming builder intended to be chained after
    /// [`EventSource::new`]. It does not inspect or clear any already-buffered
    /// input and never panics. Use [`set_esc_timeout`](Self::set_esc_timeout)
    /// to change the timeout on an existing source.
    pub fn with_esc_timeout(mut self, timeout: Duration) -> Self {
        self.set_esc_timeout(timeout);
        self
    }

    /// Set the escape-sequence timeout on an existing source.
    ///
    /// This applies the same policy as
    /// [`with_esc_timeout`](Self::with_esc_timeout). Use it when another
    /// component created the source, for example a terminal backend.
    ///
    /// If a partial sequence waits, its deadline moves to the time the wait
    /// started plus `timeout`. A shorter timeout can make the deadline elapse at
    /// once; the next poll then resolves the sequence. Buffered input is not
    /// inspected or cleared, and the next poll still reads input that is ready
    /// before it resolves a lone Escape. Live async streams refresh their readiness waits
    /// when the deadline changes.
    pub fn set_esc_timeout(&mut self, timeout: Duration) {
        let previous = self.esc_deadline;
        if let Some(deadline) = previous {
            let started_at = deadline
                .checked_sub(self.esc_timeout)
                .unwrap_or_else(Instant::now);
            self.esc_deadline = Some(started_at + timeout);
        }
        self.esc_timeout = timeout;
        #[cfg(feature = "async")]
        if self.esc_deadline != previous {
            self.wake_deadline_waiters();
        }
    }

    /// Choose how the ambiguous legacy keys are read.
    ///
    /// LF reads as Ctrl+J by default. Set [`DecoderFlags::LF_IS_ENTER`] to
    /// read it as Enter instead. See [`DecoderFlags`] for all mappings.
    ///
    /// This is a consuming builder intended to be chained after
    /// [`EventSource::new`]. It never panics.
    pub fn with_decoder_flags(mut self, flags: DecoderFlags) -> Self {
        self.set_decoder_flags(flags);
        self
    }

    /// Choose how the ambiguous legacy keys are read, on a source already in
    /// use.
    ///
    /// The same choice [`with_decoder_flags`](Self::with_decoder_flags)
    /// makes, for a caller holding the source rather than building it.
    /// Buffered input is left alone: the flags decide how a byte is named,
    /// not how it is framed.
    pub fn set_decoder_flags(&mut self, flags: DecoderFlags) {
        self.parser.set_flags(flags);
    }

    /// How the ambiguous legacy keys are being read.
    pub fn decoder_flags(&self) -> DecoderFlags {
        self.parser.flags()
    }

    /// Return the decoder's current Backarrow mode (DECBKM).
    ///
    /// Defaults to reset (`false`).
    pub fn backspace_mode(&self) -> bool {
        self.parser.backspace_mode()
    }

    /// Select Backarrow mode for future legacy input without terminal I/O.
    ///
    /// Set (`true`) selects BS (`0x08`) for Backspace; reset (`false`) selects
    /// DEL (`0x7f`). [`DecoderFlags`] choose the ambiguous interpretations.
    /// Mode reports are returned to the caller for handling. Already queued
    /// events keep their decoded values.
    ///
    /// Use [`Program::set_backspace_mode`](crate::program::Program::set_backspace_mode)
    /// to change both the terminal and decoder.
    pub fn set_backspace_mode(&mut self, enabled: bool) {
        self.parser.set_backspace_mode(enabled);
    }

    /// Set the idle timeout for an open bracketed paste.
    ///
    /// If no further input arrives before `timeout`, the source flushes any
    /// held bytes as a final [`Event::PasteChunk`], synthesizes
    /// [`Event::PasteEnd`] with `complete: false`, and leaves paste mode.
    /// Passing `None` disables this safety net and waits for a real terminator.
    /// The default is
    /// `Some(`[`DEFAULT_PASTE_IDLE_TIMEOUT`]`)`.
    ///
    /// Changing this setting during a paste restarts its idle wait.
    pub fn with_paste_idle_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.set_paste_idle_timeout(timeout);
        self
    }

    /// Set the paste idle timeout on an existing source.
    ///
    /// This applies the same policy as
    /// [`with_paste_idle_timeout`](Self::with_paste_idle_timeout).
    /// Changing it during a paste restarts the idle wait; `None` disables it.
    /// Live async streams refresh their readiness waits when the deadline changes.
    pub fn set_paste_idle_timeout(&mut self, timeout: Option<Duration>) {
        #[cfg(feature = "async")]
        let previous = self.paste_deadline;
        self.paste_idle_timeout = timeout;
        self.paste_deadline = if self.parser.in_paste() {
            timeout.map(|t| Instant::now() + t)
        } else {
            None
        };
        #[cfg(feature = "async")]
        if self.paste_deadline != previous {
            self.wake_deadline_waiters();
        }
    }

    /// Set the idle timeout for an OSC 52 clipboard reply.
    ///
    /// After its header, new input restarts the idle wait. Expiry flushes
    /// retained bytes as a final [`Event::ClipboardChunk`], then emits
    /// [`Event::ClipboardEnd`] with `complete: false` and leaves clipboard mode.
    /// The default is `Some(`[`DEFAULT_CLIPBOARD_IDLE_TIMEOUT`]`)`.
    /// `None` disables idle recovery.
    ///
    /// This is a recovery heuristic: keys before expiry can become payload,
    /// and delayed payload after expiry can become keys.
    pub fn with_clipboard_idle_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.set_clipboard_idle_timeout(timeout);
        self
    }

    /// Change the clipboard idle timeout, restarting the wait in an active reply.
    ///
    /// `None` disables idle recovery. Live async streams refresh their waits
    /// when the deadline changes. See [`Self::with_clipboard_idle_timeout`].
    pub fn set_clipboard_idle_timeout(&mut self, timeout: Option<Duration>) {
        #[cfg(feature = "async")]
        let previous = self.clipboard_deadline;
        self.clipboard_idle_timeout = timeout;
        self.clipboard_deadline = if self.parser.in_clipboard() {
            timeout.map(|t| Instant::now() + t)
        } else {
            None
        };
        #[cfg(feature = "async")]
        if self.clipboard_deadline != previous {
            self.wake_deadline_waiters();
        }
    }

    /// Set the idle timeout for a streamed control string.
    ///
    /// After [`Event::StringStart`], new input restarts the idle wait. Expiry
    /// flushes retained bytes as a final [`Event::StringChunk`], then emits
    /// [`Event::StringEnd`] with `complete: false` and decodes later input
    /// normally. The default is `Some(`[`DEFAULT_STRING_IDLE_TIMEOUT`]`)`.
    /// `None` disables idle recovery.
    ///
    /// This is a recovery heuristic: keys before expiry can become string
    /// bytes, and delayed string bytes after expiry can become keys.
    pub fn with_string_idle_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.set_string_idle_timeout(timeout);
        self
    }

    /// Change the string idle timeout, restarting the wait in an active string.
    ///
    /// `None` disables idle recovery. Live async streams refresh their waits
    /// when the deadline changes. See [`Self::with_string_idle_timeout`].
    pub fn set_string_idle_timeout(&mut self, timeout: Option<Duration>) {
        #[cfg(feature = "async")]
        let previous = self.string_deadline;
        self.string_idle_timeout = timeout;
        self.string_deadline = if self.parser.in_string() {
            timeout.map(|t| Instant::now() + t)
        } else {
            None
        };
        #[cfg(feature = "async")]
        if self.string_deadline != previous {
            self.wake_deadline_waiters();
        }
    }

    #[cfg(feature = "async")]
    fn wake_deadline_waiters(&mut self) {
        self.deadline_wakers.retain(|weak| {
            if let Some(waker) = weak.upgrade() {
                waker.notify();
                true
            } else {
                false
            }
        });
    }

    #[cfg(feature = "async")]
    fn advance_input_generation(&self) {
        if let Some(generation) = &self.input_generation {
            generation.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Return a cloneable [`Waker`] bound to this source.
    ///
    /// Use the returned handle from another thread to interrupt a blocking
    /// [`EventSource::poll`] or [`EventSource::read`]. Cloning the waker does
    /// not clone the source or its input handle.
    pub fn waker(&self) -> Waker {
        self.waker.clone()
    }

    /// Return whether out-of-band resize handling is enabled.
    ///
    /// On Unix, `true` means a readable SIGWINCH pipe can produce
    /// [`Event::Resize`]. On Windows, resize events always come from console
    /// input records and this flag has no practical effect.
    pub fn handle_resize(&self) -> bool {
        self.handle_resize
    }

    /// Control whether the source delivers [`Event::Resize`] from the
    /// kernel's out-of-band window-resize notification (`SIGWINCH` on
    /// Unix). Defaults to `true`.
    ///
    /// Set this to `false` after enabling in-band resize reports (DEC
    /// mode 2048): the terminal then reports size changes in-band as
    /// `CSI 48 t`, which the decoder surfaces as [`Event::Resize`], so
    /// leaving the `SIGWINCH` path on would deliver each resize twice.
    /// Restore it to `true` when in-band reporting is disabled again.
    ///
    /// No effect on Windows, where resize events always come from console
    /// input records.
    pub fn set_handle_resize(&mut self, enable: bool) {
        self.handle_resize = enable;
    }

    /// Wait up to `timeout` for at least one event to become available.
    ///
    /// This method performs I/O, drains decoder output into the internal queue,
    /// handles resize notifications, and resolves any expired ESC or paste
    /// deadlines. `None` means block until an event or wake; `Some(Duration::ZERO)`
    /// means perform a non-blocking readiness pass.
    /// A caller timeout preserves an incomplete control string for the next poll.
    ///
    /// A platform whose wait takes a whole number of milliseconds rounds a
    /// fractional millisecond up, so such a wait can return up to a
    /// millisecond after the deadline.
    ///
    /// Returns:
    ///
    /// * `Ok(true)` when the queue has at least one event;
    /// * `Ok(false)` when the timeout elapsed or a paired [`Waker`] interrupted
    ///   the wait without producing an event;
    /// * `Err(_)` for fatal input or platform readiness errors.
    ///
    /// Ready and already queued events take priority and leave the wake pending.
    /// A later poll with no event clears the wake and returns `Ok(false)`.
    pub fn poll(&mut self, timeout: Option<Duration>) -> io::Result<bool> {
        if !self.queue.is_empty() {
            return Ok(true);
        }
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            let remaining = deadline.map(|d| d.saturating_duration_since(Instant::now()));
            match self.fill(remaining) {
                Ok(()) => {
                    if !self.queue.is_empty() {
                        return Ok(true);
                    }
                    if let Some(left) = remaining
                        && left.is_zero()
                    {
                        return Ok(false);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(false),
                Err(e) => return Err(e),
            }
        }
    }

    /// Return the next queued event without performing I/O.
    ///
    /// This takes one event from the internal queue, expanding one occurrence
    /// of a repeat run. Call [`EventSource::poll`] first when
    /// the queue may be empty but input could be ready. Returns `None` when no
    /// event is currently queued.
    pub fn try_read(&mut self) -> Option<Event> {
        self.queue.pop_front()
    }

    /// One read-decode cycle: resolve overdue lone Escape or transfer deadlines,
    /// wait up to `timeout` for readiness, then service it. Winch surfaces a
    /// [`Event::Resize`]; a [`Waker`] surfaces `Err(Interrupted)` if no event
    /// or input error is available. Resolve an expired outer Escape prefix
    /// before decoding ready input. A wait with no input ready resolves the
    /// decode deadline it was tightened to. Fills [`Self::queue`].
    pub(super) fn fill(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.fill_with_input_ready_at(timeout, None)
    }

    pub(super) fn fill_with_input_ready_at(
        &mut self,
        timeout: Option<Duration>,
        input_ready_at: Option<Instant>,
    ) -> io::Result<()> {
        // A late key must not join an expired lone Escape. Partial sequences
        // get a readiness check first, since continuation bytes may be queued.
        // A zero timeout gives a lone Escape the same check. Idle transfers end
        // before new input can join their payload.
        if (self.parser.lone_escape_pending() && !self.esc_timeout.is_zero())
            || self.parser.in_paste()
            || self.parser.in_clipboard()
            || self.parser.in_string()
        {
            self.expire_elapsed();
        }
        if !self.queue.is_empty() {
            return Ok(());
        }
        if let Some(error) = self.pending_error.take() {
            return Err(error);
        }

        let effective = self.effective_timeout(timeout);
        let mut ready = [false; READY_SLOTS];
        self.poller.poll(&mut ready, effective)?;
        let input_ready_at =
            ready[READY_INPUT].then(|| input_ready_at.unwrap_or_else(Instant::now));

        #[cfg(unix)]
        if ready[READY_WINCH] {
            self.handle_winch()?;
        }

        if let Some(ready_at) = input_ready_at {
            if self.parser.in_paste() || self.parser.in_clipboard() || self.parser.in_string() {
                self.expire_elapsed();
            } else if self.parser.escape_before_sequence()
                && self.esc_deadline.is_some_and(|d| d <= ready_at)
            {
                self.expire_partial();
            }
            #[cfg(feature = "async")]
            self.advance_input_generation();
            let result = self.drain_input(ready_at);
            #[cfg(feature = "async")]
            self.advance_input_generation();
            // The read took every ready byte, so a zero timeout resolves a lone
            // Escape now.
            if result.is_ok() && self.esc_timeout.is_zero() && self.parser.lone_escape_pending() {
                self.expire_partial();
            }
            if let Err(error) = result {
                // A failed read supplies no continuation bytes.
                self.expire_elapsed();
                if self.parser.separated_sequence_pending() {
                    self.expire_partial();
                }
                self.expire_paste();
                self.expire_clipboard();
                self.expire_string();
                #[cfg(windows)]
                self.reset_console_pairing();
                self.pending_error = Some(error);
            }
        } else {
            // The wait was tightened to a decode deadline that has elapsed.
            self.expire_elapsed();
        }
        if !self.queue.is_empty() {
            return Ok(());
        }
        if let Some(error) = self.pending_error.take() {
            return Err(error);
        }
        if ready[READY_WAKE] {
            self.waker.clear()?;
            // A shared reader can leave a new deadline behind after draining readiness.
            #[cfg(feature = "async")]
            self.wake_deadline_waiters();
            return Err(io::Error::new(io::ErrorKind::Interrupted, "wake"));
        }
        Ok(())
    }

    /// Block until the next event is available, then return it.
    ///
    /// This calls [`EventSource::poll`] with no caller timeout, then returns
    /// the next event. Ready events leave a pending wake for a later read.
    ///
    /// Returns [`io::ErrorKind::Interrupted`] if a paired [`Waker`] fired while
    /// waiting, and propagates fatal input/readiness errors.
    pub fn read(&mut self) -> io::Result<Event> {
        if !self.poll(None)? {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "wake"));
        }
        Ok(self
            .queue
            .pop_front()
            .expect("poll reported a queued event"))
    }

    /// Wait up to `timeout` for the next event, then return it.
    ///
    /// This is [`poll`](Self::poll) followed by [`try_read`](Self::try_read).
    /// `Ok(None)` means that the timeout elapsed or a paired [`Waker`]
    /// interrupted the wait. A zero timeout checks for input without
    /// blocking.
    ///
    /// # Errors
    ///
    /// Propagates fatal input/readiness errors.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn main() -> std::io::Result<()> {
    /// use std::time::Duration;
    /// use uncurses::event::EventSource;
    ///
    /// let mut events = EventSource::new(std::io::stdin())?;
    /// match events.read_timeout(Duration::from_millis(100))? {
    ///     Some(event) => println!("{event:?}"),
    ///     None => println!("no input yet"),
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn read_timeout(&mut self, timeout: Duration) -> io::Result<Option<Event>> {
        self.poll(Some(timeout))?;
        Ok(self.try_read())
    }

    /// Return an event to the front of the queue, so the next
    /// [`read`](Self::read) / [`try_read`](Self::try_read) yields it before
    /// anything already queued. Use to put back an event read while waiting
    /// for a specific reply (e.g. a cursor-position report), preserving it
    /// for normal delivery. Restore a batch in original order by unreading
    /// in reverse.
    pub fn unread(&mut self, event: Event) {
        self.queue.push_front(event);
        #[cfg(feature = "async")]
        self.wake_deadline_waiters();
    }

    /// Push a freshly produced event onto the queue.
    pub(super) fn emit(&mut self, ev: Event) {
        self.queue.push_back(ev);
    }

    #[cfg(all(test, unix))]
    pub(super) fn feed_bytes(&mut self, bytes: &[u8]) {
        self.feed_ready_bytes(bytes, Instant::now());
    }

    /// Feed serialized console bytes from one readiness batch.
    #[cfg(any(windows, test))]
    pub(super) fn feed_ready_bytes(&mut self, mut bytes: &[u8], ready_at: Instant) {
        #[cfg(debug_assertions)]
        crate::trace::tee_input(bytes);
        while !bytes.is_empty() {
            if self.pending.is_full() {
                self.consume_out_of_band(self.pending.len());
                self.pending.clear();
                self.parser.clear_escape_state();
                self.esc_deadline = None;
            }
            let count = self.pending.append(bytes);
            bytes = &bytes[count..];
            self.drain_parser(ready_at);
        }
    }

    /// Drive the parser as far as it will go against the bytes
    /// currently in `pending`, pushing extracted events onto the
    /// queue and arming the appropriate timeout deadline.
    ///
    /// Fresh input refreshes the active transfer or Escape deadline.
    /// Escape timing starts at readiness, before any read or decode work.
    /// Other control strings wait for a terminator or an interrupting Escape.
    pub(super) fn drain_parser(&mut self, escape_started_at: Instant) {
        loop {
            // Out-of-band console events go out between tokens.
            #[cfg(any(windows, test))]
            self.release_out_of_band();
            let (n, run) = self.parser.parse_one_run(self.pending.slice());
            if n == 0 && run.is_none() {
                break;
            }
            if n > 0 {
                self.pending.consume(n);
                #[cfg(any(windows, test))]
                self.consume_out_of_band(n);
            }
            if let Some(run) = run {
                self.queue.push_run(run);
            }
        }

        self.clipboard_deadline = if self.parser.in_clipboard() {
            self.clipboard_idle_timeout.map(|t| Instant::now() + t)
        } else {
            None
        };
        self.string_deadline = if self.parser.in_string() {
            self.string_idle_timeout.map(|t| Instant::now() + t)
        } else {
            None
        };
        if self.parser.in_paste() {
            // In paste: only the paste-idle timer applies. Reset on
            // every drain (input has just arrived).
            self.esc_deadline = None;
            self.paste_deadline = self.paste_idle_timeout.map(|t| Instant::now() + t);
            return;
        }

        // Not in paste: clear paste deadline; arm esc deadline if a
        // partial sequence sits at the head.
        self.paste_deadline = None;
        if self.parser.waiting_for_terminator() {
            self.esc_deadline = None;
            return;
        }
        if self.parser.escape_timeout_pending() {
            self.esc_deadline = Some(escape_started_at + self.esc_timeout);
        } else {
            self.esc_deadline = None;
        }
    }

    /// Force-resolve a buffered partial sequence whose ESC deadline
    /// elapsed.
    pub(super) fn expire_partial(&mut self) {
        self.esc_deadline = None;
        if self.pending.first().is_none() {
            return;
        }
        if self.parser.escape_before_sequence() {
            while let Some(event) = self.parser.expire_escape_prefix() {
                self.emit(event);
            }
            self.drain_parser(Instant::now());
            return;
        }
        // Flip the decoder into expired mode so its ESC handler can
        // commit buffered partial sequences (e.g. resolving
        // `\x1b\x1b` to `Alt+Esc`). Anything the decoder still can't
        // consume falls back to the single-byte fallback below.
        self.parser.set_expired(true);
        self.drain_parser(Instant::now());
        while !self.parser.waiting_for_terminator() {
            let Some(b0) = self.pending.first() else {
                break;
            };
            let ev = self
                .parser
                .expire_leading(b0)
                .unwrap_or_else(|| Event::Unknown {
                    kind: SequenceKind::Raw,
                    bytes: vec![b0],
                });
            self.pending.consume(1);
            self.emit(ev);
            #[cfg(any(windows, test))]
            self.consume_out_of_band(1);
            self.drain_parser(Instant::now());
        }
        self.parser.set_expired(false);
    }

    /// Force-close a stuck bracketed paste. Flushes any leftover
    /// pending bytes as a final `PasteChunk`, then enqueues
    /// `PasteEnd { complete: false }` and clears the decoder's paste state.
    ///
    /// Called from `pump` when the paste-idle deadline elapses, and
    /// from the public [`EventSource::end_paste`] escape hatch.
    pub(super) fn expire_paste(&mut self) {
        self.paste_deadline = None;
        if !self.parser.in_paste() {
            return;
        }
        if !self.pending.is_empty() {
            let bytes = self.pending.slice().to_vec();
            self.pending.clear();
            self.emit(Event::PasteChunk(bytes));
        }
        if let Some(ev) = self.parser.end_paste() {
            self.emit(ev);
        }
    }

    /// Force-exit bracketed paste mode.
    ///
    /// If the decoder is currently inside a paste, this flushes any pending
    /// bytes as a [`Event::PasteChunk`], queues [`Event::PasteEnd`] with
    /// `complete: false`, and clears paste state so later bytes parse as input.
    /// Use it when an
    /// embedding application enforces a paste size cap, user cancellation, or a
    /// custom watchdog. It has no effect outside paste mode and never panics.
    /// An active async stream wakes to deliver the queued events.
    pub fn end_paste(&mut self) {
        if self.parser.in_paste() {
            self.expire_paste();
            #[cfg(feature = "async")]
            self.wake_deadline_waiters();
        }
    }

    fn expire_clipboard(&mut self) {
        self.clipboard_deadline = None;
        if let Some(end) = self.parser.end_clipboard() {
            if !self.pending.is_empty() {
                let bytes = self.pending.slice().to_vec();
                self.pending.clear();
                self.emit(Event::ClipboardChunk(bytes));
            }
            self.emit(end);
        }
    }

    fn expire_string(&mut self) {
        self.string_deadline = None;
        if let Some(end) = self.parser.end_string() {
            if !self.pending.is_empty() {
                let bytes = self.pending.slice().to_vec();
                self.pending.clear();
                self.emit(Event::StringChunk(bytes));
            }
            self.emit(end);
        }
    }

    /// Force-exit an OSC 52 reply.
    ///
    /// Flushes retained bytes as a final [`Event::ClipboardChunk`], then queues
    /// [`Event::ClipboardEnd`] with `complete: false`. Later input is decoded
    /// normally. Use this for a size cap, cancellation, or custom recovery.
    /// This has no effect outside a reply. An active async stream wakes to
    /// deliver the queued events.
    pub fn end_clipboard(&mut self) {
        if self.parser.in_clipboard() {
            self.expire_clipboard();
            #[cfg(feature = "async")]
            self.wake_deadline_waiters();
        }
    }

    /// Force-exit a streamed control string.
    ///
    /// Flushes retained bytes as a final [`Event::StringChunk`], then queues
    /// [`Event::StringEnd`] with `complete: false`. Later input is decoded
    /// normally. Use this for a size cap, cancellation, or custom recovery.
    /// This has no effect outside a streamed string. An active async stream
    /// wakes to deliver the queued events.
    pub fn end_string(&mut self) {
        if self.parser.in_string() {
            self.expire_string();
            #[cfg(feature = "async")]
            self.wake_deadline_waiters();
        }
    }

    /// Resolve any decode deadline that has already elapsed.
    /// A buffered partial `ESC` past its window becomes a
    /// bare `Esc`; idle transfers past their windows are force-closed.
    /// Run before input for a lone Escape or transfer, and after a wait that
    /// returned no input for other partial sequences.
    /// A no-op when no deadline is overdue;
    /// transfer and Escape deadlines govern separate decoder states.
    pub(super) fn expire_elapsed(&mut self) {
        let now = Instant::now();
        if self.parser.in_paste() {
            if self.paste_deadline.is_some_and(|d| d <= now) {
                self.expire_paste();
            }
        } else if self.parser.in_clipboard() {
            if self.clipboard_deadline.is_some_and(|d| d <= now) {
                self.expire_clipboard();
            }
        } else if self.parser.in_string() {
            if self.string_deadline.is_some_and(|d| d <= now) {
                self.expire_string();
            }
        } else if self.esc_deadline.is_some_and(|d| d <= now) {
            self.expire_partial();
        }
    }

    /// Effective wait for the next readiness poll: the caller's `timeout`
    /// tightened to the nearest decode deadline (Escape, paste, clipboard, or string)
    /// so a buffered partial sequence resolves promptly even when the caller
    /// asked to block longer.
    pub(super) fn effective_timeout(&self, timeout: Option<Duration>) -> Option<Duration> {
        let now = Instant::now();
        let deadline = [
            self.esc_deadline,
            self.paste_deadline,
            self.clipboard_deadline,
            self.string_deadline,
        ]
        .into_iter()
        .flatten()
        .min();
        let internal = deadline.map(|d| d.saturating_duration_since(now));
        match (timeout, internal) {
            (Some(t), Some(i)) => Some(t.min(i)),
            (None, i) => i,
            (t, None) => t,
        }
    }
}

#[cfg(all(test, unix))]
mod win32_repeat_tests {
    use super::*;
    use crate::event::{KeyCode, KeyModifiers};
    use std::io::Write;
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;

    #[test]
    fn maximum_win32_runs_stay_compact_and_preserve_delivery() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer
            .write_all(b"\x1b[65;30;97;1;0;65535_\x1b[66;48;98;1;0;65535_z")
            .unwrap();
        writer.shutdown(Shutdown::Write).unwrap();
        let mut source = EventSource::new(reader).unwrap();
        assert!(source.poll(Some(Duration::ZERO)).unwrap());
        assert_eq!(source.queue.len(), 3);

        for code in [KeyCode::Char('a'), KeyCode::Char('b')] {
            for index in 0..65535 {
                let Event::KeyPress(key) = source.read().unwrap() else {
                    panic!("expected a Win32 key press");
                };
                assert_eq!(key.code, code);
                assert_eq!(key.modifiers, KeyModifiers::empty());
                assert_eq!(key.repeat, index != 0);
                if index == 1 {
                    source.unread(Event::KeyPress(key));
                    assert!(matches!(source.try_read(),
                        Some(Event::KeyPress(key)) if key.code == code && key.repeat));
                }
            }
        }
        assert!(matches!(source.read().unwrap(),
            Event::KeyPress(key) if key.code == KeyCode::Char('z') && !key.repeat));
        assert_eq!(
            source.read().unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }
}

#[cfg(all(test, unix))]
mod drag_drop_tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn drag_drop_maximum_payload_fits_the_source_buffer() {
        let (reader, mut writer) = io::pipe().unwrap();
        let mut source = EventSource::new(reader).unwrap();
        let payload = vec![b'A'; 4096];
        let body = [b"72;t=r:x=1;".as_slice(), &payload].concat();
        let writer = std::thread::spawn(move || -> io::Result<()> {
            writer.write_all(b"\x1b]")?;
            writer.write_all(&body)?;
            writer.write_all(b"\x1b\\")
        });
        let event = source.read();
        writer.join().unwrap().unwrap();
        assert_eq!(
            event.unwrap(),
            Event::DragDrop {
                options: vec![("t".into(), "r".into()), ("x".into(), "1".into())],
                payload,
            }
        );
    }

    #[test]
    fn long_unknown_strings_stream_without_becoming_keys() {
        let (reader, mut writer) = io::pipe().unwrap();
        let mut source = EventSource::new(reader).unwrap();
        let body = [b"1337;File=".as_slice(), &[b'a'; 10 * 1024]].concat();
        let wire = [b"\x1b]".as_slice(), &body, b"\x1b\\x"].concat();
        let writer = std::thread::spawn(move || writer.write_all(&wire));
        assert_eq!(
            source.read().unwrap(),
            Event::StringStart {
                kind: SequenceKind::Osc
            }
        );
        let mut received = Vec::new();
        loop {
            match source.read().unwrap() {
                Event::StringChunk(bytes) => received.extend(bytes),
                Event::StringEnd { complete: true } => break,
                event => panic!("unexpected string event: {event:?}"),
            }
        }
        writer.join().unwrap().unwrap();
        assert_eq!(received, body);
        assert!(matches!(source.read().unwrap(), Event::KeyPress(key)
            if key.code == crate::event::KeyCode::Char('x')));
    }

    #[test]
    fn drag_drop_batches_and_split_terminators_preserve_events() {
        let (reader, _writer) = io::pipe().unwrap();
        let mut source = EventSource::new(reader).unwrap();
        let payload = vec![b'A'; 4096];
        let frame = [b"\x1b]72;t=r:x=1;".as_slice(), &payload, b"\x1b\\"].concat();
        source.feed_bytes(&frame[..frame.len() - 1]);
        assert!(source.queue.is_empty());
        source.feed_bytes(&[b"\\".as_slice(), &frame, &frame, b"\x1b]72;t=q\x1b\\z"].concat());
        for _ in 0..3 {
            assert_eq!(
                source.queue.pop_front(),
                Some(Event::DragDrop {
                    options: vec![("t".into(), "r".into()), ("x".into(), "1".into())],
                    payload: payload.clone(),
                })
            );
        }
        assert!(matches!(
            source.queue.pop_front(),
            Some(Event::DragDrop { .. })
        ));
        assert!(matches!(source.queue.pop_front(), Some(Event::KeyPress(_))));
        assert!(source.queue.is_empty());
    }
}
