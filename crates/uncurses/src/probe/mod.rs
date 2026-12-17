//! Explicit capability queries and the record of terminal replies.
//!
//! A [`Probe`] writes selected queries through any output writer. It returns
//! a [`Capabilities`] record for the replies, which the application fills
//! from its own input loop.

#[cfg(test)]
pub(crate) mod tests;

use std::collections::BTreeMap;
use std::io::{self, Write};

use crate::ansi::kitty::KittyKeyboardFlags;
use crate::ansi::mode::{Mode, ModeSetting};
use crate::color::{Color, Profile};
use crate::event::{ColorScheme, Event, ModifyOtherKeysMode, ProgramStatusCapabilities};
use crate::terminal::{Env, is_apple_terminal};

/// Whether a probe ends its query batch.
///
/// Terminals answer queries in order, and nearly all of them answer Primary
/// Device Attributes (DA1). A DA1 request at the end of a batch therefore
/// marks the point where the earlier replies have arrived.
///
/// A custom probe can accept this type and call [`write`](Self::write) after
/// its own queries.
///
/// # Examples
///
/// ```
/// use uncurses::probe::Terminator;
///
/// # fn main() -> std::io::Result<()> {
/// let mut bytes = Vec::new();
/// Terminator::Omit.write(&mut bytes)?;
/// assert!(bytes.is_empty());
/// Terminator::PrimaryDa.write(&mut bytes)?;
/// assert_eq!(bytes, b"\x1b[c");
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Terminator {
    /// Leave the batch open, for another probe to continue.
    Omit,
    /// Request Primary Device Attributes. The reply arrives as
    /// [`Event::PrimaryDeviceAttributes`].
    PrimaryDa,
}

impl Terminator {
    /// Write the request that this terminator selects, without a flush.
    ///
    /// # Errors
    ///
    /// Propagates errors from the writer.
    pub fn write<W: Write>(self, writer: &mut W) -> io::Result<()> {
        match self {
            Self::Omit => Ok(()),
            Self::PrimaryDa => writer.write_all(crate::ansi::ctrl::REQUEST_PRIMARY_DA),
        }
    }
}

