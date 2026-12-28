//! A Ratatui backend built from uncurses terminal and input helpers.
//!
//! Ratatui owns the frame buffers, viewport placement, and cell differences.
//! [`UncursesBackend`] paints changed cells into a [`Canvas`]. The renderer
//! tracks the cursor, pen, and displayed columns across draws.
//! [`Backend::flush`] delivers the buffered output.
//!
//! The backend owns a [`Terminal`] for raw mode
//! and device queries, plus one shared [`EventSource`].
//! Use [`UncursesBackend::read_event`], [`UncursesBackend::poll_event`], or
//! [`UncursesBackend::try_read_event`] for synchronous input. The `async`
//! feature adds [`UncursesBackend::event_stream`] over the same decoder.
//!
//! ## Setup and restoration
//!
//! [`UncursesBackend::stdio`] creates a backend over process stdio.
//! Constructors leave terminal modes unchanged. [`UncursesBackend::init`]
//! enters raw mode. Methods such as [`UncursesBackend::enable_bracketed_paste`]
//! and [`UncursesBackend::enable_mouse`] turn on terminal modes.
//! [`UncursesBackend::enter_alt_screen`] switches to the alt screen, and
//! [`UncursesBackend::leave_alt_screen`] returns to the main screen. For an
//! inline viewport, stay on the main screen.
//!
//! ```no_run
//! use uncurses::event::Event;
//! use uncurses_ratatui::UncursesBackend;
//!
//! fn main() -> std::io::Result<()> {
//!     let mut backend = UncursesBackend::stdio()?;
//!     backend.init()?;
//!     backend.enter_alt_screen()?;
//!     let mut terminal = ratatui::Terminal::new(backend)?;
//!     let result = (|| loop {
//!         terminal.draw(|frame| {
//!             frame.render_widget("Hello from Ratatui", frame.area());
//!         })?;
//!         if let Event::KeyPress(_) = terminal.backend().read_event()? {
//!             return Ok(());
//!         }
//!     })();
//!     let restore = terminal.backend_mut().restore();
//!     result.and(restore)
//! }
//! ```
//!
//! [`UncursesBackend::restore`] reports errors. Drop attempts cleanup and
//! logs errors.
//!
//! ## Terminal modes
//!
//! Backend methods set other terminal modes, such as the window title, Kitty
//! keyboard flags, focus reports, cursor style, and terminal colors. The backend
//! records each mode. [`UncursesBackend::restore`] resets them.
//! [`UncursesBackend::pause`] resets them and keeps the record, and
//! [`UncursesBackend::resume`] applies them again. On Unix,
//! `UncursesBackend::suspend` also stops the process.
//!
//! ## Terminal queries
//!
//! Use methods such as [`UncursesBackend::request_background_color`] or
//! [`UncursesBackend::request_mode`] to send individual requests. Each method
//! flushes its request. Handle replies alongside input events and set a
//! deadline if you need to wait for a reply.
//!
//! Ratatui requests cursor reports for inline setup and resized draws.
//! Read replies to application cursor requests before the next draw.

