//! Explicit capability queries written through any output writer.

use std::io::{self, Write};

use super::Capabilities;
use crate::ansi::mode::Mode;
use crate::color::Profile;
use crate::terminal::Env;

/// Select the terminal queries to write.
///
/// [`new`](Self::new) captures environment restrictions and selects session
/// modes, keyboard protocols, terminal identity, and truecolor support.
/// Cursor measurements and color-value queries remain opt-in.
///
/// [`query_capabilities`](Self::query_capabilities) returns an application-owned
/// record. Pass matching events to [`Capabilities::record`], then call
/// [`Program::apply_defaults`](super::Program::apply_defaults) to apply the
/// core results according to [`ProgramOptions`](super::ProgramOptions).
#[derive(Debug, Clone)]
pub struct Probe {
    /// Measure East Asian Ambiguous width with one cursor position request.
    ///
    /// This writes U+2026 at column zero, requests the cursor position, then
    /// erases two cells. Select it on a blank row with at least three columns.
    /// The cursor finishes at column zero. The caller updates its screen's
    /// tracked cursor and invalidates the erased content before rendering.
    pub eaw_width: bool,
    /// Request these ANSI and DEC modes in list order, including duplicates.
    ///
    /// Apple Terminal skips these requests. A record keeps every mode reply.
    /// [`Program::apply_defaults`](super::Program::apply_defaults) applies
    /// supported defaults according to the program options.
    pub modes: Vec<Mode>,
    /// Query the active Kitty keyboard enhancements.
    pub kitty_keyboard: bool,
    /// Request the terminal name and version with XTVERSION.
    ///
    /// Apple Terminal skips this request.
    pub terminal_name: bool,
    /// Query the active xterm modifyOtherKeys mode.
    ///
    /// Apple Terminal skips this request.
    pub modify_other_keys: bool,
    /// Select XTGETTCAP requests.
    ///
    /// `None` automatically requests `RGB` and `Tc` when the captured
    /// environment does not establish truecolor support.
    /// `Some(names)` requests exactly those names in list order, including
    /// duplicates. An empty list skips all termcap requests.
    /// Explicit names are requested even when detection reports truecolor.
    /// Apple Terminal skips these requests.
    pub termcap: Option<Vec<String>>,
    /// Query the terminal's default foreground color.
    pub foreground_color: bool,
    /// Query the terminal's default background color.
    pub background_color: bool,
    /// Query the cursor color.
    pub cursor_color: bool,
    /// Query these palette entries in list order, including duplicates.
    pub palette_colors: Vec<u8>,
    /// Query the accepted OSC 7501 program states and kinds.
    pub program_status: bool,
    apple_terminal: bool,
    env_truecolor: bool,
}

impl Probe {
    /// Select common session queries using the supplied environment.
    ///
    /// Selects synchronized output, Unicode core, in-band resize, Kitty
    /// keyboard, terminal name, and modifyOtherKeys. Selects `RGB`/`Tc` termcap
    /// queries when [`Profile::detect_from`] with `is_tty = true` reports a
    /// profile below truecolor. Program color overrides do not affect selection.
    /// Set flags to `false`, clear mode lists, or set `termcap` to `Some(vec![])`
    /// to omit selected queries.
    /// Cursor measurements and color-value queries start disabled.
    ///
    /// The probe owns the relevant values read from `env`. The caller can
    /// release the environment borrow before it borrows an output writer.
    /// Create another probe to use a changed environment.
    pub fn new(env: &dyn Env) -> Self {
        Self {
            eaw_width: false,
            modes: vec![
                Mode::SYNCHRONIZED_OUTPUT,
                Mode::UNICODE_CORE,
                Mode::IN_BAND_RESIZE,
            ],
            kitty_keyboard: true,
            terminal_name: true,
            modify_other_keys: true,
            termcap: None,
            foreground_color: false,
            background_color: false,
            cursor_color: false,
            palette_colors: Vec::new(),
            program_status: false,
            apple_terminal: env.get("TERM_PROGRAM").as_deref() == Some("Apple_Terminal"),
            env_truecolor: Profile::detect_from(env, true) == Profile::TrueColor,
        }
    }

