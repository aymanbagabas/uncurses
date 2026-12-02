//! Terminal/input mode state owned by the [`Program`] facade.
//!
//! Most fields record a mode the facade has *emitted*, so it can tear the
//! mode down on a shell handoff and re-apply it afterwards.
//! [`chosen`](State::chosen) is the exception: it records which modes the app
//! has decided for either way, so discovery can tell an explicit `disable_*`
//! apart from silence.
//!
//! Three of them — [`alt_screen`](State::alt_screen),
//! [`cursor_visible`](State::cursor_visible), and
//! [`grapheme_clusters`](State::grapheme_clusters) — are mirrored by a render
//! property on the [`Screen`](crate::screen::Screen) the facade draws with.
//! They are tracked separately on purpose: the screen's copy says how to draw
//! a frame, this one says what the terminal was told. Since
//! [`screen_mut`](super::Program::screen_mut) lets an app move the render
//! property on its own, inferring one from the other would make
//! [`reset`](super::Program::reset) emit modes that were never set (or skip
//! ones that were) and leave the terminal wedged after exit.
//!
//! [`Program`]: super::Program

use std::collections::{BTreeMap, BTreeSet};

use crate::ansi::cursor::CursorStyle;
use crate::ansi::kitty::KittyKeyboardFlags;
use crate::ansi::mode::{Mode, ModeSetting};
use crate::color::Color;
use crate::event::{
    ColorScheme, Event, GlyphReply, GlyphSupport, ModifyOtherKeysMode, ProgramStatusCapabilities,
};

use super::MouseTracking;
use super::ProgressState;