use std::io::{self, BufWriter, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ratatui::backend::{Backend, ClearType, WindowSize};
use ratatui::buffer::{Cell, CellDiffOption, CellWidth};
use ratatui::layout::{Position, Size};
use ratatui::style::{Color, Modifier};
use uncurses::ansi::{cursor, kitty, mode::Mode, screen, sgr};
use uncurses::event::{DecoderFlags, Event, EventSource, Input, KeyCode};
use uncurses::renderer::{Canvas, Drift, Glyph, Pen, Placement, Renderer};
use uncurses::terminal::{Stdin, Stdout, Terminal, TtyInput, TtyOutput};

#[doc(no_inline)]
pub use uncurses::ansi::cursor::CursorShape;
#[doc(no_inline)]
pub use uncurses::ansi::kitty::KittyKeyboardFlags;
#[doc(no_inline)]
pub use uncurses::event::ModifyOtherKeysMode;
#[doc(no_inline)]
pub use uncurses::program::{MouseTracking, ProgressState};

mod modes;

/// A copyable terminal output handle.
#[cfg(unix)]
pub trait Output: Write + Copy + std::os::fd::AsFd {}
#[cfg(unix)]
impl<T: Write + Copy + std::os::fd::AsFd> Output for T {}
/// A copyable terminal output handle.
#[cfg(windows)]
pub trait Output: Write + Copy + std::os::windows::io::AsHandle {}
#[cfg(windows)]
impl<T: Write + Copy + std::os::windows::io::AsHandle> Output for T {}

/// Startup settings applied by [`UncursesBackend::init`].
///
/// Terminal modes such as bracketed paste and mouse input have their own
/// methods, for example [`UncursesBackend::enable_bracketed_paste`] and
/// [`UncursesBackend::enable_mouse`].
#[derive(Debug, Clone, Default)]
pub struct BackendOptions {
    /// Select the initial legacy key mappings.
    ///
    /// [`UncursesBackend::init`] applies these flags. To change them after
    /// initialization, lock the handle from [`UncursesBackend::event_source`]
    /// and call [`EventSource::set_decoder_flags`]. Release the lock before
    /// reading events through the backend.
    pub legacy_keys: DecoderFlags,
}

const CURSOR_QUERY_TIMEOUT: Duration = Duration::from_millis(100);

/// A Ratatui backend with direct ANSI output and a shared [`EventSource`].
///
/// Ratatui selects changed cells. [`Backend::draw`] encodes those cells into
/// buffered output, and [`Backend::flush`] flushes the writer. Coordinates
/// remain absolute for fullscreen, fixed, and inline viewports.
///
/// Constructors leave terminal modes unchanged. Call [`init`](Self::init) for
/// raw mode and startup settings, then [`enter_alt_screen`](Self::enter_alt_screen)
/// if needed, and [`leave_alt_screen`](Self::leave_alt_screen) to return to the
/// main screen. Call [`restore`](Self::restore) to report cleanup errors.
/// Drop also attempts cleanup for an active session and logs any error.
pub struct UncursesBackend<I: Input + Copy, O: Output> {
    terminal: Terminal<I, O>,
    writer: BufWriter<O>,
    source: Arc<Mutex<EventSource<I>>>,
    options: BackendOptions,
    state: modes::State,
    paused: bool,
    raw: bool,
    cursor_visible: bool,
    sync_output: bool,
    frame: Vec<u8>,
    canvas: Canvas,
    renderer: Renderer,
}

impl UncursesBackend<Stdin, Stdout> {
    /// Create an inert backend over process standard input and output.
    ///
    /// Returns an error if the event source cannot initialize.
    pub fn stdio() -> io::Result<Self> {
        Self::new(Terminal::stdio())
    }
}

impl UncursesBackend<TtyInput, TtyOutput> {
    /// Create an inert backend over the controlling terminal.
    ///
    /// Returns an error if the terminal cannot open or the event source cannot initialize.
    pub fn open() -> io::Result<Self> {
        Self::new(Terminal::open()?)
    }
}

impl<I: Input + Copy, O: Output> UncursesBackend<I, O> {
    /// Create an inert backend over `terminal` with default settings.
    ///
    /// Returns an error if the event source cannot initialize.
    pub fn new(terminal: Terminal<I, O>) -> io::Result<Self> {
        Self::with_options(terminal, BackendOptions::default())
    }

    /// Create an inert backend with explicit startup settings.
    ///
    /// Returns an error if the event source cannot initialize.
    pub fn with_options(terminal: Terminal<I, O>, options: BackendOptions) -> io::Result<Self> {
        let source = EventSource::new(terminal.input())?;
        let writer = BufWriter::new(terminal.output());
        // The main screen is shared with what was there before.
        let mut canvas = Canvas::new(0, 0);
        canvas.unpaint();
        let mut renderer = Renderer::new();
        renderer.set_placement(Placement::Shared);
        // Ratatui lays out every cell itself.
        renderer.set_drift(Drift::Realign);
        renderer.configure_terminal(terminal.env(), true);
        renderer.assume_default_pen();
        Ok(Self {
            terminal,
            writer,
            source: Arc::new(Mutex::new(source)),
            options,
            state: modes::State::default(),
            paused: false,
            raw: false,
            cursor_visible: true,
            sync_output: false,
            frame: Vec::new(),
            canvas,
            renderer,
        })
    }

    #[cfg(test)]
    fn canvas_interned(&self) -> usize {
        self.canvas.interned()
    }

    /// Enable synchronized output for non-empty [`Backend::draw`] updates.
    ///
    /// Off by default. When enabled, the backend wraps cell changes in DEC mode
    /// 2026 so terminals that support it can display them together. Otherwise,
    /// the backend hides a visible cursor during the update and shows it again
    /// afterward. An already hidden cursor stays hidden.
    ///
    /// This only sets a preference for future draws. Use
    /// [`request_mode`](Self::request_mode) with [`Mode::SYNCHRONIZED_OUTPUT`]
    /// to check terminal support before you enable it. Ratatui sets the final
    /// cursor position and visibility separately after the cell update.
    pub fn set_synchronized_output(&mut self, enabled: bool) {
        self.sync_output = enabled;
        self.renderer.set_synchronized_output(enabled);
    }

    /// Whether synchronized output is enabled for cell updates.
    pub fn synchronized_output(&self) -> bool {
        self.sync_output
    }

    /// Borrow the terminal for environment and device queries.
    pub fn terminal(&self) -> &Terminal<I, O> {
        &self.terminal
    }

    /// Share the input source for decoder configuration or input handoff.
    ///
    /// Use one reader at a time. Release its lock before other backend calls.
    /// Drop streams and finish external reads before setup or restoration.
    pub fn event_source(&self) -> Arc<Mutex<EventSource<I>>> {
        Arc::clone(&self.source)
    }

    /// Poll input for up to `timeout` without removing the next event.
    ///
    /// Returns input errors. Panics if the source lock is poisoned.
    pub fn poll_event(&self, timeout: Option<Duration>) -> io::Result<bool> {
        self.source.lock().unwrap().poll(timeout)
    }

    /// Pop a queued event without input I/O.
    ///
    /// Panics if the source lock is poisoned.
    pub fn try_read_event(&self) -> io::Result<Option<Event>> {
        Ok(self.source.lock().unwrap().try_read())
    }

    /// Read the next event, with a blocking wait if needed.
    ///
    /// Returns input errors. Panics if the source lock is poisoned.
    pub fn read_event(&self) -> io::Result<Event> {
        self.source.lock().unwrap().read()
    }

    /// Wait up to `timeout` for the next event. `Ok(None)` means that none
    /// arrived.
    ///
    /// Returns input errors. Panics if the source lock is poisoned.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn main() -> std::io::Result<()> {
    /// use std::time::Duration;
    ///
    /// let mut backend = uncurses_ratatui::UncursesBackend::stdio()?;
    /// if let Some(event) = backend.read_event_timeout(Duration::from_millis(100))? {
    ///     println!("{event:?}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn read_event_timeout(&self, timeout: Duration) -> io::Result<Option<Event>> {
        self.source.lock().unwrap().read_timeout(timeout)
    }

    /// Put an event at the front of the input queue.
    ///
    /// Panics if the source lock is poisoned.
    pub fn unread_event(&self, event: Event) {
        self.source.lock().unwrap().unread(event);
    }

    /// Create an owned stream that shares this backend's decoder.
    #[cfg(feature = "async")]
    pub fn event_stream(&self) -> uncurses::event::EventStream<I>
    where
        I: 'static,
    {
        uncurses::event::EventStream::from_shared(self.event_source())
    }

    /// Enter raw mode and apply the legacy key mappings from [`BackendOptions`].
    ///
    /// Returns terminal errors. Cleanup remains available after errors.
    /// `init` writes no output. Enable terminal modes with their own methods.
    pub fn init(&mut self) -> io::Result<()> {
        self.enter_raw()?;
        self.source
            .lock()
            .unwrap()
            .set_decoder_flags(self.options.legacy_keys);
        Ok(())
    }

    fn enter_raw(&mut self) -> io::Result<()> {
        if !self.raw {
            self.terminal.make_raw()?;
            self.raw = true;
        }
        let mut source = self.source.lock().unwrap();
        #[cfg(windows)]
        source.set_vt_input(uncurses::terminal::has_vt_input(
            &self.terminal.get_state()?,
        ));
        #[cfg(unix)]
        source.set_handle_resize(!self.state.in_band_resize);
        Ok(())
    }

    /// Enter the alternate screen and flush output.
    ///
    /// Cursor visibility and the Kitty keyboard flags apply to the new buffer.
    /// Does nothing if the alternate screen is active.
    pub fn enter_alt_screen(&mut self) -> io::Result<()> {
        if self.state.alt_screen {
            return Ok(());
        }
        // Track the mode before output so cleanup covers partial writes.
        self.state.alt_screen = true;
        self.state.chosen.insert(Mode::ALT_SCREEN_SAVE_CURSOR);
        self.frame.clear();
        self.push_canvas_pen_reset();
        Mode::ALT_SCREEN_SAVE_CURSOR.push_set(&mut self.frame);
        self.push_buffer_modes();
        self.write_frame_buffer()?;
        // The alternate screen starts blank and is the application's.
        self.renderer.set_placement(Placement::Fullscreen);
        self.blank_screen();
        Ok(())
    }

    /// Leave the alternate screen and flush output.
    ///
    /// Does nothing if the backend did not enter the alternate screen. After an
    /// output error, [`restore`](Self::restore) still leaves the alternate screen.
    pub fn leave_alt_screen(&mut self) -> io::Result<()> {
        if !self.state.alt_screen {
            return Ok(());
        }
        self.frame.clear();
        self.push_canvas_pen_reset();
        if self.state.kitty_keyboard.is_some() {
            // Clear the alternate buffer's flags. That buffer stays inactive.
            kitty::push_set_kitty_keyboard(
                &mut self.frame,
                kitty::KittyKeyboardFlags::empty(),
                kitty::KittyKeyboardMode::Set,
            );
        }
        Mode::ALT_SCREEN_SAVE_CURSOR.push_reset(&mut self.frame);
        self.push_buffer_modes();
        self.write_frame_buffer()?;
        // Forget the mode only after the write, so restore() can retry it.
        self.state.alt_screen = false;
        // The main screen holds what was there before; share it, with
        // nothing of the canvas's on it. Both switches went out with the
        // default pen, which the return brings back.
        self.renderer.set_placement(Placement::Shared);
        self.renderer.assume_default_pen();
        self.canvas.unpaint();
        Ok(())
    }

    /// Push the per-buffer modes for a newly active screen buffer.
    fn push_buffer_modes(&mut self) {
        if self.cursor_visible {
            Mode::CURSOR_VISIBLE.push_set(&mut self.frame);
        } else {
            Mode::CURSOR_VISIBLE.push_reset(&mut self.frame);
        }
        if let Some(flags) = self.state.kitty_keyboard {
            kitty::push_set_kitty_keyboard(&mut self.frame, flags, kitty::KittyKeyboardMode::Set);
        }
    }

    /// Give the terminal back to the shell and keep the session state.
    ///
    /// Resets every applied mode, shows the cursor, and leaves raw mode.
    /// Terminal restoration runs even if output fails. Returns the first error.
    /// Call [`resume`](Self::resume) to continue the session.
    pub fn pause(&mut self) -> io::Result<()> {
        let (output, terminal) = self.release();
        // After a failure, Drop still runs restore().
        self.paused = output.is_ok() && terminal.is_ok();
        output.and(terminal)
    }

    /// Take the terminal back after [`pause`](Self::pause) or `suspend`.
    ///
    /// Enters raw mode and applies every recorded mode again. The screen
    /// can hold other output, so call Ratatui's `Terminal::clear` next to
    /// repaint the full frame.
    pub fn resume(&mut self) -> io::Result<()> {
        self.enter_raw()?;
        let paused = std::mem::replace(&mut self.paused, false);
        self.frame.clear();
        self.state
            .push_reapply(&mut self.frame, self.cursor_visible);
        // Other programs can hide the cursor during the pause.
        if paused && self.cursor_visible {
            Mode::CURSOR_VISIBLE.push_set(&mut self.frame);
        }
        self.write_frame_buffer()
    }

    /// Pause the session, then stop the process with `SIGTSTP`.
    ///
    /// Returns after the shell puts the process in the foreground again.
    /// Call [`resume`](Self::resume) next.
    #[cfg(unix)]
    pub fn suspend(&mut self) -> io::Result<()> {
        self.pause()?;
        // SAFETY: raise is async-signal-safe.
        unsafe { uncurses::libc::raise(uncurses::libc::SIGTSTP) };
        Ok(())
    }

    /// Reset session modes and styles, show the cursor, and restore raw mode.
    ///
    /// Terminal restoration runs even if output fails. Returns the first error.
    /// Drop streams and finish external reads before this call. After a
    /// successful call, the backend forgets every applied mode.
    pub fn restore(&mut self) -> io::Result<()> {
        let in_band_resize = self.state.in_band_resize;
        let (output, terminal) = self.release();
        if output.is_ok() {
            #[cfg(unix)]
            if in_band_resize {
                self.source.lock().unwrap().set_handle_resize(true);
            }
            #[cfg(not(unix))]
            let _ = in_band_resize;
            self.state = modes::State::default();
            self.cursor_visible = true;
            self.paused = false;
            // The shell has the main screen again, after a reset; a later
            // session shares it from scratch.
            self.renderer.set_placement(Placement::Shared);
            self.renderer.assume_default_pen();
            self.canvas.unpaint();
        }
        output.and(terminal)
    }

    /// Write the teardown sequences, then restore the saved terminal state.
    /// Returns the output result and the terminal result.
    fn release(&mut self) -> (io::Result<()>, io::Result<()>) {
        self.frame.clear();
        // Closes a link the canvas left open; the reset below covers SGR.
        self.push_canvas_pen_reset();
        self.state.push_teardown(&mut self.frame);
        sgr::push_sgr(&mut self.frame, &[]);
        Mode::CURSOR_VISIBLE.push_set(&mut self.frame);
        let output = self.write_frame_buffer();
        let terminal = self.terminal.restore();
        if terminal.is_ok() {
            self.raw = false;
        }
        #[cfg(windows)]
        let terminal = terminal.and_then(|()| {
            let state = self.terminal.get_state()?;
            self.source
                .lock()
                .unwrap()
                .set_vt_input(uncurses::terminal::has_vt_input(&state));
            Ok(())
        });
        (output, terminal)
    }
}