/// Select the terminal queries to write.
///
/// [`new`](Self::new) captures environment restrictions and selects session
/// modes, keyboard protocols, terminal identity, and truecolor support.
/// Cursor measurements and color-value queries remain opt-in.
///
/// [`query_capabilities`](Self::query_capabilities) returns an application-owned
/// record. Pass matching events to [`Capabilities::record`], then call
/// [`Program::apply_defaults`](crate::program::Program::apply_defaults) to apply the
/// core results according to [`ProgramOptions`](crate::program::ProgramOptions).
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
    /// [`Program::apply_defaults`](crate::program::Program::apply_defaults) applies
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
    /// Each OSC 4 sequence requests up to eight entries.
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
            apple_terminal: is_apple_terminal(env),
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
    /// Pass [`Terminator::PrimaryDa`] to the last probe in a batch,
    /// and [`Terminator::Omit`] to the probes before it.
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
    /// [`Program::query_capabilities`](crate::program::Program::query_capabilities)
    /// also flushes the batch and waits for the replies.
    ///
    /// On row one, a standard cursor reply can also decode as modified F3.
    /// See [`Event::CursorPosition`] for
    /// the input ambiguity and application handling.
    ///
    /// ```no_run
    /// # use std::io::{self, Write};
    /// # use uncurses::program::Program;
    /// use uncurses::probe::{Probe, Terminator};
    ///
    /// # fn main() -> io::Result<()> {
    /// let mut program = Program::stdio()?;
    /// let mut probe = Probe::new(program.env());
    /// probe.background_color = true;
    /// let mut caps = probe.query_capabilities(program.screen_mut(), Terminator::PrimaryDa)?;
    /// program.screen_mut().flush()?;
    /// # let _ = &mut caps;
    /// # Ok(())
    /// # }
    /// ```
    pub fn query_capabilities<W: Write>(
        &self,
        writer: &mut W,
        terminator: Terminator,
    ) -> io::Result<Capabilities> {
        use crate::ansi::color;
        use crate::ansi::ctrl::REQUEST_XTVERSION;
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
        color::write_request_palette_colors(writer, &self.palette_colors)?;
        if self.program_status {
            writer.write_all(crate::ansi::program_status::REQUEST_PROGRAM_STATUS)?;
        }
        terminator.write(writer)?;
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

/// What the terminal told us about itself.
///
/// This holds the replies themselves, not a summary of them: the
/// [`ModeSetting`] reported for every mode that was asked about, the raw
/// device-attribute lists, the reported colors, and so on. A reply that says
/// "I do not recognize that" is recorded too, so `None` from an accessor
/// generally means the terminal never answered, which is different from
/// answering no. [`termcap`](Self::termcap) is the exception, folding both
/// into `None`; use [`termcap_reports`](Self::termcap_reports) to separate
/// them.
///
/// Capability values are what the terminal reported, not what the facade
/// told it. The two are easy to confuse where both exist: a
/// [`background_color`](Self::background_color) recorded here stays the
/// terminal's own default even after
/// [`set_background_color`](crate::program::Program::set_background_color) overrides
/// it.
///
/// Capability values come from replies, so questions the environment can
/// also answer are deliberately absent. Direct-color support is the example:
/// `COLORTERM` and `TERM` establish it as readily as an XTGETTCAP reply does.
/// The answer is [`Screen::color_profile`](crate::screen::Screen::color_profile),
/// which folds in both, and what remains here is the reply itself via
/// [`supports_termcap`](Self::supports_termcap).
///
/// The application owns this record.
/// [`Probe::query_capabilities`](Probe::query_capabilities) sends the
/// queries and returns a record for that batch. The record also keeps the
/// modes queried by the probe. Pass events from your own read loop, sync or
/// async, to [`record`](Self::record). The record keeps
/// each core reply about the terminal. The application detects the final
/// Primary DA event, then calls
/// [`apply_defaults`](crate::program::Program::apply_defaults) to act on the record.
///
/// The record accepts every reply that describes the terminal, whichever way
/// the question was put. An individual `request_*` method fills a single
/// entry, and a few reports arrive unprompted once their mode is on, such as
/// a color-scheme change under DEC mode 2031. A [`Default`] record has no
/// pending measurement, so it collects identified replies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// The batch's width probe report has not arrived yet.
    pub(crate) eaw_probe: bool,
    pub(crate) eaw_width: Option<u8>,
    pub(crate) queried_modes: Vec<Mode>,
    pub(crate) modes: BTreeMap<Mode, ModeSetting>,
    pub(crate) primary_device_attributes: Option<Vec<Option<u32>>>,
    pub(crate) secondary_device_attributes: Option<Vec<Option<u32>>>,
    pub(crate) tertiary_device_attributes: Option<String>,
    pub(crate) kitty_keyboard: Option<KittyKeyboardFlags>,
    pub(crate) modify_other_keys: Option<ModifyOtherKeysMode>,
    pub(crate) terminal_name: Option<String>,
    pub(crate) termcap: BTreeMap<String, Option<String>>,
    pub(crate) foreground_color: Option<Color>,
    pub(crate) background_color: Option<Color>,
    pub(crate) cursor_color: Option<Color>,
    pub(crate) palette: BTreeMap<u8, Color>,
    pub(crate) color_scheme: Option<ColorScheme>,
    pub(crate) program_status: Option<ProgramStatusCapabilities>,
}

impl Capabilities {
    /// Update the core results from `event`.
    ///
    /// The event is only read, so your loop still handles it as usual. Pass
    /// each relevant event once, in arrival order. The application owns the
    /// deadline and detects Primary DA. Pass Primary DA here before ending
    /// initial collection so it closes the pending width measurement.
    ///
    /// Cursor and Primary DA replies carry no request ID. The record takes
    /// the first cursor report routed here as the pending width measurement.
    /// The caller routes cursor reports according to its query order. See
    /// [`Probe::query_capabilities`](Probe::query_capabilities) for the
    /// request order that this needs.
    ///
    /// Keep calling this after the batch is complete to record late replies,
    /// mid-session `request_*` replies, and unprompted reports. A DECRPSS
    /// [`Event::SettingReport`] is not recorded: it does not say which
    /// setting it answers, so match it against your own DECRQSS request.
    pub fn record(&mut self, event: &Event) {
        self.record_reply(event);
    }