/// Session choices tracked by [`Program`](super::Program) for save and restore.
///
/// The values record requests staged through `Program`, including preferences
/// adopted after discovery. They describe the state restored after a shell
/// handoff, even while the program is paused. They do not confirm terminal
/// acceptance or successful output after an I/O error. Direct writes and
/// changes through `screen_mut` are outside this record.
///
/// [`Capabilities`] holds terminal replies separately. Startup configuration
/// stays in [`ProgramOptions`](super::ProgramOptions). Read the current choices
/// through [`Program::state`](super::Program::state), or clone them for an owned
/// snapshot. Neither operation sends queries or waits for replies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    /// Cursor style.
    pub(super) cursor_style: CursorStyle,
    /// Requested mouse tracking, or `None` when mouse tracking is disabled.
    pub(super) mouse: Option<MouseTracking>,
    /// Bracketed paste mode.
    pub(super) bracketed_paste: bool,
    /// Focus in/out reporting (DECSET 1004).
    pub(super) focus_events: bool,
    /// Color-scheme update notifications (DEC 2031). When `true`, the
    /// terminal sends unsolicited reports as the user/OS toggles the
    /// dark/light scheme. Reports the dark/light preference only, not the
    /// actual colors.
    pub(super) color_scheme_updates: bool,
    /// Terminal visibility reports (DEC 2033). When `true`, the terminal
    /// sends an unsolicited report whenever the view becomes observable or
    /// stops being observable, surfaced as [`Event::Visibility`].
    ///
    /// [`Event::Visibility`]: crate::event::Event::Visibility
    pub(super) visibility_reports: bool,
    /// In-band resize notifications (DEC 2048). When `true`, the
    /// terminal sends a `CSI 48 ; … t` report whenever the surface
    /// changes size, surfaced as [`Event::Resize`].
    ///
    /// [`Event::Resize`]: crate::event::Event::Resize
    pub(super) in_band_resize: bool,
    /// Window title set via [`OSC 2`] (or [`OSC 0`], which sets both this and
    /// [`icon_name`](Self::icon_name)). `None` when no
    /// [`set_window_title`](super::Program::set_window_title) or
    /// [`set_title`](super::Program::set_title) override has been set.
    ///
    /// [`OSC 2`]: crate::ansi::title::write_window_title
    /// [`OSC 0`]: crate::ansi::title::write_window_title_and_icon
    pub(super) window_title: Option<String>,
    /// Icon name set via [`OSC 1`] (or [`OSC 0`], which sets both this and
    /// [`window_title`](Self::window_title)). `None` when no
    /// [`set_icon_title`](super::Program::set_icon_title) or
    /// [`set_title`](super::Program::set_title) override has been set.
    ///
    /// [`OSC 1`]: crate::ansi::title::write_icon_name
    /// [`OSC 0`]: crate::ansi::title::write_window_title_and_icon
    pub(super) icon_name: Option<String>,
    /// Default foreground color override. `Some(c)` when the facade has
    /// emitted `OSC 10` to install `c`; `None` when the terminal is
    /// using its built-in default. Drives `OSC 110` on reset and
    /// re-emission on restore.
    pub(super) foreground_color: Option<Color>,
    /// Default background color override. See [`State::foreground_color`].
    pub(super) background_color: Option<Color>,
    /// Cursor color override. See [`State::foreground_color`].
    pub(super) cursor_color: Option<Color>,
    /// Indexed palette overrides set via `OSC 4`, keyed by palette index.
    /// Drives `OSC 104 ; index` on reset and re-emission on restore.
    pub(super) palette: BTreeMap<u8, Color>,
    /// Active xterm modifyOtherKeys mode (`CSI > 4 ; n m`). Drives
    /// `CSI > 4 m` on reset and re-emission on restore.
    pub(super) modify_other_keys: ModifyOtherKeysMode,
    /// Whether the application selected modifyOtherKeys, including disabled.
    pub(super) modify_other_keys_chosen: bool,
    /// Pointer (mouse cursor) shape override set via `OSC 22`. `None` when
    /// using the terminal default. Drives the `OSC 22` reset on reset and
    /// re-emission on restore.
    pub(super) pointer_shape: Option<String>,
    /// Progress reported via `OSC 9;4`. `None` when no progress is being
    /// reported. Drives the `OSC 9;4;0` removal on reset and re-emission on
    /// restore.
    pub(super) progress: Option<ProgressState>,
    /// Active Kitty keyboard enhancement flag set. The stack is
    /// per-screen-buffer, so the program re-emits this onto whichever buffer
    /// becomes active. An empty set explicitly disables enhancements when
    /// `kitty_keyboard_chosen` is true.
    pub(super) kitty_keyboard: KittyKeyboardFlags,
    /// An explicit choice or discovery has settled the keyboard flags.
    pub(super) kitty_keyboard_chosen: bool,
    /// Whether the facade has put the terminal on the alternate screen buffer
    /// (DECSET 1049). Mirrors [`Screen::fullscreen`](crate::screen::Screen::fullscreen)
    /// while the app drives the buffer through
    /// [`enter_alt_screen`](super::Program::enter_alt_screen) /
    /// [`exit_alt_screen`](super::Program::exit_alt_screen).
    pub(super) alt_screen: bool,
    /// Whether the terminal cursor is visible (DECTCEM). Mirrors
    /// [`Screen::cursor_visible`](crate::screen::Screen::cursor_visible).
    /// Starts `true`: a terminal shows its cursor until told otherwise.
    pub(super) cursor_visible: bool,
    /// Whether grapheme-cluster mode is on (DEC 2027). Mirrors
    /// [`Screen::grapheme_clusters`](crate::screen::Screen::grapheme_clusters).
    pub(super) grapheme_clusters: bool,
    /// Application-selected Backarrow mode, restored after a pause.
    /// The decoder separately tracks the current mode from incoming reports.
    pub(super) backspace_mode: bool,
    /// Modes selected through the program's mode methods or adopted on the
    /// application's behalf.
    ///
    /// The mode fields above cannot carry this: `false` reads the same whether
    /// the app turned the mode off or never mentioned it. Discovery adopts a
    /// preferred mode only for a mode absent from this set, so an explicit
    /// `disable_*` issued before the terminal ever reports is not quietly
    /// undone by the report when it arrives.
    pub(super) chosen: BTreeSet<Mode>,
    /// Modes selected through [`set_mode`](super::Program::set_mode) and
    /// [`reset_mode`](super::Program::reset_mode) that have no dedicated
    /// field above. `true` means set. Teardown resets the set modes, and
    /// restore writes every selection again.
    pub(super) modes: BTreeMap<Mode, bool>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            cursor_style: CursorStyle::Default,
            mouse: None,
            bracketed_paste: false,
            focus_events: false,
            color_scheme_updates: false,
            visibility_reports: false,
            in_band_resize: false,
            window_title: None,
            icon_name: None,
            foreground_color: None,
            background_color: None,
            cursor_color: None,
            palette: BTreeMap::new(),
            modify_other_keys: ModifyOtherKeysMode::Disabled,
            modify_other_keys_chosen: false,
            pointer_shape: None,
            progress: None,
            kitty_keyboard: KittyKeyboardFlags::empty(),
            kitty_keyboard_chosen: false,
            alt_screen: false,
            cursor_visible: true,
            grapheme_clusters: false,
            backspace_mode: false,
            chosen: BTreeSet::new(),
            modes: BTreeMap::new(),
        }
    }
}

