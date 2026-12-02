//! [`Probe`]: the capability queries a batch sends and the modes its
//! replies may enable.

use std::io::{self, Write};

use super::{Capabilities, Program};
use crate::ansi::mode::Mode;
use crate::color::Profile;
use crate::event::Input;
use crate::layout::Position;

/// The capability queries to send, and the modes to adopt from the replies.
///
/// [`query_capabilities`](Self::query_capabilities) sends the batch and returns a
/// [`Capabilities`] record. Your read loop fills it with
/// [`Capabilities::record`]. Then pass the same probe and the record to
/// [`Program::apply_capabilities`].
///
/// The probe is only read. Keep it for as long as you apply records.
#[derive(Debug, Clone)]
pub struct Probe {
    /// Measure East Asian Ambiguous width.
    ///
    /// Defaults to `true`. The probe writes U+2026 at the start of the current
    /// row, requests the cursor position, then erases the first two cells.
    /// Query on a blank row before drawing, or set this to `false` to
    /// preserve existing row content. The cursor stays at column zero.
    pub eaw_width: bool,
    /// Request the state of these ANSI and DEC modes.
    ///
    /// The default list contains:
    ///
    /// - [`Mode::SYNCHRONIZED_OUTPUT`]
    /// - [`Mode::UNICODE_CORE`]
    /// - [`Mode::IN_BAND_RESIZE`]
    ///
    /// Requests follow the supplied order, including duplicates. Apple
    /// Terminal skips these requests.
    ///
    /// Add [`Mode::BACKARROW_KEY`] to query Backarrow mode (DECBKM).
    /// [`Program::apply_capabilities`] applies a recorded Backarrow reply
    /// independently of this list, including a reply to [`Program::request_mode`].
    ///
    /// Add [`Mode::SIXEL_DISPLAY`] and [`Mode::SIXEL_CURSOR_RIGHT`] to query
    /// the Sixel modes. The record keeps their replies, and
    /// [`Program::apply_capabilities`] leaves the modes unchanged. Set or
    /// reset them with [`Mode::set`] and [`Mode::reset`] on the screen.
    pub modes: Vec<Mode>,
    /// Query the active Kitty keyboard enhancements. Defaults to `true`.
    ///
    /// A reply records the active flags; it does not enable enhancements.
    pub kitty_keyboard: bool,
    /// Include the default foreground color. Defaults to `false`.
    pub foreground_color: bool,
    /// Include the default background color. Defaults to `false`.
    pub background_color: bool,
    /// Include the cursor color. Defaults to `false`.
    pub cursor_color: bool,
    /// Include these palette indices.
    ///
    /// Defaults to an empty list. Queries follow the supplied order.
    pub palette_colors: Vec<u8>,
    /// Include OSC 7501 support.
    ///
    /// Defaults to `false`. [`Capabilities::record`] records support replies
    /// regardless of this field.
    pub program_status: bool,
    /// Include Kitty drag-and-drop support (OSC 72). Defaults to `false`.
    ///
    /// [`Capabilities::record`] records support replies independently of
    /// this field.
    pub drag_drop: bool,
    /// Include Glyph Protocol support detection (APC `25a1;s`). Defaults to
    /// `false`.
    ///
    /// Apple Terminal skips this query. [`Capabilities::record`] records
    /// support replies independently of this field.
    pub glyph_protocol: bool,
    /// Enable grapheme-cluster mode (DEC mode 2027) when a record reports it
    /// as available, so the terminal and the [`Screen`] measure text the same
    /// way. Defaults to `true`.
    ///
    /// Set to `false` to keep per-code-point measurement, or call
    /// [`Program::enable_grapheme_clusters`] to opt in without a report.
    ///
    /// [`Screen`]: crate::screen::Screen
    pub grapheme_clusters: bool,
    /// Enable in-band resize notifications (DEC mode 2048) when a record
    /// reports them as available, so resizes arrive on the event stream with
    /// pixel dimensions instead of through `SIGWINCH`. Defaults to `true`.
    ///
    /// Set to `false` to stay on the signal path, or call
    /// [`Program::enable_in_band_resize`] to opt in without a report.
    pub in_band_resize: bool,
    /// Wrap each frame in synchronized-output markers (DEC mode 2026) when a
    /// record reports them as available, so a frame is presented in one piece
    /// instead of tearing. Defaults to `true`.
    ///
    /// Adoption emits nothing of its own: it tells the [`Screen`] to start
    /// bracketing frames. Set to `false` to keep frames unwrapped.
    /// The first supporting record passed to `apply_capabilities` settles
    /// this preference for the session, including an opt-out.
    /// [`Screen::set_synchronized_output`] drives the same property directly,
    /// but the program cannot see a choice made there, so a later apply can
    /// override it. Use this field when the decision has to hold.
    ///
    /// [`Screen`]: crate::screen::Screen
    /// [`Screen::set_synchronized_output`]: crate::screen::Screen::set_synchronized_output
    pub synchronized_output: bool,
}