impl<I: Input + Copy, O: Output> Drop for UncursesBackend<I, O> {
    fn drop(&mut self) {
        let active = self.raw || self.state != modes::State::default() || !self.cursor_visible;
        if !self.paused
            && active
            && let Err(error) = self.restore()
        {
            eprintln!("failed to restore terminal: {error}");
        }
    }
}

impl<I: Input + Copy, O: Output> Write for UncursesBackend<I, O> {
    /// Close the active pen before an application writes its own bytes.
    /// They may change any cell, so the next draw puts back every cell the
    /// canvas holds.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.frame.clear();
        self.push_canvas_pen_reset();
        self.writer.write_all(&self.frame)?;
        self.forget_screen();
        self.renderer.forget_pen();
        self.writer.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

impl<I: Input + Copy, O: Output> UncursesBackend<I, O> {
    fn write_frame_buffer(&mut self) -> io::Result<()> {
        self.writer.write_all(&self.frame)?;
        self.writer.flush()
    }

    /// Note that output outside the canvas may have changed what the screen
    /// shows. Ratatui still holds what it drew and sends only what changes
    /// from that, so the canvas keeps it, and the next draw puts back every
    /// cell it paints. Nothing is cleared: a cell the canvas leaves alone
    /// stays as the output left it.
    fn forget_screen(&mut self) {
        let width = self.canvas.width();
        for y in 0..self.canvas.height() {
            self.renderer.forget_cells(0, y, width);
        }
    }

    /// Note that the screen was just erased to default blanks: Ratatui drew
    /// nothing on it yet, and neither has the canvas.
    fn blank_screen(&mut self) {
        self.renderer.assume_blank();
        self.renderer.assume_default_pen();
        self.canvas.claim_unpainted();
        self.canvas.clear();
    }

    /// Build sequences in the frame buffer, then write and flush them once.
    ///
    /// The pen is reset first: an erase or a scroll
    /// would otherwise paint with its background.
    fn write_frame(&mut self, build: impl FnOnce(&mut Vec<u8>)) -> io::Result<()> {
        self.frame.clear();
        self.push_canvas_pen_reset();
        build(&mut self.frame);
        self.write_frame_buffer()
    }

    /// Return to default styling before commands that may move the cursor.
    fn push_canvas_pen_reset(&mut self) {
        self.renderer.reset_pen(&mut self.frame);
        self.renderer.invalidate_tracked_cursor();
    }
}

impl<I: Input + Copy, O: Output> Backend for UncursesBackend<I, O> {
    type Error = io::Error;

    fn draw<'a, J>(&mut self, content: J) -> io::Result<()>
    where
        J: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut content = content.peekable();
        if content.peek().is_none() {
            return Ok(());
        }

        // The renderer brackets the frame: synchronized, or with a visible
        // cursor hidden meanwhile, and a frame too short to need it without.
        self.renderer.set_cursor_visible(self.cursor_visible);
        let Self {
            writer,
            frame,
            canvas,
            renderer,
            terminal,
            raw,
            ..
        } = self;
        frame.clear();
        let start = frame.len();
        {
            // Outside raw mode the terminal driver turns a line feed into CR LF.
            renderer.set_optimizations(renderer.optimizations().with_onlcr(!*raw));
            paint_cells(canvas, renderer, terminal, content);
            renderer.render(canvas, frame);
            if frame.len() == start {
                return Ok(());
            }
            // Pens and glyphs are made afresh each draw, so none is held
            // across one and the tables can shrink to what the frames use.
            let cells = usize::from(canvas.width()) * usize::from(canvas.height());
            if canvas.interned() > 4 * cells + 1024 {
                renderer.compact(canvas);
            }
            // The renderer counts the frame as shown; what failed to go out
            // goes out with the next one.
            writer
                .write_all(frame)
                .inspect_err(|_| renderer.invalidate())
        }
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        if self.cursor_visible {
            self.frame.clear();
            Mode::CURSOR_VISIBLE.push_reset(&mut self.frame);
            self.writer.write_all(&self.frame)?;
            self.cursor_visible = false;
        }
        self.writer.flush()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        // Ratatui's Terminal calls this on drop. While paused, another
        // program owns the terminal, so only record the state.
        if self.paused {
            self.cursor_visible = true;
            return Ok(());
        }
        if !self.cursor_visible {
            self.frame.clear();
            Mode::CURSOR_VISIBLE.push_set(&mut self.frame);
            self.writer.write_all(&self.frame)?;
            self.cursor_visible = true;
        }
        self.writer.flush()
    }

    /// Request a cursor report and wait up to 100 ms.
    ///
    /// Unrelated events retain their order. A row-1 report can also decode as
    /// F3; this method removes that ambiguity event. On timeout it returns the
    /// origin. Read replies to application cursor requests before this call.
    fn get_cursor_position(&mut self) -> io::Result<Position> {
        self.write_frame(cursor::push_request_cursor_position)?;
        let deadline = Instant::now() + CURSOR_QUERY_TIMEOUT;
        let mut source = self.source.lock().unwrap();
        let mut stash = Vec::new();
        let result = (|| {
            loop {
                match source.try_read() {
                    Some(Event::CursorPosition { position, .. }) => {
                        if position.y == 0
                            && position.x <= 15
                            && matches!(stash.last(), Some(Event::KeyPress(key))
                                if key.code == KeyCode::F(3) && !key.repeat)
                        {
                            stash.pop();
                        }
                        return Ok(Position::new(position.x, position.y));
                    }
                    Some(event) => stash.push(event),
                    None => {
                        let Some(remaining) = deadline.checked_duration_since(Instant::now())
                        else {
                            return Ok(Position::ORIGIN);
                        };
                        if !source.poll(Some(remaining))? {
                            return Ok(Position::ORIGIN);
                        }
                    }
                }
            }
        })();
        for event in stash.into_iter().rev() {
            source.unread(event);
        }
        result
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        let position = position.into();
        let Self {
            canvas,
            renderer,
            frame,
            ..
        } = self;
        if position.x < canvas.width() && position.y < canvas.height() {
            frame.clear();
            renderer.place_cursor(canvas, frame, position.x, position.y);
            return self.write_frame_buffer();
        }
        self.renderer.invalidate_tracked_cursor();
        self.write_frame(|frame| cursor::push_cup(frame, position.y, position.x))
    }

    fn clear(&mut self) -> io::Result<()> {
        self.clear_region(ClearType::All)
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.write_frame(|frame| match clear_type {
            ClearType::All => screen::push_ed(frame, 2),
            ClearType::AfterCursor => screen::push_ed(frame, 0),
            ClearType::BeforeCursor => screen::push_ed(frame, 1),
            ClearType::CurrentLine => screen::push_el(frame, 2),
            ClearType::UntilNewLine => screen::push_el(frame, 0),
        })?;
        if clear_type == ClearType::All {
            // Ratatui clears after a resize, so take the new size here.
            if let Ok(size) = self.terminal.get_window_size() {
                self.canvas.resize(size.col, size.row);
            }
            self.blank_screen();
        } else {
            self.forget_screen();
        }
        Ok(())
    }