impl State {
    /// Cursor appearance selected through `Program`, or the terminal default.
    pub fn cursor_style(&self) -> CursorStyle {
        self.cursor_style
    }

    /// Requested cursor color override, or the terminal default.
    pub fn cursor_color(&self) -> Option<Color> {
        self.cursor_color
    }

    /// Requested hardware cursor visibility. Initially `true`.
    pub fn cursor_visible(&self) -> bool {
        self.cursor_visible
    }

    /// Whether the alternate screen buffer is selected.
    pub fn alt_screen(&self) -> bool {
        self.alt_screen
    }

    /// Selected mouse policy. `None` means no choice; `Some(None)` disables
    /// tracking. `Some(Some(empty()))` requests basic button tracking.
    pub fn mouse(&self) -> Option<Option<MouseTracking>> {
        self.chosen
            .contains(&Mode::MOUSE_NORMAL)
            .then_some(self.mouse)
    }

    /// Selected Kitty flags. `None` means no choice; `Some(empty())` explicitly
    /// disables all enhancements. The selection follows buffer transitions.
    pub fn kitty_keyboard(&self) -> Option<KittyKeyboardFlags> {
        self.kitty_keyboard_chosen.then_some(self.kitty_keyboard)
    }

    /// Selected modifyOtherKeys mode, including an explicit disabled choice.
    /// `None` means the application has made no choice.
    pub fn modify_other_keys(&self) -> Option<ModifyOtherKeysMode> {
        self.modify_other_keys_chosen
            .then_some(self.modify_other_keys)
    }

    /// Selected value of a tracked boolean mode.
    ///
    /// `None` means no choice was made through `Program`, or the mode is
    /// outside this record. `Some(false)` is an explicit reset. Supported modes
    /// are alternate screen (1049), cursor visibility (25), bracketed paste
    /// (2004), focus (1004), color scheme (2031), visibility reports (2033),
    /// in-band resize (2048), Unicode core (2027), Backarrow (67), and each
    /// mode selected through [`Program::set_mode`](super::Program::set_mode)
    /// or [`Program::reset_mode`](super::Program::reset_mode).
    ///
    /// This records application choices and adopted preferences, independently
    /// of the last report in [`Capabilities::mode`].
    pub fn mode(&self, mode: Mode) -> Option<bool> {
        if let Some(&enabled) = self.modes.get(&mode) {
            return Some(enabled);
        }
        if !self.chosen.contains(&mode) {
            return None;
        }
        Some(match mode {
            Mode::ALT_SCREEN_SAVE_CURSOR => self.alt_screen,
            Mode::CURSOR_VISIBLE => self.cursor_visible,
            Mode::BRACKETED_PASTE => self.bracketed_paste,
            Mode::FOCUS => self.focus_events,
            Mode::LIGHT_DARK => self.color_scheme_updates,
            Mode::VISIBILITY_REPORTS => self.visibility_reports,
            Mode::IN_BAND_RESIZE => self.in_band_resize,
            Mode::UNICODE_CORE => self.grapheme_clusters,
            Mode::BACKARROW_KEY => self.backspace_mode,
            _ => return None,
        })
    }

