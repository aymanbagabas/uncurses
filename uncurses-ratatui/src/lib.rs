//! Backend integration between the widget library and
//! [`uncurses::program::Program`].
//!
//! ## What this backend is
//!
//! [`UncursesBackend`] implements [`ratatui::backend::Backend`] by wrapping a
//! single [`Program`](uncurses::program::Program). The program owns the
//! terminal handle and the input source, and the [`Screen`](uncurses::screen::Screen)
//! inside it owns the diffing renderer. The backend's job is to adapt
//! frame drawing, cursor operations, clearing, size queries, and event access
//! to that one program.
//!
//! ## Rendering path
//!
//! A frame is rendered into the widget library's buffer first. During
//! [`Backend::draw`](ratatui::backend::Backend::draw), every visible buffer
//! cell is converted into an uncurses cell and staged into the screen's
//! buffer; no I/O happens yet.
//! [`Backend::flush`](ratatui::backend::Backend::flush) then calls
//! [`Screen::render`](uncurses::screen::Screen::render), which diffs the
//! staged frame and writes the minimal escape bytes.
//!
//! ```text
//! ┌──────────────────────┐
//! │ widgets render Frame │
//! └──────────┬───────────┘
//!            │ ratatui::buffer::Cell values
//!            ▼
//! ┌──────────────────────┐
//! │   UncursesBackend    │
//! │ draw: Cell → Cell    │
//! └──────────┬───────────┘
//!            │ set_cell (stage only)
//!            ▼
//! ┌──────────────────────┐
//! │        Screen        │
//! │   renderer diff bytes │
//! └──────────┬───────────┘
//!            │ flush → Screen::render
//!            ▼
//!        terminal
//! ```
//!
//! ## Setup and restore helpers
//!
//! Use [`try_init`] / [`init`] for the standard fullscreen session over
//! process stdio. Use [`try_init_with_options`] / [`init_with_options`] when
//! you need explicit [`ratatui::TerminalOptions`] or [`ProgramOptions`]. Pair
//! those helpers with [`try_restore`] or [`restore`] on exit.
//!
//! The helpers enter raw mode, apply screen options, hide the cursor, and set
//! up the requested viewport. They enter the alternate screen for fullscreen
//! and fixed viewports; inline viewports stay on the main screen so scrollback
//! around the application is preserved.
//!
//! ```rust,ignore
//! use ratatui::widgets::Paragraph;
//!
//! fn main() -> std::io::Result<()> {
//!     let mut terminal = uncurses_ratatui::try_init()?;
//!     terminal.draw(|frame| {
//!         frame.render_widget(Paragraph::new("drawn through uncurses"), frame.area());
//!     })?;
//!     uncurses_ratatui::try_restore(&mut terminal)
//! }
//! ```
//!
//! ## Viewports
//!
//! [`ratatui::Viewport::Fullscreen`] and [`ratatui::Viewport::Fixed`] are
//! rendered on the alternate screen by the setup helpers. For
//! [`ratatui::Viewport::Inline`], the backend keeps an inline origin in the
//! main screen, resizes the screen buffer to the inline height, and translates
//! absolute frame rows into that buffer before staging cells.
//!
//! ## Reading input through the backend
//!
//! The backend owns the same input source as the wrapped program. Synchronous
//! event loops can call [`UncursesBackend::poll_event`],
//! [`UncursesBackend::try_read_event`], or [`UncursesBackend::read_event`] on
//! `terminal.backend_mut()`.
//!
//! With the `async` feature, use [`UncursesBackend::event_stream`] when an
//! asynchronous loop is more convenient. It yields the same events.
//!
//! For discovery, create [`Probe::new`](Probe::new) from the program's
//! environment and select each query. Write probes through the program's
//! screen, then flush once. Route identified replies to each record.
//! The application owns the deadline and detects the final DA1 reply.
//! Apply the core record with [`Program::apply_defaults`](uncurses::program::Program::apply_defaults).
//! Use queries without cursor measurements before a bounded startup wait:
//! Ratatui also requests cursor reports during inline setup and resized draws.
//!
//! ## Manual setup
//!
//! The constructors are inert: they do not enter raw mode, choose a viewport,
//! enter the alternate screen, or hide the cursor. Use them when you need a
//! prebuilt [`Program`](uncurses::program::Program), a controlling terminal
//! instead of stdio, or custom setup ordering.
//!
//! ```rust,ignore
//! use uncurses_ratatui::{ProgramOptions, UncursesBackend};
//!
//! fn main() -> std::io::Result<()> {
//!     let mut backend = UncursesBackend::stdio()?;
//!     backend.init_with(ProgramOptions::default())?;
//!     // Build ratatui::Terminal with `backend`, then restore the backend
//!     // when the session ends.
//!     Ok(())
//! }
//! ```

#[cfg(all(uncurses_bench, test, unix))]
mod bench;

mod backend;
mod convert;
mod init;

pub use backend::{Output, UncursesBackend};
pub use convert::{to_uncurses_color, to_uncurses_style};
pub use init::{
    DefaultTerminal, init, init_with_options, restore, try_init, try_init_with_options, try_restore,
};
#[doc(no_inline)]
pub use uncurses::program::{MouseTracking, Probe, ProgramOptions};