    /// Update the core results, and report whether `event` is a reply that
    /// the record keeps.
    pub(crate) fn record_reply(&mut self, event: &Event) -> bool {
        match *event {
            Event::ModeReport { mode, setting } => {
                // A "not recognized" report is a definite no, which is not
                // the same as silence, so it is recorded too.
                self.modes.insert(mode, setting);
            }
            Event::KittyKeyboardEnhancements(flags) => self.kitty_keyboard = Some(flags),
            // Any modifyOtherKeys report (`CSI > 4 ; n m`) answers the
            // query, so a reply means the terminal recognizes the feature.
            Event::ModifyOtherKeys(mode) => self.modify_other_keys = Some(mode),
            Event::PrimaryDeviceAttributes(ref attrs) => {
                // Stored unparsed: the attribute numbers are a terminal-author
                // extension point, so callers test the ones they care about.
                self.primary_device_attributes = Some(attrs.clone());
                // Close the measurement before later cursor requests arrive.
                self.eaw_probe = false;
            }
            Event::SecondaryDeviceAttributes(ref attrs) => {
                self.secondary_device_attributes = Some(attrs.clone());
            }
            Event::TertiaryDeviceAttributes(ref id) => {
                self.tertiary_device_attributes = Some(id.clone());
            }
            Event::TerminalName(ref report) => self.terminal_name = Some(report.clone()),
            Event::ProgramStatus(ref report) => self.program_status = Some(report.clone()),
            Event::ForegroundColor(color) => self.foreground_color = Some(color),
            Event::BackgroundColor(color) => self.background_color = Some(color),
            Event::CursorColor(color) => self.cursor_color = Some(color),
            Event::PaletteColor { index, color } => {
                self.palette.insert(index, color);
            }
            // Mode 2031 keeps sending these as the scheme changes, so the
            // record is the current scheme rather than a one-time answer.
            Event::ColorScheme(scheme) => self.color_scheme = Some(scheme),
            Event::CursorPosition { position, .. } if self.eaw_probe => {
                self.eaw_probe = false;
                // CPR coordinates are zero-based, so x is the measured
                // advance from the carriage return.
                if matches!(position.x, 1 | 2) {
                    self.eaw_width = Some(position.x as u8);
                }
            }
            Event::Termcap {
                recognized,
                ref entries,
            } => {
                // A failure reply echoes the requested names, so it is
                // recorded as an explicit "not supported" rather than
                // dropped.
                for (name, value) in entries {
                    self.termcap.insert(
                        name.clone(),
                        recognized.then(|| value.clone().unwrap_or_default()),
                    );
                }
            }
            _ => return false,
        }
        true
    }

    /// Measured East Asian Ambiguous width: one or two terminal columns.
    ///
    /// `None` means the probe has not returned a valid width.
    /// [`Probe::query_capabilities`](Probe::query_capabilities)
    /// measures U+2026 (HORIZONTAL ELLIPSIS) when selected.
    /// [`Program::apply_defaults`](crate::program::Program::apply_defaults)
    /// applies the result to [`Screen::set_ambiguous_wide`](crate::screen::Screen::set_ambiguous_wide).
    pub fn eaw_width(&self) -> Option<u8> {
        self.eaw_width
    }

    /// Modes queried by the probe that created this record, in request order.
    ///
    /// This list includes duplicates and contains only this probe's mode
    /// queries. Apple Terminal skips the
    /// probe's mode queries, so its list is empty. A default record has an
    /// empty list. Recording later replies does not change this list.
    pub fn queried_modes(&self) -> &[Mode] {
        &self.queried_modes
    }

    /// The [`ModeSetting`] the terminal reported for `mode`, or `None` if it
    /// never reported on that mode.
    ///
    /// Use this when the distinction matters: [`ModeSetting::Set`] means the
    /// mode is currently on, [`ModeSetting::PermanentlySet`] means it cannot
    /// be turned off, and [`ModeSetting::NotRecognized`] is a definite "no"
    /// rather than silence.
    pub fn mode(&self, mode: Mode) -> Option<ModeSetting> {
        self.modes.get(&mode).copied()
    }

    /// Whether the terminal reported `mode` as available, in any state.
    ///
    /// ```ignore
    /// use uncurses::ansi::mode::Mode;
    ///
    /// if caps.supports(Mode::MOUSE_SGR_PIXEL) {
    ///     // pixel-accurate mouse reporting is available
    /// }
    /// ```
    pub fn supports(&self, mode: Mode) -> bool {
        self.mode(mode).is_some_and(ModeSetting::is_available)
    }

    /// Every mode report recorded so far, keyed by mode.
    pub fn modes(&self) -> &BTreeMap<Mode, ModeSetting> {
        &self.modes
    }

    /// The raw Primary DA (`CSI c`) attribute list, or `None` if the terminal
    /// never answered. Entries are `None` where the terminal sent an empty
    /// parameter.
    ///
    /// The first parameter is the terminal's architectural service class, not
    /// a capability: `6` identifies a VT102 and `64` a VT420. Capability
    /// numbers live in the parameters after it in modern replies. VT100-style
    /// replies use different meanings for those parameters. Modern terminals
    /// may also report extensions with class `61`.
    ///
    /// The capability numbers are assigned by DEC and extended by terminal
    /// authors, so they are reported unparsed.
    pub fn primary_device_attributes(&self) -> Option<&[Option<u32>]> {
        self.primary_device_attributes.as_deref()
    }

    fn primary_da_has(&self, attribute: u32) -> bool {
        matches!(
            self.primary_device_attributes.as_deref(),
            Some([Some(61..), attributes @ ..]) if attributes.contains(&Some(attribute))
        )
    }