    /// Requested default foreground override.
    pub fn foreground_color(&self) -> Option<Color> {
        self.foreground_color
    }

    /// Requested default background override.
    pub fn background_color(&self) -> Option<Color> {
        self.background_color
    }

    /// Requested indexed palette overrides.
    pub fn palette(&self) -> &BTreeMap<u8, Color> {
        &self.palette
    }

    /// Requested window title override.
    pub fn window_title(&self) -> Option<&str> {
        self.window_title.as_deref()
    }

    /// Requested icon name override.
    pub fn icon_name(&self) -> Option<&str> {
        self.icon_name.as_deref()
    }

    /// Requested pointer shape override.
    pub fn pointer_shape(&self) -> Option<&str> {
        self.pointer_shape.as_deref()
    }

    /// Requested progress indicator.
    pub fn progress(&self) -> Option<ProgressState> {
        self.progress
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
/// [`set_background_color`](super::Program::set_background_color) overrides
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
/// [`Probe::query_capabilities`](super::Probe::query_capabilities) sends the
/// queries and returns a record for that batch. The record also keeps the
/// modes queried by the probe. Pass events from your own read loop, sync or
/// async, to [`record`](Self::record). The record keeps
/// each reply about the terminal and returns `true` when the batch is
/// complete. Then call
/// [`apply_capabilities`](super::Program::apply_capabilities) to act on it.
///
/// The record accepts every reply that describes the terminal, whichever way
/// the question was put. An individual `request_*` method fills a single
/// entry, and a few reports arrive unprompted once their mode is on, such as
/// a color-scheme change under DEC mode 2031. A [`Default`] record has no
/// batch, so it only collects replies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// The batch's Primary DA reply has not arrived yet.
    pub(super) batch_pending: bool,
    /// The batch's width probe report has not arrived yet.
    pub(super) eaw_probe: bool,
    pub(super) eaw_width: Option<u8>,
    pub(super) queried_modes: Vec<Mode>,
    pub(super) modes: BTreeMap<Mode, ModeSetting>,
    pub(super) primary_device_attributes: Option<Vec<Option<u32>>>,
    pub(super) secondary_device_attributes: Option<Vec<Option<u32>>>,
    pub(super) tertiary_device_attributes: Option<String>,
    pub(super) kitty_keyboard: Option<KittyKeyboardFlags>,
    pub(super) modify_other_keys: Option<ModifyOtherKeysMode>,
    pub(super) terminal_name: Option<String>,
    pub(super) termcap: BTreeMap<String, Option<String>>,
    pub(super) foreground_color: Option<Color>,
    pub(super) background_color: Option<Color>,
    pub(super) cursor_color: Option<Color>,
    pub(super) palette: BTreeMap<u8, Color>,
    pub(super) color_scheme: Option<ColorScheme>,
    pub(super) kitty_graphics: bool,
    pub(super) drag_drop: bool,
    pub(super) program_status: Option<ProgramStatusCapabilities>,
    pub(super) glyph_protocol: Option<GlyphSupport>,
}

impl Capabilities {
    /// Record `event` if it describes the terminal. Return `true` when it is
    /// the Primary DA reply that ends this record's batch.
    ///
    /// The event is only read, so your loop still handles it as usual. Pass
    /// each event once, in the order it arrives. Primary DA is sent last, so
    /// when this returns `true`, every earlier reply in the batch has been
    /// recorded. A terminal that answers nothing never completes the batch,
    /// so bound the wait yourself.
    ///
    /// Cursor and Primary DA replies carry no request ID. The record takes
    /// the first cursor report as the width probe and the first Primary DA
    /// reply as the end of the batch. See
    /// [`Probe::query_capabilities`](super::Probe::query_capabilities) for the
    /// request order that this needs.
    ///
    /// Keep calling this after the batch is complete to record late replies,
    /// mid-session `request_*` replies, and unprompted reports. A DECRPSS
    /// [`Event::SettingReport`] is not recorded: it does not say which
    /// setting it answers, so match it against your own DECRQSS request.
    pub fn record(&mut self, event: &Event) -> bool {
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
                // Every batch reply comes before Primary DA, so an
                // unanswered width probe will not be answered.
                self.eaw_probe = false;
                return std::mem::take(&mut self.batch_pending);
            }
            Event::SecondaryDeviceAttributes(ref attrs) => {
                self.secondary_device_attributes = Some(attrs.clone());
            }
            Event::TertiaryDeviceAttributes(ref id) => {
                self.tertiary_device_attributes = Some(id.clone());
            }
            Event::TerminalName(ref report) => self.terminal_name = Some(report.clone()),
            // A graphics response is the Kitty protocol's own support test:
            // terminals that do not implement it stay silent.
            Event::KittyGraphics { .. } => self.kitty_graphics = true,
            Event::DragDrop { ref options, .. }
                if options
                    .iter()
                    .any(|(key, value)| key == "t" && value == "q") =>
            {
                self.drag_drop = true;
            }
            Event::ProgramStatus(ref report) => self.program_status = Some(report.clone()),
            Event::Glyph(GlyphReply::Support(ref support)) => {
                self.glyph_protocol = Some(support.clone());
            }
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
            _ => {}
        }
        false
    }

    /// Measured East Asian Ambiguous width: one or two terminal columns.
    ///
    /// `None` means the probe has not returned a valid width.
    /// [`Probe::query_capabilities`](super::Probe::query_capabilities)
    /// measures U+2026 (HORIZONTAL ELLIPSIS) by default.
    /// [`Program::apply_capabilities`](super::Program::apply_capabilities)
    /// applies the result to [`Screen::set_ambiguous_wide`](crate::screen::Screen::set_ambiguous_wide).
    pub fn eaw_width(&self) -> Option<u8> {
        self.eaw_width
    }

    /// Modes queried by the probe that created this record, in request order.
    ///
    /// This list includes duplicates. It excludes mode queries in the probe's
    /// `extra` bytes and queries sent separately. Apple Terminal skips the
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

    /// Whether a Primary DA reply with class 61 or greater reports Sixel.
    ///
    /// `false` means support is unconfirmed: a terminal may support Sixel
    /// without reporting it in Primary DA.
    pub fn sixel(&self) -> bool {
        self.primary_da_has(4)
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

    /// Whether the terminal has answered a Kitty graphics query, which is the
    /// protocol's own support test: a terminal that does not implement it
    /// stays silent.
    pub fn kitty_graphics(&self) -> bool {
        self.kitty_graphics
    }

    /// Whether an OSC 72 support reply has been observed.
    ///
    /// `false` means support remains unconfirmed. Set
    /// [`Probe::drag_drop`](super::Probe::drag_drop) to query support.
    pub fn drag_drop(&self) -> bool {
        self.drag_drop
    }

    /// Accepted OSC 7501 states and kinds, or `None` before a reply.
    ///
    /// `None` means support remains unconfirmed. A reply confirms support
    /// even when both lists are empty. The decoder supplies fixed defaults
    /// for absent fields and preserves names from protocol extensions.
    ///
    /// Send a query with [`Program::request_program_status`](super::Program::request_program_status).
    pub fn program_status(&self) -> Option<&ProgramStatusCapabilities> {
        self.program_status.as_ref()
    }

    /// Glyph Protocol formats and capabilities, or `None` before a support
    /// reply.
    ///
    /// A reply confirms support even when both lists are empty. Set
    /// [`Probe::glyph_protocol`](super::Probe::glyph_protocol) to query
    /// support. Send other Glyph Protocol requests only after a reply.
    pub fn glyph_protocol(&self) -> Option<&GlyphSupport> {
        self.glyph_protocol.as_ref()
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
    /// while [`enable_color_scheme_updates`](super::Program::enable_color_scheme_updates)
    /// is on. This is the terminal's own preference flag, which a terminal
    /// can report independently of the colors it uses; when it is absent,
    /// [`background_color`](Self::background_color) is the fallback.
    pub fn color_scheme(&self) -> Option<ColorScheme> {
        self.color_scheme
    }
}