    fn size(&self) -> io::Result<Size> {
        let size = self.terminal.get_window_size()?;
        Ok(Size::new(size.col, size.row))
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        let size = self.terminal.get_window_size()?;
        Ok(WindowSize {
            columns_rows: Size::new(size.col, size.row),
            pixels: Size::new(size.xpixel, size.ypixel),
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.write_frame(|frame| frame.extend(std::iter::repeat_n(b'\n', usize::from(n))))?;
        self.forget_screen();
        Ok(())
    }

    fn scroll_region_up(&mut self, region: std::ops::Range<u16>, amount: u16) -> io::Result<()> {
        if region.is_empty() || amount == 0 {
            return Ok(());
        }
        self.write_frame(|frame| {
            cursor::push_save_cursor(frame);
            if region.end - region.start == 1 {
                if region.start == 0 {
                    // DECSTBM needs two rows. Restore the second row after each
                    // scroll so only the first row enters scrollback.
                    screen::push_scroll_region(frame, 0, 1);
                    for _ in 0..amount {
                        screen::push_scroll_up(frame, 1);
                        screen::push_scroll_down(frame, 1);
                    }
                    screen::push_reset_scroll_region(frame);
                } else {
                    cursor::push_cup(frame, region.start, 0);
                    screen::push_erase_line(frame);
                }
            } else {
                screen::push_scroll_region(frame, region.start, region.end - 1);
                screen::push_scroll_up(frame, amount);
                screen::push_reset_scroll_region(frame);
            }
            cursor::push_restore_cursor(frame);
        })?;
        self.forget_screen();
        Ok(())
    }

    fn scroll_region_down(&mut self, region: std::ops::Range<u16>, amount: u16) -> io::Result<()> {
        if region.is_empty() || amount == 0 {
            return Ok(());
        }
        self.write_frame(|frame| {
            cursor::push_save_cursor(frame);
            if region.end - region.start == 1 {
                cursor::push_cup(frame, region.start, 0);
                screen::push_erase_line(frame);
            } else {
                screen::push_scroll_region(frame, region.start, region.end - 1);
                screen::push_scroll_down(frame, amount);
                screen::push_reset_scroll_region(frame);
            }
            cursor::push_restore_cursor(frame);
        })?;
        self.forget_screen();
        Ok(())
    }
}

/// Lets a [`ratatui::Terminal`] borrow the backend.
///
/// Ratatui fixes the viewport when it creates a terminal. Build a new terminal
/// over `&mut backend` to change the viewport at runtime. The backend keeps its
/// input queue and terminal modes across the change.
impl<I: Input + Copy, O: Output> Backend for &mut UncursesBackend<I, O> {
    type Error = io::Error;

    fn draw<'a, J>(&mut self, content: J) -> io::Result<()>
    where
        J: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        (**self).draw(content)
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        (**self).append_lines(n)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        (**self).hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        (**self).show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        (**self).get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        (**self).set_cursor_position(position)
    }

    fn clear(&mut self) -> io::Result<()> {
        (**self).clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        (**self).clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        (**self).size()
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        (**self).window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
        Backend::flush(*self)
    }

    fn scroll_region_up(&mut self, region: std::ops::Range<u16>, amount: u16) -> io::Result<()> {
        (**self).scroll_region_up(region, amount)
    }

    fn scroll_region_down(&mut self, region: std::ops::Range<u16>, amount: u16) -> io::Result<()> {
        (**self).scroll_region_down(region, amount)
    }
}

/// A Ratatui terminal over process standard input and output.
pub type DefaultTerminal = ratatui::Terminal<UncursesBackend<Stdin, Stdout>>;

/// Paint Ratatui's changed cells into the canvas, growing it to the window
/// when a cell falls outside.
fn paint_cells<'a, I: Input + Copy, O: Output>(
    canvas: &mut Canvas,
    renderer: &mut Renderer,
    terminal: &Terminal<I, O>,
    cells: impl Iterator<Item = (u16, u16, &'a Cell)>,
) {
    let mut last: Option<(CellStyle, Pen)> = None;
    for (x, y, cell) in cells {
        let symbol = cell.symbol();
        let ascii = match (symbol.as_bytes(), cell.diff_option) {
            (&[b], CellDiffOption::None) => Glyph::ascii(b),
            _ => None,
        };
        let width = if ascii.is_some() {
            1
        } else {
            u8::try_from(cell.cell_width()).unwrap_or(u8::MAX)
        };
        let end = x.saturating_add(u16::from(width.clamp(1, Glyph::MAX_WIDTH)));
        if end > canvas.width() || y >= canvas.height() {
            grow(canvas, renderer, terminal, x, y, end);
        }
        if cell.diff_option == CellDiffOption::AlwaysUpdate {
            renderer.forget_cells(x, y, end - x);
            canvas.touch_columns(x, y, end - x);
        }
        let style = (cell.fg, cell.bg, cell.underline_color, cell.modifier);
        let pen = match last {
            Some((last_style, pen)) if last_style == style => pen,
            _ => {
                let pen = canvas.pen(&uncurses_style(cell));
                last = Some((style, pen));
                pen
            }
        };
        // Ratatui measured the cell when it laid it out; keep its width so
        // the canvas places what follows where Ratatui did.
        let glyph = match ascii.or_else(|| canvas.glyph_of_width(symbol, width)) {
            Some(glyph) => glyph,
            // A symbol holding a control draws as a blank, never as the
            // control.
            None if symbol.chars().any(char::is_control) => Glyph::SPACE,
            // A symbol given more columns than it draws, by a forced width,
            // keeps them as blanks after it.
            None => {
                canvas.put_forced(x, y, symbol, width, pen);
                continue;
            }
        };
        // Ratatui models the columns a wide glyph leaves behind when it is
        // overwritten as default blanks and does not send them again, where
        // the canvas keeps their pen. Make them default blanks here too.
        let orphans = canvas.put(x, y, glyph, pen);
        if orphans > 0 {
            canvas.fill(
                x.saturating_add(u16::from(glyph.width())),
                y,
                orphans,
                Glyph::SPACE,
                Pen::DEFAULT,
            );
        }
    }
}

// A PTY can report zero columns. Grow for the complete glyph before
// painting and avoid inferring terminal wrap from a guessed width.
#[cold]
fn grow<I: Input + Copy, O: Output>(
    canvas: &mut Canvas,
    renderer: &mut Renderer,
    terminal: &Terminal<I, O>,
    x: u16,
    y: u16,
    end: u16,
) {
    let size = terminal.get_window_size().unwrap_or_default();
    renderer.set_autowrap(size.col != 0);
    let columns = if size.col == 0 {
        if end > canvas.width() {
            end.max(canvas.width().saturating_mul(2)).max(16)
        } else {
            canvas.width()
        }
    } else {
        size.col.max(x.saturating_add(1))
    };
    canvas.resize(
        columns.max(canvas.width()),
        size.row.max(y.saturating_add(1)).max(canvas.height()),
    );
}

/// The parts of a Ratatui cell that decide its pen.
type CellStyle = (Color, Color, Color, Modifier);

/// The uncurses style of a Ratatui cell.
fn uncurses_style(cell: &Cell) -> uncurses::style::Style {
    use uncurses::style::{AttrFlags, Style, UnderlineStyle};
    let mut attrs = AttrFlags::empty();
    for (from, to) in [
        (Modifier::BOLD, AttrFlags::BOLD),
        (Modifier::DIM, AttrFlags::FAINT),
        (Modifier::ITALIC, AttrFlags::ITALIC),
        (Modifier::SLOW_BLINK, AttrFlags::SLOW_BLINK),
        (Modifier::RAPID_BLINK, AttrFlags::RAPID_BLINK),
        (Modifier::REVERSED, AttrFlags::REVERSE),
        (Modifier::HIDDEN, AttrFlags::CONCEAL),
        (Modifier::CROSSED_OUT, AttrFlags::STRIKETHROUGH),
    ] {
        attrs.set(to, cell.modifier.contains(from));
    }
    let underline = if cell.modifier.contains(Modifier::UNDERLINED) {
        UnderlineStyle::Single
    } else {
        UnderlineStyle::None
    };
    Style {
        fg: uncurses_color(cell.fg),
        bg: uncurses_color(cell.bg),
        underline_color: uncurses_color(cell.underline_color),
        underline,
        attrs,
    }
}

/// The uncurses color of a Ratatui color; `Reset` is no color.
fn uncurses_color(color: Color) -> Option<uncurses::color::Color> {
    use uncurses::color::Color as C;
    let named = match color {
        Color::Reset => return None,
        Color::Rgb(r, g, b) => return Some(C::Rgb(r, g, b)),
        Color::Indexed(n) => return Some(C::Indexed(n)),
        Color::Black => 0,
        Color::Red => 1,
        Color::Green => 2,
        Color::Yellow => 3,
        Color::Blue => 4,
        Color::Magenta => 5,
        Color::Cyan => 6,
        Color::Gray => 7,
        Color::DarkGray => 8,
        Color::LightRed => 9,
        Color::LightGreen => 10,
        Color::LightYellow => 11,
        Color::LightBlue => 12,
        Color::LightMagenta => 13,
        Color::LightCyan => 14,
        Color::White => 15,
    };
    C::from_named(named)
}

#[cfg(all(test, unix))]
mod pty_tests {
    use std::fs::File;
    use std::io::{self, Write};
    use std::num::NonZeroU16;
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use ratatui::backend::{Backend, ClearType};
    use ratatui::buffer::{Buffer, Cell, CellDiffOption};
    use ratatui::layout::Rect;
    use ratatui::style::{Color, Modifier};
    use uncurses::libc;
    use uncurses::terminal::{EnvList, Terminal};

    use uncurses::ansi::cursor::{Cuf, Cup, push_restore_cursor, push_save_cursor};
    use uncurses::ansi::mode::{Mode, ResetMode, SetMode};
    use uncurses::ansi::screen::{El, ScrollRegion, Sd, Su};
    use uncurses::style::Style;

    use super::UncursesBackend;

    /// `inner` with the cursor saved before it and restored after.
    fn kept(inner: Vec<u8>) -> Vec<u8> {
        let mut out = Vec::new();
        push_save_cursor(&mut out);
        out.extend(inner);
        push_restore_cursor(&mut out);
        out
    }

    /// The bytes of typed values in a row.
    macro_rules! seq {
        ($($value:expr),+ $(,)?) => { uncurses::ansi::emit::to_vec(&($($value,)+)) };
    }

    struct Recorded {
        tty: &'static File,
        bytes: Mutex<Vec<u8>>,
        fail_next: AtomicBool,
    }

    impl Recorded {
        fn take(&self) -> Vec<u8> {
            std::mem::take(&mut self.bytes.lock().unwrap())
        }
    }