impl Default for Probe {
    fn default() -> Self {
        Self {
            eaw_width: true,
            modes: vec![
                Mode::SYNCHRONIZED_OUTPUT,
                Mode::UNICODE_CORE,
                Mode::IN_BAND_RESIZE,
            ],
            kitty_keyboard: true,
            grapheme_clusters: true,
            in_band_resize: true,
            synchronized_output: true,
            ..Self::new()
        }
    }
}

impl Probe {
    /// Create a probe with every optional query and adoption flag disabled.
    ///
    /// The mode and palette lists are empty. The query still sends Primary DA
    /// and, except on Apple Terminal, XTVERSION, modifyOtherKeys, and
    /// conditional XTGETTCAP. [`Default`] selects the standard queries and
    /// adoption flags.
    pub const fn new() -> Self {
        Self {
            eaw_width: false,
            modes: Vec::new(),
            kitty_keyboard: false,
            foreground_color: false,
            background_color: false,
            cursor_color: false,
            palette_colors: Vec::new(),
            program_status: false,
            drag_drop: false,
            glyph_protocol: false,
            grapheme_clusters: false,
            in_band_resize: false,
            synchronized_output: false,
        }
    }

    /// Send the capability queries, flush, and return a record for their
    /// replies. The record includes the mode queries sent by this probe.
    ///
    /// A [`Program`] never queries the terminal on its own. This writes the
    /// selected width, Kitty keyboard, and mode queries, then XTVERSION,
    /// xterm modifyOtherKeys, and, when the environment did not already imply
    /// true color, XTGETTCAP `RGB`/`Tc`. It writes the selected color,
    /// program-status, drag-and-drop, and Glyph Protocol queries next, then
    /// `extra`, then a Primary DA request.
    ///
    /// `extra` is written verbatim, so it can carry any additional query
    /// escapes you want answered under the same Primary DA terminator. Pass
    /// `&[]` for none. Keep APC queries out of `extra` on Apple Terminal,
    /// which mishandles them.
    ///
    /// The width probe emits `CR`, writes U+2026, requests CPR, then emits
    /// `CR` and `ECH 2`. It erases the first two cells of the current row
    /// and leaves the cursor at column zero. Use a blank row before drawing,
    /// or set [`eaw_width`](Self::eaw_width) to `false` to preserve it.
    /// Terminals narrower than three columns skip the probe to avoid wrapping.
    /// A width of one or two columns fills [`Capabilities::eaw_width`].
    /// On the first row, the width reply also spells modified F3, so a F3
    /// [`KeyPress`](crate::event::Event::KeyPress) arrives just before the
    /// report. [`Capabilities::record`] keeps the report. Ignore modified F3
    /// until `record` returns `true`. Put no Primary DA request in `extra`,
    /// because its reply ends the batch early.
    ///
    /// The DECRQM, XTVERSION, XTGETTCAP, and APC queries are skipped on
    /// Apple's `Terminal.app`, which mishandles them. Nothing is recorded in their
    /// place: the record holds only what the terminal actually said.
    /// [`Profile::detect_from`](crate::color::Profile::detect_from) uses the
    /// environment to detect color support.
    ///
    /// # Reading the replies is yours
    ///
    /// This method only *writes*. The replies arrive as ordinary events in
    /// your read loop, sync or async, mixed with keys and other input. Pass
    /// each event to [`Capabilities::record`], and handle it as usual. Primary
    /// DA is sent last, so `record` returns `true` when every reply in the
    /// batch has arrived. Then call
    /// [`Program::apply_capabilities`] with this probe to act on the result.
    ///
    /// Cursor and Primary DA replies carry no request ID. The record takes
    /// the first cursor report as the width probe and the first Primary DA
    /// reply as the end of the batch. So read all replies to earlier cursor
    /// and Primary DA requests before you call this method, and send no
    /// other such request until the batch is complete. A timeout does not
    /// cancel a request: its reply can still arrive later.
    ///
    /// If you never read that far, the unread replies are still sitting in the
    /// input buffer when you restore the terminal, and the shell will see them
    /// as typed input. A terminal that answers nothing never sends the Primary
    /// DA reply either, so bound the wait yourself.
    ///
    /// ```no_run
    /// # use uncurses::program::{Probe, Program};
    /// # use std::time::{Duration, Instant};
    /// # fn main() -> std::io::Result<()> {
    /// let mut program = Program::stdio()?;
    /// program.init()?;
    /// let probe = Probe {
    ///     in_band_resize: false,
    ///     ..Probe::default()
    /// };
    /// let mut caps = probe.query_capabilities(&mut program, &[])?;
    ///
    /// let deadline = Instant::now() + Duration::from_millis(300);
    /// 'wait: while let Some(timeout) = deadline.checked_duration_since(Instant::now()) {
    ///     if !program.poll_event(Some(timeout))? {
    ///         break;
    ///     }
    ///     while let Some(event) = program.try_read_event()? {
    ///         if caps.record(&event) {
    ///             break 'wait;
    ///         }
    ///         // Handle other events here.
    ///     }
    /// }
    /// program.apply_capabilities(&probe, &caps)?;
    /// # program.finish()
    /// # }
    /// ```
    pub fn query_capabilities<I, O>(
        &self,
        program: &mut Program<I, O>,
        extra: &[u8],
    ) -> io::Result<Capabilities>
    where
        I: Input,
        O: Write,
    {
        use crate::ansi::color;
        use crate::ansi::ctrl::{REQUEST_PRIMARY_DA, REQUEST_XTVERSION};
        use crate::ansi::kitty::REQUEST_KITTY_KEYBOARD;
        use crate::ansi::termcap::write_xtgettcap;

        // The env-derived profile is already applied by init_with; read it
        // back to decide whether there is headroom to upgrade via XTGETTCAP.
        let profile = program.screen.color_profile();

        // The managed area always spans the terminal width.
        let eaw_probe = self.eaw_width && program.screen.size().width >= 3;
        if eaw_probe {
            program
                .screen
                .write_all(b"\r\xe2\x80\xa6\x1b[6n\r\x1b[2X")?;
            if let Some(position) = program.screen.tracked_cursor() {
                program
                    .screen
                    .set_tracked_cursor(Position::new(0, position.y));
            }
            program.screen.invalidate();
        }

        // Always-safe queries.
        if self.kitty_keyboard {
            program.screen.write_all(REQUEST_KITTY_KEYBOARD)?;
        }

        let apple_terminal = program.is_apple_terminal();
        let query_modes = !apple_terminal;
        if query_modes {
            for mode in &self.modes {
                mode.request(&mut program.screen)?;
            }
            program.screen.write_all(REQUEST_XTVERSION)?;
            program
                .screen
                .write_all(crate::ansi::xterm::QUERY_MODIFY_OTHER_KEYS)?;
            if profile < Profile::TrueColor {
                // One key per query: some terminals only answer the first
                // capability when several are batched in a single request.
                write_xtgettcap(&mut program.screen, &["RGB"])?;
                write_xtgettcap(&mut program.screen, &["Tc"])?;
            }
        }

        if self.foreground_color {
            program.screen.write_all(color::REQUEST_FOREGROUND_COLOR)?;
        }
        if self.background_color {
            program.screen.write_all(color::REQUEST_BACKGROUND_COLOR)?;
        }
        if self.cursor_color {
            program.screen.write_all(color::REQUEST_CURSOR_COLOR)?;
        }
        for &index in &self.palette_colors {
            color::write_request_palette_color(&mut program.screen, index)?;
        }
        if self.program_status {
            program
                .screen
                .write_all(crate::ansi::program_status::REQUEST_PROGRAM_STATUS)?;
        }
        if self.drag_drop {
            program
                .screen
                .write_all(crate::ansi::drag_drop::REQUEST_DRAG_DROP)?;
        }

        // Apple Terminal mishandles APC strings.
        if self.glyph_protocol && !apple_terminal {
            program
                .screen
                .write_all(crate::ansi::glyph::REQUEST_GLYPH_SUPPORT)?;
        }

        program.screen.write_all(extra)?;
        program.screen.write_all(REQUEST_PRIMARY_DA)?;
        program.screen.flush()?;
        Ok(Capabilities {
            batch_pending: true,
            eaw_probe,
            queried_modes: if query_modes {
                self.modes.clone()
            } else {
                Vec::new()
            },
            ..Capabilities::default()
        })
    }
}