    /// Write selected queries and return a record initialized for their replies.
    ///
    /// The order is ambiguous width, Kitty keyboard, modes, terminal name,
    /// modifyOtherKeys, XTGETTCAP, foreground, background, cursor color,
    /// palette entries, and program status. Apple Terminal skips mode,
    /// terminal-name, modifyOtherKeys, and XTGETTCAP requests.
    ///
    /// Set `terminator` on the last probe in a batch to append Primary DA.
    /// The caller flushes the writer once after all probes have written.
    /// Errors propagate from the writer; an error can follow a partial write.
    /// The probe's configuration stays unchanged.
    ///
    /// Read replies through the application's input loop with a deadline.
    /// Route cursor reports to their records in request order. The selected
    /// width query takes the first cursor report routed to this record.
    /// On DA1, pass the event to every record before ending initial collection.
    /// Identified replies can update a record after that point.
    ///
    /// Cursor reports and DA1 carry no request ID. Finish earlier requests
    /// before this batch and keep unrelated cursor requests out of it.
    /// A timeout leaves outstanding requests active. Multiplexer forwarding
    /// can also deliver an extension reply after DA1.
    ///
    /// On row one, a standard cursor reply can also decode as modified F3.
    /// See [`Event::CursorPosition`](crate::event::Event::CursorPosition) for
    /// the input ambiguity and application handling.
    ///
    /// ```no_run
    /// # use std::io::{self, Write};
    /// # use uncurses::program::{Probe, Program};
    /// # fn main() -> io::Result<()> {
    /// let mut program = Program::stdio()?;
    /// let mut probe = Probe::new(program.env());
    /// probe.background_color = true;
    /// let mut caps = probe.query_capabilities(program.screen_mut(), true)?;
    /// program.screen_mut().flush()?;
    /// # let _ = &mut caps;
    /// # Ok(())
    /// # }
    /// ```
    pub fn query_capabilities<W: Write>(
        &self,
        writer: &mut W,
        terminator: bool,
    ) -> io::Result<Capabilities> {
        use crate::ansi::color;
        use crate::ansi::ctrl::{REQUEST_PRIMARY_DA, REQUEST_XTVERSION};
        use crate::ansi::kitty::REQUEST_KITTY_KEYBOARD;
        use crate::ansi::termcap::write_xtgettcap;

        if self.eaw_width {
            writer.write_all(b"\r\xe2\x80\xa6\x1b[6n\r\x1b[2X")?;
        }
        if self.kitty_keyboard {
            writer.write_all(REQUEST_KITTY_KEYBOARD)?;
        }
        if !self.apple_terminal {
            for mode in &self.modes {
                mode.request(writer)?;
            }
            if self.terminal_name {
                writer.write_all(REQUEST_XTVERSION)?;
            }
            if self.modify_other_keys {
                writer.write_all(crate::ansi::xterm::QUERY_MODIFY_OTHER_KEYS)?;
            }
            if let Some(names) = &self.termcap {
                for name in names {
                    write_xtgettcap(writer, &[name.as_str()])?;
                }
            } else if !self.env_truecolor {
                for name in ["RGB", "Tc"] {
                    write_xtgettcap(writer, &[name])?;
                }
            }
        }
        if self.foreground_color {
            writer.write_all(color::REQUEST_FOREGROUND_COLOR)?;
        }
        if self.background_color {
            writer.write_all(color::REQUEST_BACKGROUND_COLOR)?;
        }
        if self.cursor_color {
            writer.write_all(color::REQUEST_CURSOR_COLOR)?;
        }
        for &index in &self.palette_colors {
            color::write_request_palette_color(writer, index)?;
        }
        if self.program_status {
            writer.write_all(crate::ansi::program_status::REQUEST_PROGRAM_STATUS)?;
        }
        if terminator {
            writer.write_all(REQUEST_PRIMARY_DA)?;
        }
        Ok(Capabilities {
            eaw_probe: self.eaw_width,
            queried_modes: if self.apple_terminal {
                Vec::new()
            } else {
                self.modes.clone()
            },
            ..Capabilities::default()
        })
    }
}