    #[derive(Clone, Copy)]
    struct Recorder(&'static Recorded);

    impl Write for Recorder {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.0.fail_next.swap(false, Ordering::Relaxed) {
                return Err(io::Error::other("injected write failure"));
            }
            self.0.bytes.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl AsFd for Recorder {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.0.tty.as_fd()
        }
    }

    fn pty_slave() -> Option<&'static File> {
        static PTSNAME: Mutex<()> = Mutex::new(());
        let _guard = PTSNAME.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            if master < 0 {
                return None;
            }
            if libc::grantpt(master) != 0 || libc::unlockpt(master) != 0 {
                libc::close(master);
                return None;
            }
            let name = libc::ptsname(master);
            let slave = if name.is_null() {
                -1
            } else {
                libc::open(name, libc::O_RDWR | libc::O_NOCTTY)
            };
            let mut probe: libc::termios = std::mem::zeroed();
            if slave < 0 || libc::tcgetattr(slave, &mut probe) != 0 {
                if slave >= 0 {
                    libc::close(slave);
                }
                libc::close(master);
                return None;
            }
            Box::leak(Box::new(File::from_raw_fd(master)));
            Some(Box::leak(Box::new(File::from_raw_fd(slave))))
        }
    }

    fn backend() -> Option<(UncursesBackend<&'static File, Recorder>, &'static Recorded)> {
        backend_with_options(super::BackendOptions::default())
    }

    fn backend_with_options(
        options: super::BackendOptions,
    ) -> Option<(UncursesBackend<&'static File, Recorder>, &'static Recorded)> {
        backend_with(
            options,
            EnvList::from_pairs([("TERM", "xterm-256color"), ("COLORTERM", "truecolor")]),
        )
    }

    fn backend_in(
        env: EnvList,
    ) -> Option<(UncursesBackend<&'static File, Recorder>, &'static Recorded)> {
        backend_with(super::BackendOptions::default(), env)
    }

    fn backend_with(
        options: super::BackendOptions,
        env: EnvList,
    ) -> Option<(UncursesBackend<&'static File, Recorder>, &'static Recorded)> {
        let tty = pty_slave()?;
        let recorded = Box::leak(Box::new(Recorded {
            tty,
            bytes: Mutex::new(Vec::new()),
            fail_next: AtomicBool::new(false),
        }));
        let terminal = Terminal::new(tty, Recorder(recorded), env);
        Some((
            UncursesBackend::with_options(terminal, options).expect("backend over a PTY"),
            recorded,
        ))
    }

    fn drawn(cells: &[(u16, u16, &Cell)]) -> Option<Vec<u8>> {
        let (mut backend, out) = backend()?;
        backend.hide_cursor().unwrap();
        out.take();
        backend.draw(cells.iter().copied()).unwrap();
        Backend::flush(&mut backend).unwrap();
        Some(out.take())
    }

    #[test]
    fn empty_updates_write_nothing() {
        let (mut backend, out) = backend().expect("PTY backend");
        for enabled in [false, true] {
            backend.set_synchronized_output(enabled);
            backend.draw(std::iter::empty()).unwrap();
            Backend::flush(&mut backend).unwrap();
            assert!(out.take().is_empty());
        }
    }

    #[test]
    fn adjacent_cells_share_style_and_sparse_cells_preserve_the_gap() {
        let mut cell = Cell::default();
        cell.set_symbol("x").set_fg(Color::Red);
        let Some(bytes) = drawn(&[(2, 4, &cell), (3, 4, &cell), (7, 4, &cell), (7, 5, &cell)])
        else {
            return;
        };
        let mut vt = vt100::Parser::new(10, 20, 0);
        vt.process(&seq![Cup::new(4, 4), "gap"]);
        vt.process(&bytes);
        for (x, y) in [(2, 4), (3, 4), (7, 4), (7, 5)] {
            let cell = vt.screen().cell(y, x).unwrap();
            assert_eq!(cell.contents(), "x");
            assert_eq!(cell.fgcolor(), vt100::Color::Idx(1));
        }
        assert_eq!(vt.screen().rows(4, 3).nth(4).unwrap(), "gap");
        assert_eq!(
            bytes
                .windows(5)
                .filter(|w| *w == seq![Style::new().fg(uncurses::color::Color::Red)])
                .count(),
            1
        );
    }

    #[test]
    fn unicode_cursor_moves_follow_ratatui_cell_positions() {
        let area = Rect::new(0, 7, 3, 1);
        let previous = Buffer::empty(area);
        for (text, expected) in [
            ("👨‍👩‍👧‍👦!", seq![Cup::new(7, 0), "👨‍👩‍👧‍👦", Cup::new(7, 2), "!"]),
            ("❤️!", seq![Cup::new(7, 0), "❤️", Cup::new(7, 2), "!"]),
        ] {
            let mut current = Buffer::empty(area);
            current.set_string(0, 7, text, Color::Reset);
            let Some(bytes) = drawn(&previous.diff(&current)) else {
                return;
            };
            assert_eq!(bytes, expected);
        }
    }

    #[test]
    fn wide_cells_share_cursor_position_with_adjacent_cells() {
        let area = Rect::new(0, 7, 12, 2);
        let previous = Buffer::empty(area);
        let mut current = Buffer::empty(area);
        current.set_string(0, 7, "界語!", Color::Reset);
        current.set_string(7, 7, "界", Color::Reset);
        current.set_string(10, 7, "語", Color::Reset);
        current.set_string(0, 8, "語", Color::Reset);
        let Some(bytes) = drawn(&previous.diff(&current)) else {
            return;
        };
        assert_eq!(
            bytes,
            seq![
                Cup::new(7, 0),
                "界語!",
                Cuf::new(2),
                "界",
                Cuf::new(1),
                "語\r\n語"
            ]
        );
    }