    /// Whether a Primary DA reply with class 61 or greater reports OSC 52 writes.
    ///
    /// This reports the clipboard extension for the system clipboard or an
    /// empty selector. It does not confirm clipboard reads. `false` means
    /// support is unconfirmed.
    pub fn clipboard_write(&self) -> bool {
        self.primary_da_has(52)
    }

    /// The raw Secondary DA (`CSI > c`) attribute list, or `None` if the
    /// terminal never answered. Conventionally terminal type, firmware
    /// version, and hardware option, but the meaning of each entry varies by
    /// terminal, so it is reported unparsed.
    pub fn secondary_device_attributes(&self) -> Option<&[Option<u32>]> {
        self.secondary_device_attributes.as_deref()
    }

    /// The Tertiary DA (`CSI = c`) terminal unit ID, or `None` if the
    /// terminal never answered.
    pub fn tertiary_device_attributes(&self) -> Option<&str> {
        self.tertiary_device_attributes.as_deref()
    }

    /// Accepted OSC 7501 states and kinds, or `None` before a reply.
    ///
    /// `None` means support remains unconfirmed. A reply confirms support
    /// even when both lists are empty. The decoder supplies fixed defaults
    /// for absent fields and preserves names from protocol extensions.
    ///
    /// Send a query with [`Program::request_program_status`](crate::program::Program::request_program_status).
    pub fn program_status(&self) -> Option<&ProgramStatusCapabilities> {
        self.program_status.as_ref()
    }

    /// The Kitty keyboard enhancements the terminal reported, or `None` if it
    /// never answered `CSI ? u`. An answer of
    /// [`empty`](KittyKeyboardFlags::empty) means the protocol is supported
    /// with no enhancements currently active.
    pub fn kitty_keyboard(&self) -> Option<KittyKeyboardFlags> {
        self.kitty_keyboard
    }

    /// The xterm modifyOtherKeys mode the terminal reported, or `None` if it
    /// never answered `CSI ? 4 m`.
    pub fn modify_other_keys(&self) -> Option<ModifyOtherKeysMode> {
        self.modify_other_keys
    }

    /// The terminal's self-reported name from XTVERSION (for example
    /// `"XTerm(380)"`), or `None` if it never answered.
    pub fn terminal_name(&self) -> Option<&str> {
        self.terminal_name.as_deref()
    }

    /// The value the terminal reported for the XTGETTCAP capability `name`,
    /// or `None` if it reported the capability as unsupported or was never
    /// asked. Boolean capabilities report an empty string, so use
    /// [`supports_termcap`](Self::supports_termcap) to test for presence.
    pub fn termcap(&self, name: &str) -> Option<&str> {
        self.termcap.get(name)?.as_deref()
    }

    /// Whether the terminal reported the XTGETTCAP capability `name` as
    /// supported. `false` both for a capability reported unsupported and for
    /// one never asked about; tell them apart with
    /// [`termcap_reports`](Self::termcap_reports).
    pub fn supports_termcap(&self, name: &str) -> bool {
        matches!(self.termcap.get(name), Some(Some(_)))
    }

    /// Every XTGETTCAP reply recorded so far, keyed by capability name. A
    /// value of `None` is the terminal reporting that capability as
    /// unsupported, which is different from the key being absent.
    pub fn termcap_reports(&self) -> &BTreeMap<String, Option<String>> {
        &self.termcap
    }

    /// The terminal's default foreground color (`OSC 10`), or `None` if it
    /// never answered.
    pub fn foreground_color(&self) -> Option<Color> {
        self.foreground_color
    }

    /// The terminal's default background color (`OSC 11`), or `None` if it
    /// never answered.
    pub fn background_color(&self) -> Option<Color> {
        self.background_color
    }

    /// The terminal's cursor color (`OSC 12`), or `None` if it never
    /// answered.
    pub fn cursor_color(&self) -> Option<Color> {
        self.cursor_color
    }

    /// The color the terminal reported for palette entry `index`
    /// (`OSC 4 ; index ; ?`), or `None` if it never answered for that entry.
    pub fn palette_color(&self, index: u8) -> Option<Color> {
        self.palette.get(&index).copied()
    }

    /// Every palette color reported so far, keyed by index.
    pub fn palette(&self) -> &BTreeMap<u8, Color> {
        &self.palette
    }

    /// Whether the terminal is in its dark or light scheme (DEC mode 2031),
    /// or `None` if it never reported one. Updated as the scheme changes
    /// while [`enable_color_scheme_updates`](crate::program::Program::enable_color_scheme_updates)
    /// is on. This is the terminal's own preference flag, which a terminal
    /// can report independently of the colors it uses; when it is absent,
    /// [`background_color`](Self::background_color) is the fallback.
    pub fn color_scheme(&self) -> Option<ColorScheme> {
        self.color_scheme
    }
}