    #[test]
    fn draw_respects_ratatui_forced_width() {
        let mut first = Cell::default();
        first
            .set_symbol("abc")
            .set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::new(3).unwrap()));
        let mut second = Cell::default();
        second.set_symbol("!");
        let Some(bytes) = drawn(&[(0, 7, &first), (3, 7, &second)]) else {
            return;
        };
        assert_eq!(bytes, seq![Cup::new(7, 0), "abc!"]);
        // A letter forced to two columns keeps the second as a blank.
        let mut wide = Cell::default();
        wide.set_symbol("X")
            .set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::new(2).unwrap()));
        let bytes = drawn(&[(0, 7, &wide), (2, 7, &second)]).unwrap();
        assert_eq!(bytes, seq![Cup::new(7, 0), "X !"]);
    }

    #[test]
    fn repainting_rgb_blanks_skips_invisible_attributes_and_empty_brackets() {
        let Some((mut backend, out)) = backend() else {
            return;
        };
        let mut colored = Cell::default();
        colored
            .set_fg(Color::Rgb(1, 2, 3))
            .set_bg(Color::Indexed(200));
        colored.underline_color = Color::LightCyan;
        colored.modifier = ratatui::style::Modifier::BOLD;
        let plain = Cell::default();
        for i in 0..2 {
            backend
                .draw([(0, 0, &colored), (1, 0, &plain)].into_iter())
                .unwrap();
            Backend::flush(&mut backend).unwrap();
            if i == 0 {
                let bytes = out.take();
                let mut vt = vt100::Parser::new(2, 10, 0);
                vt.process(&bytes);
                assert_eq!(
                    vt.screen().cell(0, 0).unwrap().bgcolor(),
                    vt100::Color::Idx(200)
                );
                assert_eq!(
                    vt.screen().cell(0, 1).unwrap().bgcolor(),
                    vt100::Color::Default
                );
            } else {
                assert!(out.take().is_empty());
            }
        }
    }

    #[test]
    fn always_update_repairs_an_external_overwrite() {
        let (mut backend, out) = backend().unwrap();
        let mut cell = Cell::default();
        cell.set_symbol("x")
            .set_diff_option(CellDiffOption::AlwaysUpdate);
        for _ in 0..2 {
            backend.draw([(2, 0, &cell)].into_iter()).unwrap();
            Backend::flush(&mut backend).unwrap();
            assert!(out.take().contains(&b'x'));
        }
    }

    #[test]
    fn repeated_cursor_visibility_writes_only_changes() {
        let Some((mut backend, out)) = backend() else {
            return;
        };
        backend.hide_cursor().unwrap();
        backend.hide_cursor().unwrap();
        backend.show_cursor().unwrap();
        backend.show_cursor().unwrap();
        assert_eq!(out.take(), b"\x1b[?25l\x1b[?25h");
    }

    #[test]
    fn repeated_cursor_visibility_delivers_output_left_by_a_failed_flush() {
        let Some((mut backend, out)) = backend() else {
            return;
        };
        out.fail_next.store(true, Ordering::Relaxed);
        assert!(backend.hide_cursor().is_err());
        assert_eq!(out.take(), b"");
        backend.hide_cursor().unwrap();
        assert_eq!(out.take(), b"\x1b[?25l");
    }

    #[test]
    fn cursor_query_keeps_repeated_f3_and_event_order() {
        use uncurses::event::{Event, Key, KeyCode, KeyModifiers};
        use uncurses::layout::Position;

        let Some((mut backend, _)) = backend() else {
            return;
        };
        backend.unread_event(Event::CursorPosition {
            position: Position::new(0, 0),
            page: 0,
        });
        let mut repeat = Key::new(KeyCode::F(3), KeyModifiers::empty());
        repeat.repeat = true;
        backend.unread_event(Event::KeyPress(repeat));
        backend.unread_event(Event::FocusIn);
        assert_eq!(
            backend.get_cursor_position().unwrap(),
            ratatui::layout::Position::new(0, 0)
        );
        assert!(matches!(
            backend.try_read_event().unwrap(),
            Some(Event::FocusIn)
        ));
        assert!(matches!(
            backend.try_read_event().unwrap(),
            Some(Event::KeyPress(key)) if key.code == KeyCode::F(3) && key.repeat
        ));
    }

    #[test]
    fn draw_buffers_absolute_cells_and_flush_only_writes_bytes() {
        let Some((mut backend, out)) = backend() else {
            return;
        };
        let mut cell = ratatui::buffer::Cell::default();
        cell.set_symbol("x");
        backend.draw([(4, 8, &cell)].into_iter()).unwrap();
        assert!(out.take().is_empty());
        Backend::flush(&mut backend).unwrap();
        // Short, it goes out without hiding the cursor around it.
        assert_eq!(out.take(), seq![Cup::new(8, 4), "x"]);
        Backend::flush(&mut backend).unwrap();
        assert!(out.take().is_empty());
    }

    #[test]
    fn draw_uses_sync_or_cursor_fallback() {
        let mut cell = Cell::default();
        cell.set_symbol("x");
        // A long draw goes out synchronized, or with a visible cursor hidden
        // meanwhile; a short one, read in one piece, needs neither.
        let long: Vec<_> = (0..80)
            .flat_map(|x| [(x, 0, &cell), (x, 2, &cell)])
            .collect();
        for (sync, visible, open, close) in [
            (
                true,
                true,
                seq![SetMode(Mode::SYNCHRONIZED_OUTPUT)],
                seq![ResetMode(Mode::SYNCHRONIZED_OUTPUT)],
            ),
            (
                true,
                false,
                seq![SetMode(Mode::SYNCHRONIZED_OUTPUT)],
                seq![ResetMode(Mode::SYNCHRONIZED_OUTPUT)],
            ),
            (false, false, vec![], vec![]),
            (
                false,
                true,
                seq![ResetMode(Mode::CURSOR_VISIBLE)],
                seq![SetMode(Mode::CURSOR_VISIBLE)],
            ),
        ] {
            let (mut backend, out) = backend().expect("PTY backend");
            if visible {
                backend.show_cursor().unwrap();
            } else {
                backend.hide_cursor().unwrap();
            }
            out.take();
            backend.set_synchronized_output(sync);
            backend.draw([(0, 0, &cell)].into_iter()).unwrap();
            assert!(out.take().is_empty());
            Backend::flush(&mut backend).unwrap();
            assert_eq!(
                out.take(),
                seq![Cup::new(0, 0), "x"],
                "sync={sync}, visible={visible}"
            );
            backend.draw(long.iter().copied()).unwrap();
            Backend::flush(&mut backend).unwrap();
            let bytes = out.take();
            assert!(
                bytes.starts_with(&open) && bytes.ends_with(&close) && bytes.len() > 128,
                "sync={sync}, visible={visible}: {}",
                bytes.escape_ascii()
            );
        }
    }

    #[test]
    fn draw_returns_the_write_error_without_extra_output() {
        let (mut backend, out) = backend().expect("PTY backend");
        backend.set_synchronized_output(true);
        let mut cell = Cell::default();
        cell.set_symbol(&"x".repeat(backend.writer.capacity() + 1))
            .set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::new(1).unwrap()));
        out.fail_next.store(true, Ordering::Relaxed);
        let error = backend.draw([(0, 0, &cell)].into_iter()).unwrap_err();
        assert_eq!(error.to_string(), "injected write failure");
        assert!(out.take().is_empty());
    }

    #[test]
    fn clear_and_scroll_commands_reach_the_terminal() {
        let Some((mut backend, out)) = backend() else {
            return;
        };
        for clear in [
            ClearType::All,
            ClearType::AfterCursor,
            ClearType::BeforeCursor,
            ClearType::CurrentLine,
            ClearType::UntilNewLine,
        ] {
            backend.clear_region(clear).unwrap();
        }
        assert_eq!(out.take(), b"\x1b[2J\x1b[J\x1b[1J\x1b[2K\x1b[K");
        backend.scroll_region_up(3..8, 2).unwrap();
        backend.scroll_region_down(3..8, 1).unwrap();
        assert_eq!(
            out.take(),
            b"\x1b7\x1b[4;8r\x1b[2S\x1b[r\x1b8\x1b7\x1b[4;8r\x1b[T\x1b[r\x1b8"
        );
    }

    /// What Ratatui drew before a clear stays cleared, and what a partial
    /// clear or a scroll took from rows Ratatui still holds comes back; the
    /// pen goes back to the default before either.
    #[test]
    fn clears_and_scrolls_leave_the_screen_as_ratatui_holds_it() {
        let Some((mut backend, out)) = backend() else {
            return;
        };
        backend.enter_alt_screen().unwrap();
        out.take();
        let mut vt = vt100::Parser::new(24, 80, 0);
        let cell = |symbol: &str| {
            let mut cell = Cell::default();
            cell.set_symbol(symbol).set_bg(Color::Blue);
            cell
        };
        let (a, b, x, y) = (cell("a"), cell("b"), cell("x"), cell("y"));
        backend.draw([(0, 0, &x)].into_iter()).unwrap();
        backend.clear().unwrap();
        backend
            .draw([(1, 0, &y), (0, 2, &a), (0, 3, &b)].into_iter())
            .unwrap();
        Backend::flush(&mut backend).unwrap();
        vt.process(&out.take());
        assert_eq!(vt.screen().contents_between(0, 0, 0, 2), " y");
        // The scroll goes out with the default pen, not the blue one.
        backend.scroll_region_up(2..4, 1).unwrap();
        let scrolled = out.take();
        assert!(!scrolled.windows(3).any(|w| w == b"44m"), "{scrolled:?}");
        vt.process(&scrolled);
        backend.clear_region(ClearType::CurrentLine).unwrap();
        vt.process(&out.take());
        backend.draw([(5, 3, &x)].into_iter()).unwrap();
        Backend::flush(&mut backend).unwrap();
        vt.process(&out.take());
        let screen = vt.screen();
        assert_eq!(screen.contents_between(0, 0, 0, 2), " y");
        assert_eq!(screen.contents_between(2, 0, 2, 1), "a");
        assert_eq!(screen.contents_between(3, 0, 3, 6), "b    x");
    }

    #[test]
    fn single_row_scroll_preserves_adjacent_rows() {
        let Some((mut backend, out)) = backend() else {
            return;
        };
        backend.scroll_region_up(0..1, 2).unwrap();
        assert_eq!(
            out.take(),
            kept(seq![
                ScrollRegion {
                    top: 0,
                    bottom: Some(1)
                },
                Su::new(1),
                Sd::new(1),
                Su::new(1),
                Sd::new(1),
                ScrollRegion::SCREEN,
            ])
        );
        backend.scroll_region_up(3..4, 1).unwrap();
        backend.scroll_region_down(0..1, 1).unwrap();
        assert_eq!(
            out.take(),
            [
                kept(seq![Cup::new(3, 0), El::All]),
                kept(seq![Cup::new(0, 0), El::All]),
            ]
            .concat()
        );
    }

    #[test]
    fn append_lines_reports_output_failure() {
        let Some((mut backend, out)) = backend() else {
            return;
        };
        out.fail_next.store(true, Ordering::Relaxed);
        assert!(backend.append_lines(2).is_err());
        Backend::flush(&mut backend).unwrap();
        assert_eq!(out.take(), b"\n\n");
    }

    #[test]
    fn restore_leaves_raw_mode_even_when_output_fails() {
        let Some((mut backend, out)) = backend() else {
            return;
        };
        let before = backend.terminal.get_state().unwrap();
        backend.init().unwrap();
        let raw = backend.terminal.get_state().unwrap();
        assert_eq!(raw.input.as_ref().unwrap().c_lflag & libc::ICANON, 0);
        assert_ne!(before.input.as_ref().unwrap().c_lflag & libc::ICANON, 0);
        out.fail_next.store(true, Ordering::Relaxed);
        assert!(backend.restore().is_err());
        let restored = backend.terminal.get_state().unwrap();
        let flags = libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG | libc::IEXTEN;
        assert_eq!(
            restored.input.unwrap().c_lflag & flags,
            before.input.unwrap().c_lflag & flags
        );
        backend.restore().unwrap();
    }

    #[test]
    fn leave_alt_screen_keeps_the_mode_until_output_succeeds() {
        let Some((mut backend, out)) = backend() else {
            return;
        };
        backend.leave_alt_screen().unwrap();
        assert!(out.take().is_empty());
        backend.enter_alt_screen().unwrap();
        assert_eq!(out.take(), b"\x1b[?1049h\x1b[?25h");
        out.fail_next.store(true, Ordering::Relaxed);
        assert!(backend.leave_alt_screen().is_err());
        backend.restore().unwrap();
        // The failed write reaches the recorder, and restore() retries it.
        assert_eq!(
            out.take(),
            b"\x1b[?1049l\x1b[?25h\x1b[?1049l\x1b[m\x1b[?25h"
        );
        backend.enter_alt_screen().unwrap();
        backend.leave_alt_screen().unwrap();
        backend.restore().unwrap();
        assert_eq!(
            out.take(),
            b"\x1b[?1049h\x1b[?25h\x1b[?1049l\x1b[?25h\x1b[m\x1b[?25h"
        );
    }

    #[test]
    fn pause_and_resume_replay_modes_in_screen_buffer_order() {
        use super::KittyKeyboardFlags;

        let Some((mut backend, out)) = backend() else {
            return;
        };
        let canonical = |backend: &super::UncursesBackend<&'static File, Recorder>| {
            backend.terminal.get_state().unwrap().input.unwrap().c_lflag & libc::ICANON != 0
        };
        backend.init().unwrap();
        backend.enable_bracketed_paste().unwrap();
        backend
            .set_kitty_keyboard(Some(KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES))
            .unwrap();
        backend.enter_alt_screen().unwrap();
        backend.disable_focus_events().unwrap();
        backend.set_title("app").unwrap();
        backend.hide_cursor().unwrap();
        assert_eq!(
            out.take(),
            b"\x1b[?2004h\x1b[=1;1u\x1b[?1049h\x1b[?25h\x1b[=1;1u\x1b[?1004l\x1b]0;app\x1b\\\x1b[?25l"
        );

        // Pause clears the Kitty flags on each buffer and keeps the state.
        backend.pause().unwrap();
        assert!(canonical(&backend));
        assert_eq!(
            out.take(),
            b"\x1b[?2004l\x1b]0;\x1b\\\x1b[=0;1u\x1b[?1049l\x1b[=0;1u\x1b[m\x1b[?25h"
        );
        backend.resume().unwrap();
        assert!(!canonical(&backend));
        // The explicit focus reset is applied again.
        assert_eq!(
            out.take(),
            b"\x1b[=1;1u\x1b[?1049h\x1b[=1;1u\x1b[?25l\x1b[?2004h\x1b[?1004l\x1b]0;app\x1b\\"
        );

        // Restore forgets the state, so a later resume applies nothing.
        backend.restore().unwrap();
        out.take();
        backend.resume().unwrap();
        assert!(out.take().is_empty());
        backend.restore().unwrap();
    }

    #[test]
    fn palette_batch_uses_one_sequence_and_restore_resets_each_entry() {
        let Some((mut backend, out)) = backend() else {
            return;
        };
        backend
            .set_palette_colors(&[
                (1, uncurses::color::Color::Rgb(1, 2, 3)),
                (200, uncurses::color::Color::Rgb(4, 5, 6)),
            ])
            .unwrap();
        assert_eq!(
            out.take(),
            b"\x1b]4;1;rgb:0101/0202/0303;200;rgb:0404/0505/0606\x07"
        );
        backend.restore().unwrap();
        let output = String::from_utf8(out.take()).unwrap();
        assert!(output.contains("\x1b]104;1\x07"), "{output:?}");
        assert!(output.contains("\x1b]104;200\x07"), "{output:?}");
    }

    #[test]
    fn drop_after_pause_writes_nothing() {
        let Some((mut backend, out)) = backend() else {
            return;
        };
        backend.init().unwrap();
        backend.pause().unwrap();
        out.take();
        drop(backend);
        assert!(out.take().is_empty());
    }

    #[test]
    fn drop_restores_after_failed_pause() {
        let Some((mut backend, out)) = backend() else {
            return;
        };
        backend.init().unwrap();
        backend.enable_bracketed_paste().unwrap();
        out.take();
        out.fail_next.store(true, Ordering::Relaxed);
        assert!(backend.pause().is_err());
        drop(backend);
        assert_eq!(
            out.take(),
            b"\x1b[?2004l\x1b[m\x1b[?25h\x1b[?2004l\x1b[m\x1b[?25h"
        );
    }

    #[test]
    fn resume_shows_the_cursor_after_pause() {
        let Some((mut backend, out)) = backend() else {
            return;
        };
        backend.init().unwrap();
        backend.enable_bracketed_paste().unwrap();
        backend.pause().unwrap();
        out.take();
        backend.resume().unwrap();
        assert_eq!(out.take(), b"\x1b[?2004h\x1b[?25h");
        backend.restore().unwrap();
    }

    #[test]
    fn dropping_a_paused_terminal_writes_nothing() {
        let Some((backend, out)) = backend() else {
            return;
        };
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.backend_mut().init().unwrap();
        terminal.hide_cursor().unwrap();
        terminal.backend_mut().pause().unwrap();
        out.take();
        drop(terminal);
        assert!(out.take().is_empty());
    }

    #[test]
    fn drop_restores_after_setup_failure() {
        let Some((mut backend, out)) = backend() else {
            return;
        };
        let before = backend.terminal.get_state().unwrap();
        let canonical = before.input.unwrap().c_lflag & libc::ICANON;
        assert_ne!(canonical, 0);
        backend.init().unwrap();
        out.fail_next.store(true, Ordering::Relaxed);
        assert!(backend.enable_bracketed_paste().is_err());
        assert_eq!(
            backend.terminal.get_state().unwrap().input.unwrap().c_lflag & libc::ICANON,
            0
        );
        drop(backend);
        assert_eq!(out.take(), b"\x1b[?2004h\x1b[?2004l\x1b[m\x1b[?25h");
        let after = Terminal::new(out.tty, out.tty, EnvList::new())
            .get_state()
            .unwrap();
        assert_eq!(after.input.unwrap().c_lflag & libc::ICANON, canonical);
    }

    #[test]
    fn init_applies_legacy_keys_and_preserves_the_saved_terminal_state() {
        let Some((mut backend, out)) = backend_with_options(super::BackendOptions {
            legacy_keys: uncurses::event::DecoderFlags::LF_IS_ENTER,
        }) else {
            return;
        };
        let before = backend.terminal.get_state().unwrap();
        let canonical = before.input.unwrap().c_lflag & libc::ICANON;
        assert_ne!(canonical, 0);
        backend.init().unwrap();
        assert!(out.take().is_empty());
        assert_eq!(
            backend.event_source().lock().unwrap().decoder_flags(),
            uncurses::event::DecoderFlags::LF_IS_ENTER
        );
        backend.init().unwrap();
        assert!(out.take().is_empty());
        backend.restore().unwrap();
        assert_eq!(
            backend.terminal.get_state().unwrap().input.unwrap().c_lflag & libc::ICANON,
            canonical
        );
        assert_eq!(out.take(), b"\x1b[m\x1b[?25h");
    }

    /// Give the PTY a window size, as a terminal emulator would.
    fn set_window_size(tty: &File, cols: u16, rows: u16) {
        let size = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: `tty` is an open PTY and `size` outlives the call.
        assert_eq!(
            unsafe { libc::ioctl(tty.as_raw_fd(), libc::TIOCSWINSZ, &size) },
            0
        );
    }

    type RecordedTerminal = ratatui::Terminal<UncursesBackend<&'static File, Recorder>>;

    /// A fullscreen Ratatui terminal over a canvas backend, and the emulator
    /// that reads its output.
    fn canvas_terminal(
        cols: u16,
        rows: u16,
    ) -> Option<(RecordedTerminal, &'static Recorded, vt100::Parser)> {
        let (mut backend, out) = backend_in(EnvList::from_pairs([
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
        ]))?;
        set_window_size(out.tty, cols, rows);
        // The canvas owns the screen once it is cleared, as ratatui does
        // for a fullscreen viewport.
        backend.clear().unwrap();
        let terminal = ratatui::Terminal::new(backend).unwrap();
        Some((terminal, out, vt100::Parser::new(rows, cols, 0)))
    }

    /// Assert the emulator shows a drawn buffer, symbol by symbol.
    #[track_caller]
    fn assert_matches_buffer(buffer: &Buffer, vt: &vt100::Parser) {
        let screen = vt.screen();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                let cell = &buffer[(x, y)];
                let shown = screen.cell(y, x).unwrap();
                if shown.is_wide_continuation() {
                    continue;
                }
                let contents = shown.contents();
                let text = if contents.is_empty() {
                    " "
                } else {
                    contents.as_str()
                };
                assert_eq!(text, cell.symbol(), "({x}, {y})\n{}", screen.contents());
                // A blank shows neither its foreground nor its weight.
                if text == " " && !cell.modifier.contains(Modifier::REVERSED) {
                    continue;
                }
                let fg = match cell.fg {
                    Color::Reset => vt100::Color::Default,
                    Color::Rgb(r, g, b) => vt100::Color::Rgb(r, g, b),
                    Color::Indexed(n) => vt100::Color::Idx(n),
                    _ => shown.fgcolor(),
                };
                assert_eq!(shown.fgcolor(), fg, "fg at ({x}, {y})");
                assert_eq!(
                    shown.bold(),
                    cell.modifier.contains(Modifier::BOLD),
                    "bold at ({x}, {y})"
                );
            }
        }
    }

    /// On the main screen the canvas shares the window: a fixed viewport
    /// draws its rows and leaves the shell's lines above it alone.
    #[test]
    fn a_canvas_under_a_fixed_viewport_keeps_rows_outside_it() {
        use ratatui::text::Line;
        use ratatui::widgets::Paragraph;
        let Some((backend, out)) = backend() else {
            return;
        };
        set_window_size(out.tty, 20, 10);
        let options = ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fixed(Rect::new(0, 6, 20, 3)),
        };
        let mut terminal = ratatui::Terminal::with_options(backend, options).unwrap();
        let mut vt = vt100::Parser::new(10, 20, 0);
        vt.process(b"shell history line");
        for text in ["in the viewport", "changed", "in the viewport"] {
            terminal
                .draw(|f| f.render_widget(Paragraph::new(Line::from(text)), f.area()))
                .unwrap();
            vt.process(&out.take());
            assert_eq!(
                vt.screen().rows(0, 20).next().unwrap(),
                "shell history line"
            );
            assert_eq!(vt.screen().rows(0, 20).nth(6).unwrap().trim_end(), text);
        }
    }

    /// The canvas reduces colors to the profile the environment reports.
    #[test]
    fn a_canvas_reduces_colors_for_a_256_color_terminal() {
        let Some((mut backend, out)) =
            backend_in(EnvList::from_pairs([("TERM", "xterm-256color")]))
        else {
            return;
        };
        set_window_size(out.tty, 10, 2);
        let mut cell = Cell::default();
        cell.set_symbol("x").set_fg(Color::Rgb(255, 0, 0));
        out.take();
        backend.draw([(0u16, 0u16, &cell)].into_iter()).unwrap();
        Backend::flush(&mut backend).unwrap();
        let bytes = String::from_utf8_lossy(&out.take()).into_owned();
        assert!(bytes.contains("38;5;196mx"), "{bytes:?}");
    }

    /// Ratatui does not sanitize symbols; the canvas draws a control as a
    /// blank rather than sending it.
    #[test]
    fn a_canvas_never_sends_a_control_from_a_symbol() {
        let Some((mut terminal, out, _)) = canvas_terminal(20, 2) else {
            return;
        };
        out.take();
        terminal
            .draw(|f| {
                f.buffer_mut()[(0, 0)].set_symbol("a\x1b]52;c;cHduZWQ=\x07");
            })
            .unwrap();
        let bytes = out.take();
        assert!(
            !bytes.windows(3).any(|w| w == b"]52"),
            "{:?}",
            String::from_utf8_lossy(&bytes)
        );
    }

    /// Distinct clusters in every draw do not grow the canvas's tables
    /// without bound.
    #[test]
    fn a_canvas_compacts_what_draws_no_longer_use() {
        let Some((mut terminal, out, mut vt)) = canvas_terminal(4, 1) else {
            return;
        };
        for i in 0..3000u32 {
            let cluster = format!("{}\u{301}", char::from_u32(0x4e00 + i).unwrap());
            let drawn = terminal
                .draw(|f| {
                    f.buffer_mut()[(0, 0)].set_symbol(&cluster);
                })
                .unwrap()
                .buffer
                .clone();
            vt.process(&out.take());
            assert_matches_buffer(&drawn, &vt);
        }
        assert!(terminal.backend().canvas_interned() < 2048);
    }

    #[test]
    fn canvas_draws_match_ratatui_buffers() {
        use ratatui::text::Line;
        use ratatui::widgets::Paragraph;
        let Some((mut terminal, out, mut vt)) = canvas_terminal(40, 10) else {
            return;
        };
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let pieces = [
            "ab",
            " ",
            "\u{4e2d}",
            "\u{6587}\u{5b57}",
            "x",
            "--",
            "\u{ff21}",
        ];
        for _ in 0..400 {
            let lines: Vec<Line> = (0..10)
                .map(|_| {
                    let text: String = (0..next() % 12)
                        .map(|_| pieces[(next() % pieces.len() as u64) as usize])
                        .collect();
                    let style =
                        ratatui::style::Style::new().fg(Color::Indexed((next() % 256) as u8));
                    Line::styled(text, if next() % 3 == 0 { style.bold() } else { style })
                })
                .collect();
            let drawn = terminal
                .draw(|f| f.render_widget(Paragraph::new(lines), f.area()))
                .unwrap()
                .buffer
                .clone();
            vt.process(&out.take());
            assert_matches_buffer(&drawn, &vt);
        }
    }

    #[test]
    fn a_scrolling_list_scrolls_through_the_canvas() {
        use ratatui::widgets::Paragraph;
        let Some((mut terminal, out, mut vt)) = canvas_terminal(40, 12) else {
            return;
        };
        terminal.backend_mut().set_synchronized_output(true);
        let log = |first: usize| {
            (first..first + 12)
                .map(|n| format!("{n:>4} | an entry in a long list"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        terminal
            .draw(|f| f.render_widget(Paragraph::new(log(0)), f.area()))
            .unwrap();
        vt.process(&out.take());
        let drawn = terminal
            .draw(|f| f.render_widget(Paragraph::new(log(1)), f.area()))
            .unwrap()
            .buffer
            .clone();
        let bytes = out.take();
        vt.process(&bytes);
        assert_matches_buffer(&drawn, &vt);
        let text = String::from_utf8_lossy(&bytes);
        // A line feed on the last row moves the list up.
        assert!(
            bytes.starts_with(&seq![SetMode(Mode::SYNCHRONIZED_OUTPUT), "\r\n"]),
            "{text:?}"
        );
        assert!(bytes.len() < 80, "{} bytes: {text:?}", bytes.len());
    }
}

#[cfg(all(uncurses_bench, test, unix))]
mod bench {
    //! Fixed-PTY performance probe for backend frame, cursor, and size
    //! paths. Run the ignored `backend_performance_probe` test under an 80x24 PTY:
    //!
    //! ```sh
    //! RUSTFLAGS="--cfg uncurses_bench" cargo test -p uncurses-ratatui --release --lib --locked -- --ignored --nocapture backend_performance_probe
    //! ```

    use std::fs::File;
    use std::io::{self, Write};
    use std::os::fd::{AsFd, BorrowedFd};
    use std::sync::OnceLock;
    use std::time::Instant;

    use ratatui::backend::Backend;
    use ratatui::buffer::Cell as RtCell;
    use ratatui::layout::Position;
    use uncurses::terminal::{EnvList, Terminal};

    use super::UncursesBackend;

    static TTY: OnceLock<File> = OnceLock::new();

    #[derive(Clone, Copy)]
    struct OutputSink(&'static File);

    impl Write for OutputSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl AsFd for OutputSink {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.0.as_fd()
        }
    }

    type TestBackend = UncursesBackend<&'static File, OutputSink>;

    fn create_backend() -> TestBackend {
        let tty = TTY.get_or_init(|| File::open("/dev/tty").expect("open benchmark PTY"));
        let terminal = Terminal::new(tty, OutputSink(tty), EnvList::new());
        UncursesBackend::new(terminal).expect("initialize benchmark backend")
    }

    fn cells(backend: &TestBackend, symbol: &str) -> Vec<RtCell> {
        let size = backend.size().unwrap();
        let mut cells = vec![RtCell::default(); usize::from(size.width) * usize::from(size.height)];
        for cell in &mut cells {
            cell.set_symbol(symbol);
        }
        cells
    }

    fn draw_frame(backend: &mut TestBackend, cells: &[RtCell]) {
        std::hint::black_box(backend.size().unwrap());
        let width = backend.size().unwrap().width;
        let content = cells.iter().enumerate().map(|(i, cell)| {
            (
                (i % usize::from(width)) as u16,
                (i / usize::from(width)) as u16,
                cell,
            )
        });
        backend.draw(content).unwrap();
        Backend::flush(backend).unwrap();
    }

    fn measure(name: &str, iterations: u32, mut operation: impl FnMut()) {
        const SAMPLES: usize = 101;
        let mut samples = Vec::with_capacity(SAMPLES);
        for _ in 0..SAMPLES {
            let start = Instant::now();
            for _ in 0..iterations {
                operation();
            }
            samples.push(start.elapsed() / iterations);
        }
        samples.sort_unstable();
        println!("{name}: p50={:?}, p90={:?}", samples[50], samples[90]);
    }

    #[test]
    #[ignore = "requires a fixed pseudo-terminal"]
    fn backend_performance_probe() {
        let mut backend = create_backend();
        let first = cells(&backend, "a");
        let second = cells(&backend, "b");
        draw_frame(&mut backend, &first);
        let mut draw_first = false;
        measure("full_frame_changes", 10, || {
            draw_frame(&mut backend, if draw_first { &first } else { &second });
            draw_first = !draw_first;
        });

        let mut backend = create_backend();
        let first = RtCell::default();
        let mut second = RtCell::default();
        second.set_symbol("x");
        let size = backend.size().unwrap();
        let pos = Position::new(size.width / 2, size.height / 2);
        let initial = cells(&backend, " ");
        draw_frame(&mut backend, &initial);
        let mut draw_first = false;
        measure("one_cell_changes", 100, || {
            std::hint::black_box(backend.size().unwrap());
            let cell = if draw_first { &first } else { &second };
            backend.draw(std::iter::once((pos.x, pos.y, cell))).unwrap();
            Backend::flush(&mut backend).unwrap();
            draw_first = !draw_first;
        });

        let mut backend = create_backend();
        measure("empty_frame", 100, || {
            std::hint::black_box(backend.size().unwrap());
            backend.draw(std::iter::empty()).unwrap();
            Backend::flush(&mut backend).unwrap();
        });

        let mut backend = create_backend();
        backend.show_cursor().unwrap();
        measure("repeated_cursor_visibility", 100, || {
            backend.show_cursor().unwrap();
        });
    }
}
