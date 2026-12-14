//! Terminal mode helpers and the state that pause, resume, and restore replay.

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use uncurses::ansi::cursor::{self, CursorShape, CursorStyle};
use uncurses::ansi::kitty::{self, KittyKeyboardFlags, KittyKeyboardMode};
use uncurses::ansi::mode::Mode;
use uncurses::ansi::{clipboard, color, ctrl, progress, status, title, winop, xterm};
use uncurses::color::Color;
use uncurses::event::{Input, ModifyOtherKeysMode};
use uncurses::program::{MouseTracking, ProgressState};

use crate::{Output, UncursesBackend};

const MOUSE_MODES: [Mode; 6] = [
    Mode::MOUSE_X10,
    Mode::MOUSE_NORMAL,
    Mode::MOUSE_BUTTON,
    Mode::MOUSE_ANY,
    Mode::MOUSE_SGR,
    Mode::MOUSE_SGR_PIXEL,
];

/// Modes and settings that the backend applied to the terminal.
///
/// `chosen` records explicit choices, so a resume also repeats an explicit
/// reset. A child process can enable a mode that the application turned off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct State {
    pub(crate) chosen: BTreeSet<Mode>,
    pub(crate) alt_screen: bool,
    pub(crate) bracketed_paste: bool,
    pub(crate) focus_events: bool,
    pub(crate) mouse: Option<MouseTracking>,
    pub(crate) color_scheme_updates: bool,
    pub(crate) visibility_reports: bool,
    pub(crate) in_band_resize: bool,
    pub(crate) kitty_keyboard: Option<KittyKeyboardFlags>,
    pub(crate) modify_other_keys: Option<ModifyOtherKeysMode>,
    pub(crate) cursor_style: CursorStyle,
    pub(crate) foreground_color: Option<Color>,
    pub(crate) background_color: Option<Color>,
    pub(crate) cursor_color: Option<Color>,
    pub(crate) palette: BTreeMap<u8, Color>,
    pub(crate) window_title: Option<String>,
    pub(crate) icon_name: Option<String>,
    pub(crate) pointer_shape: Option<String>,
    pub(crate) progress: Option<ProgressState>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            chosen: BTreeSet::new(),
            alt_screen: false,
            bracketed_paste: false,
            focus_events: false,
            mouse: None,
            color_scheme_updates: false,
            visibility_reports: false,
            in_band_resize: false,
            kitty_keyboard: None,
            modify_other_keys: None,
            cursor_style: CursorStyle::Default,
            foreground_color: None,
            background_color: None,
            cursor_color: None,
            palette: BTreeMap::new(),
            window_title: None,
            icon_name: None,
            pointer_shape: None,
            progress: None,
        }
    }
}

fn push_mode(buf: &mut Vec<u8>, mode: Mode, enabled: bool) {
    if enabled {
        mode.push_set(buf);
    } else {
        mode.push_reset(buf);
    }
}

pub(crate) fn push_mouse_modes(buf: &mut Vec<u8>, tracking: MouseTracking) {
    Mode::MOUSE_NORMAL.push_set(buf);
    Mode::MOUSE_BUTTON.push_set(buf);
    if tracking.contains(MouseTracking::MOTION) {
        Mode::MOUSE_ANY.push_set(buf);
    }
    Mode::MOUSE_SGR.push_set(buf);
    if tracking.contains(MouseTracking::PIXELS) {
        Mode::MOUSE_SGR_PIXEL.push_set(buf);
    }
}

fn push_reset_mouse_modes(buf: &mut Vec<u8>, tracking: MouseTracking) {
    if tracking.contains(MouseTracking::PIXELS) {
        Mode::MOUSE_SGR_PIXEL.push_reset(buf);
    }
    Mode::MOUSE_SGR.push_reset(buf);
    if tracking.contains(MouseTracking::MOTION) {
        Mode::MOUSE_ANY.push_reset(buf);
    }
    Mode::MOUSE_BUTTON.push_reset(buf);
    Mode::MOUSE_NORMAL.push_reset(buf);
}

fn push_kitty_keyboard(buf: &mut Vec<u8>, flags: KittyKeyboardFlags) {
    kitty::push_set_kitty_keyboard(buf, flags, KittyKeyboardMode::Set);
}

fn push_modify_other_keys(buf: &mut Vec<u8>, mode: ModifyOtherKeysMode) {
    buf.extend_from_slice(match mode {
        ModifyOtherKeysMode::Disabled => xterm::RESET_MODIFY_OTHER_KEYS,
        ModifyOtherKeysMode::Mode1 => xterm::SET_MODIFY_OTHER_KEYS_1,
        ModifyOtherKeysMode::Mode2 => xterm::SET_MODIFY_OTHER_KEYS_2,
    });
}

fn push_color(buf: &mut Vec<u8>, push: fn(&mut Vec<u8>, &str), value: Color) {
    let (r, g, b) = value.to_rgb();
    push(buf, &color::xparse_rgb(r, g, b));
}

fn push_palette_color(buf: &mut Vec<u8>, index: u8, value: Color) {
    let (r, g, b) = value.to_rgb();
    color::push_set_palette_color(buf, index, &color::xparse_rgb(r, g, b));
}

fn push_progress(buf: &mut Vec<u8>, state: ProgressState) {
    match state {
        ProgressState::Normal(p) => progress::push_set_progress_bar(buf, p.into()),
        ProgressState::Error(p) => progress::push_set_error_progress_bar(buf, p.into()),
        ProgressState::Warning(p) => progress::push_set_warning_progress_bar(buf, p.into()),
        ProgressState::Indeterminate => {
            buf.extend_from_slice(progress::SET_INDETERMINATE_PROGRESS_BAR);
        }
    }
}

fn push_titles(buf: &mut Vec<u8>, window: Option<&str>, icon: Option<&str>, clear: bool) {
    match (window, icon) {
        // One OSC 0 covers both values when they match.
        (Some(w), Some(i)) if w == i => {
            title::push_window_title_and_icon(buf, if clear { "" } else { w })
        }
        (window, icon) => {
            if let Some(w) = window {
                title::push_window_title(buf, if clear { "" } else { w });
            }
            if let Some(i) = icon {
                title::push_icon_name(buf, if clear { "" } else { i });
            }
        }
    }
}

impl State {
    /// Push sequences that undo every applied mode. The state stays unchanged.
    pub(crate) fn push_teardown(&self, buf: &mut Vec<u8>) {
        if self.cursor_style != CursorStyle::Default {
            cursor::push_cursor_style(buf, CursorStyle::Default);
        }
        if self.bracketed_paste {
            Mode::BRACKETED_PASTE.push_reset(buf);
        }
        if self.focus_events {
            Mode::FOCUS.push_reset(buf);
        }
        if let Some(tracking) = self.mouse {
            push_reset_mouse_modes(buf, tracking);
        }
        if self.color_scheme_updates {
            Mode::LIGHT_DARK.push_reset(buf);
        }
        if self.visibility_reports {
            Mode::VISIBILITY_REPORTS.push_reset(buf);
        }
        if self.in_band_resize {
            Mode::IN_BAND_RESIZE.push_reset(buf);
        }
        if self
            .modify_other_keys
            .is_some_and(|mode| mode != ModifyOtherKeysMode::Disabled)
        {
            buf.extend_from_slice(xterm::RESET_MODIFY_OTHER_KEYS);
        }
        if self.foreground_color.is_some() {
            buf.extend_from_slice(color::RESET_FOREGROUND_COLOR);
        }
        if self.background_color.is_some() {
            buf.extend_from_slice(color::RESET_BACKGROUND_COLOR);
        }
        if self.cursor_color.is_some() {
            buf.extend_from_slice(color::RESET_CURSOR_COLOR);
        }
        for &index in self.palette.keys() {
            color::push_reset_palette_color(buf, index);
        }
        push_titles(
            buf,
            self.window_title.as_deref(),
            self.icon_name.as_deref(),
            true,
        );
        if self.pointer_shape.is_some() {
            cursor::push_set_pointer_shape(buf, "default");
        }
        if self.progress.is_some() {
            buf.extend_from_slice(progress::RESET_PROGRESS_BAR);
        }
        // The Kitty keyboard stack is per screen buffer. Clear both buffers.
        if self.alt_screen {
            if self.kitty_keyboard.is_some() {
                push_kitty_keyboard(buf, KittyKeyboardFlags::empty());
            }
            Mode::ALT_SCREEN_SAVE_CURSOR.push_reset(buf);
        }
        if self.kitty_keyboard.is_some() {
            push_kitty_keyboard(buf, KittyKeyboardFlags::empty());
        }
    }

    /// Push sequences that apply every recorded mode again.
    pub(crate) fn push_reapply(&self, buf: &mut Vec<u8>, cursor_visible: bool) {
        if !self.alt_screen && self.chosen.contains(&Mode::ALT_SCREEN_SAVE_CURSOR) {
            Mode::ALT_SCREEN_SAVE_CURSOR.push_reset(buf);
        }
        if let Some(flags) = self.kitty_keyboard {
            push_kitty_keyboard(buf, flags);
        }
        if self.alt_screen {
            Mode::ALT_SCREEN_SAVE_CURSOR.push_set(buf);
            if let Some(flags) = self.kitty_keyboard {
                push_kitty_keyboard(buf, flags);
            }
        }
        if !cursor_visible {
            Mode::CURSOR_VISIBLE.push_reset(buf);
        }
        if self.cursor_style != CursorStyle::Default {
            cursor::push_cursor_style(buf, self.cursor_style);
        }
        self.push_boolean_mode(buf, Mode::LIGHT_DARK, self.color_scheme_updates);
        self.push_boolean_mode(buf, Mode::VISIBILITY_REPORTS, self.visibility_reports);
        self.push_boolean_mode(buf, Mode::IN_BAND_RESIZE, self.in_band_resize);
        if let Some(mode) = self.modify_other_keys {
            push_modify_other_keys(buf, mode);
        }
        self.push_boolean_mode(buf, Mode::BRACKETED_PASTE, self.bracketed_paste);
        self.push_boolean_mode(buf, Mode::FOCUS, self.focus_events);
        if let Some(tracking) = self.mouse {
            push_mouse_modes(buf, tracking);
        } else if self.chosen.contains(&Mode::MOUSE_NORMAL) {
            MOUSE_MODES.iter().for_each(|mode| mode.push_reset(buf));
        }
        if let Some(value) = self.foreground_color {
            push_color(buf, color::push_set_foreground_color, value);
        }
        if let Some(value) = self.background_color {
            push_color(buf, color::push_set_background_color, value);
        }
        if let Some(value) = self.cursor_color {
            push_color(buf, color::push_set_cursor_color, value);
        }
        for (&index, &value) in &self.palette {
            push_palette_color(buf, index, value);
        }
        push_titles(
            buf,
            self.window_title.as_deref(),
            self.icon_name.as_deref(),
            false,
        );
        if let Some(shape) = &self.pointer_shape {
            cursor::push_set_pointer_shape(buf, shape);
        }
        if let Some(state) = self.progress {
            push_progress(buf, state);
        }
    }

    fn push_boolean_mode(&self, buf: &mut Vec<u8>, mode: Mode, enabled: bool) {
        if enabled || self.chosen.contains(&mode) {
            push_mode(buf, mode, enabled);
        }
    }
}

impl<I: Input + Copy, O: Output> UncursesBackend<I, O> {
    fn set_boolean_mode(
        &mut self,
        mode: Mode,
        enabled: bool,
        field: fn(&mut State) -> &mut bool,
    ) -> io::Result<()> {
        *field(&mut self.state) = enabled;
        self.state.chosen.insert(mode);
        self.write_frame(|buf| push_mode(buf, mode, enabled))
    }

    /// Enable mouse reports with SGR encoding and flush.
    ///
    /// Button and drag reports are always requested.
    /// [`MouseTracking::MOTION`] adds motion reports, and
    /// [`MouseTracking::PIXELS`] adds pixel coordinates.
    pub fn enable_mouse(&mut self, tracking: MouseTracking) -> io::Result<()> {
        self.state.mouse = Some(tracking);
        self.state.chosen.insert(Mode::MOUSE_NORMAL);
        self.write_frame(|buf| {
            MOUSE_MODES.iter().for_each(|mode| mode.push_reset(buf));
            push_mouse_modes(buf, tracking);
        })
    }

    /// Disable all mouse report modes and encodings, and flush.
    pub fn disable_mouse(&mut self) -> io::Result<()> {
        self.state.mouse = None;
        self.state.chosen.insert(Mode::MOUSE_NORMAL);
        self.write_frame(|buf| MOUSE_MODES.iter().for_each(|mode| mode.push_reset(buf)))
    }

    /// Enable bracketed paste (mode 2004) and flush.
    pub fn enable_bracketed_paste(&mut self) -> io::Result<()> {
        self.set_boolean_mode(Mode::BRACKETED_PASTE, true, |s| &mut s.bracketed_paste)
    }

    /// Disable bracketed paste (mode 2004) and flush.
    pub fn disable_bracketed_paste(&mut self) -> io::Result<()> {
        self.set_boolean_mode(Mode::BRACKETED_PASTE, false, |s| &mut s.bracketed_paste)
    }

    /// Enable focus reports (mode 1004) and flush.
    pub fn enable_focus_events(&mut self) -> io::Result<()> {
        self.set_boolean_mode(Mode::FOCUS, true, |s| &mut s.focus_events)
    }

    /// Disable focus reports (mode 1004) and flush.
    pub fn disable_focus_events(&mut self) -> io::Result<()> {
        self.set_boolean_mode(Mode::FOCUS, false, |s| &mut s.focus_events)
    }

    /// Enable dark and light scheme reports (mode 2031) and flush.
    pub fn enable_color_scheme_updates(&mut self) -> io::Result<()> {
        self.set_boolean_mode(Mode::LIGHT_DARK, true, |s| &mut s.color_scheme_updates)
    }

    /// Disable dark and light scheme reports (mode 2031) and flush.
    pub fn disable_color_scheme_updates(&mut self) -> io::Result<()> {
        self.set_boolean_mode(Mode::LIGHT_DARK, false, |s| &mut s.color_scheme_updates)
    }

    /// Enable visibility reports (mode 2033) and flush.
    pub fn enable_visibility_reports(&mut self) -> io::Result<()> {
        self.set_boolean_mode(Mode::VISIBILITY_REPORTS, true, |s| {
            &mut s.visibility_reports
        })
    }

    /// Disable visibility reports (mode 2033) and flush.
    pub fn disable_visibility_reports(&mut self) -> io::Result<()> {
        self.set_boolean_mode(Mode::VISIBILITY_REPORTS, false, |s| {
            &mut s.visibility_reports
        })
    }

    /// Enable in-band resize reports (mode 2048) and flush.
    ///
    /// The event source then reads resizes from the terminal reports only.
    /// Enable this mode after the capability record reports support.
    pub fn enable_in_band_resize(&mut self) -> io::Result<()> {
        self.source.lock().unwrap().set_handle_resize(false);
        self.set_boolean_mode(Mode::IN_BAND_RESIZE, true, |s| &mut s.in_band_resize)
    }

    /// Disable in-band resize reports (mode 2048) and flush.
    ///
    /// The event source then reports resizes from the platform signal again.
    pub fn disable_in_band_resize(&mut self) -> io::Result<()> {
        self.source.lock().unwrap().set_handle_resize(true);
        self.set_boolean_mode(Mode::IN_BAND_RESIZE, false, |s| &mut s.in_band_resize)
    }

    /// Set the Kitty keyboard flags for the active screen buffer and flush.
    ///
    /// `None` clears every flag. Screen switches apply the flags to the new
    /// buffer, and teardown clears both buffers.
    pub fn set_kitty_keyboard(&mut self, flags: Option<KittyKeyboardFlags>) -> io::Result<()> {
        let flags = flags.unwrap_or_else(KittyKeyboardFlags::empty);
        self.state.kitty_keyboard = Some(flags);
        self.write_frame(|buf| push_kitty_keyboard(buf, flags))
    }

    /// Set the xterm modifyOtherKeys mode and flush.
    pub fn set_modify_other_keys(&mut self, mode: ModifyOtherKeysMode) -> io::Result<()> {
        self.state.modify_other_keys = Some(mode);
        self.write_frame(|buf| push_modify_other_keys(buf, mode))
    }

    /// Set the window title and the icon name (`OSC 0`) and flush.
    ///
    /// An empty `title` returns both values to the terminal defaults.
    pub fn set_title(&mut self, title: &str) -> io::Result<()> {
        let stored = (!title.is_empty()).then(|| title.to_string());
        self.state.window_title = stored.clone();
        self.state.icon_name = stored;
        self.write_frame(|buf| title::push_window_title_and_icon(buf, title))
    }

    /// Set only the window title (`OSC 2`) and flush.
    ///
    /// An empty `title` returns the window title to the terminal default.
    pub fn set_window_title(&mut self, title: &str) -> io::Result<()> {
        self.state.window_title = (!title.is_empty()).then(|| title.to_string());
        self.write_frame(|buf| title::push_window_title(buf, title))
    }

    /// Set only the icon name (`OSC 1`) and flush.
    ///
    /// An empty `title` returns the icon name to the terminal default.
    pub fn set_icon_title(&mut self, title: &str) -> io::Result<()> {
        self.state.icon_name = (!title.is_empty()).then(|| title.to_string());
        self.write_frame(|buf| title::push_icon_name(buf, title))
    }

    /// Set the cursor shape and blink state (`DECSCUSR`) and flush.
    pub fn set_cursor_style(&mut self, shape: CursorShape, blinking: bool) -> io::Result<()> {
        let style = CursorStyle::new(shape, blinking);
        self.state.cursor_style = style;
        self.write_frame(|buf| cursor::push_cursor_style(buf, style))
    }

    /// Return the cursor style to the terminal configuration and flush.
    pub fn reset_cursor_style(&mut self) -> io::Result<()> {
        self.state.cursor_style = CursorStyle::Default;
        self.write_frame(|buf| cursor::push_cursor_style(buf, CursorStyle::Default))
    }

    /// Set the pointer shape (`OSC 22`), for example `"text"`, and flush.
    pub fn set_pointer_shape(&mut self, shape: &str) -> io::Result<()> {
        self.state.pointer_shape = Some(shape.to_string());
        self.write_frame(|buf| cursor::push_set_pointer_shape(buf, shape))
    }

    /// Set the pointer shape to `"default"` and flush.
    pub fn reset_pointer_shape(&mut self) -> io::Result<()> {
        self.state.pointer_shape = None;
        self.write_frame(|buf| cursor::push_set_pointer_shape(buf, "default"))
    }

    /// Report progress to the terminal (`OSC 9;4`) and flush.
    ///
    /// Percentages above 100 show as 100.
    pub fn set_progress_state(&mut self, state: ProgressState) -> io::Result<()> {
        self.state.progress = Some(state);
        self.write_frame(|buf| push_progress(buf, state))
    }

    /// Remove the progress report and flush.
    pub fn reset_progress_state(&mut self) -> io::Result<()> {
        self.state.progress = None;
        self.write_frame(|buf| buf.extend_from_slice(progress::RESET_PROGRESS_BAR))
    }

    /// Ring the terminal bell and flush.
    pub fn beep(&mut self) -> io::Result<()> {
        self.write_frame(|buf| buf.push(0x07))
    }

    /// Set the default foreground color (`OSC 10`) and flush.
    pub fn set_foreground_color(&mut self, value: Color) -> io::Result<()> {
        self.state.foreground_color = Some(value);
        self.write_frame(|buf| push_color(buf, color::push_set_foreground_color, value))
    }

    /// Return the default foreground color to the terminal setting and flush.
    pub fn reset_foreground_color(&mut self) -> io::Result<()> {
        self.state.foreground_color = None;
        self.write_frame(|buf| buf.extend_from_slice(color::RESET_FOREGROUND_COLOR))
    }

    /// Set the default background color (`OSC 11`) and flush.
    pub fn set_background_color(&mut self, value: Color) -> io::Result<()> {
        self.state.background_color = Some(value);
        self.write_frame(|buf| push_color(buf, color::push_set_background_color, value))
    }

    /// Return the default background color to the terminal setting and flush.
    pub fn reset_background_color(&mut self) -> io::Result<()> {
        self.state.background_color = None;
        self.write_frame(|buf| buf.extend_from_slice(color::RESET_BACKGROUND_COLOR))
    }

    /// Set the cursor color (`OSC 12`) and flush.
    pub fn set_cursor_color(&mut self, value: Color) -> io::Result<()> {
        self.state.cursor_color = Some(value);
        self.write_frame(|buf| push_color(buf, color::push_set_cursor_color, value))
    }

    /// Return the cursor color to the terminal setting and flush.
    pub fn reset_cursor_color(&mut self) -> io::Result<()> {
        self.state.cursor_color = None;
        self.write_frame(|buf| buf.extend_from_slice(color::RESET_CURSOR_COLOR))
    }

    /// Set one palette color (`OSC 4`) and flush.
    pub fn set_palette_color(&mut self, index: u8, value: Color) -> io::Result<()> {
        self.state.palette.insert(index, value);
        self.write_frame(|buf| push_palette_color(buf, index, value))
    }

    /// Set several palette colors with one `OSC 4` sequence and flush once.
    ///
    /// A later pair for the same index wins. An empty slice writes nothing.
    pub fn set_palette_colors(&mut self, colors: &[(u8, Color)]) -> io::Result<()> {
        if colors.is_empty() {
            return Ok(());
        }
        self.state.palette.extend(colors.iter().copied());
        let payload: Vec<(u8, String)> = colors
            .iter()
            .map(|&(index, value)| {
                let (r, g, b) = value.to_rgb();
                (index, color::xparse_rgb(r, g, b))
            })
            .collect();
        self.write_frame(|buf| color::push_set_palette_colors(buf, &payload))
    }

    /// Return one palette color to the terminal setting and flush.
    pub fn reset_palette_color(&mut self, index: u8) -> io::Result<()> {
        self.state.palette.remove(&index);
        self.write_frame(|buf| color::push_reset_palette_color(buf, index))
    }

    /// Return all palette colors to the terminal settings and flush.
    pub fn reset_palette_colors(&mut self) -> io::Result<()> {
        self.state.palette.clear();
        self.write_frame(|buf| buf.extend_from_slice(color::RESET_PALETTE_COLORS))
    }

    /// Set the system clipboard (`OSC 52 ; c`) and flush.
    pub fn set_system_clipboard(&mut self, data: &[u8]) -> io::Result<()> {
        self.write_frame(|buf| {
            clipboard::push_set_clipboard(buf, clipboard::SYSTEM_CLIPBOARD, data)
        })
    }

    /// Set the primary selection (`OSC 52 ; p`) and flush.
    pub fn set_primary_clipboard(&mut self, data: &[u8]) -> io::Result<()> {
        self.write_frame(|buf| {
            clipboard::push_set_clipboard(buf, clipboard::PRIMARY_CLIPBOARD, data)
        })
    }

    // Each request writes a query and flushes. The reply arrives later as an
    // event from the backend's event source.

    /// Request the system clipboard contents.
    pub fn request_system_clipboard(&mut self) -> io::Result<()> {
        self.write_frame(|buf| clipboard::push_request_clipboard(buf, clipboard::SYSTEM_CLIPBOARD))
    }

    /// Request the primary selection contents.
    pub fn request_primary_clipboard(&mut self) -> io::Result<()> {
        self.write_frame(|buf| clipboard::push_request_clipboard(buf, clipboard::PRIMARY_CLIPBOARD))
    }

    /// Request the text area size in pixels.
    pub fn request_window_pixel_size(&mut self) -> io::Result<()> {
        self.write_frame(|buf| buf.extend_from_slice(winop::REQUEST_WINDOW_PIXEL_SIZE))
    }

    /// Request the size of one cell in pixels.
    pub fn request_cell_pixel_size(&mut self) -> io::Result<()> {
        self.write_frame(|buf| buf.extend_from_slice(winop::REQUEST_CELL_PIXEL_SIZE))
    }

    /// Request the active Kitty keyboard flags.
    pub fn request_kitty_keyboard(&mut self) -> io::Result<()> {
        self.write_frame(|buf| buf.extend_from_slice(kitty::REQUEST_KITTY_KEYBOARD))
    }

    /// Request the modifyOtherKeys mode.
    pub fn request_modify_other_keys(&mut self) -> io::Result<()> {
        self.write_frame(|buf| buf.extend_from_slice(xterm::QUERY_MODIFY_OTHER_KEYS))
    }

    /// Request the default foreground color.
    pub fn request_foreground_color(&mut self) -> io::Result<()> {
        self.write_frame(|buf| buf.extend_from_slice(color::REQUEST_FOREGROUND_COLOR))
    }

    /// Request the default background color.
    pub fn request_background_color(&mut self) -> io::Result<()> {
        self.write_frame(|buf| buf.extend_from_slice(color::REQUEST_BACKGROUND_COLOR))
    }

    /// Request the cursor color.
    pub fn request_cursor_color(&mut self) -> io::Result<()> {
        self.write_frame(|buf| buf.extend_from_slice(color::REQUEST_CURSOR_COLOR))
    }

    /// Request one palette color.
    pub fn request_palette_color(&mut self, index: u8) -> io::Result<()> {
        self.write_frame(|buf| color::push_request_palette_color(buf, index))
    }

    /// Request the setting of one terminal mode (DECRQM).
    pub fn request_mode(&mut self, mode: Mode) -> io::Result<()> {
        self.write_frame(|buf| mode.push_request(buf))
    }

    /// Request the cursor position (`CSI 6 n`).
    ///
    /// A report on row 1 can also decode as a modified F3 key.
    pub fn request_cursor_position(&mut self) -> io::Result<()> {
        self.write_frame(|buf| buf.extend_from_slice(status::REQUEST_CURSOR_POSITION))
    }

    /// Request the extended cursor position (`CSI ? 6 n`), then Primary DA.
    ///
    /// The Primary DA reply follows the cursor report, or arrives alone when
    /// the terminal ignores the request.
    pub fn request_extended_cursor_position(&mut self) -> io::Result<()> {
        self.write_frame(|buf| {
            buf.extend_from_slice(status::REQUEST_EXTENDED_CURSOR_POSITION);
            buf.extend_from_slice(ctrl::REQUEST_PRIMARY_DA);
        })
    }

    /// Request the cursor style (DECRQSS for `DECSCUSR`).
    pub fn request_cursor_style(&mut self) -> io::Result<()> {
        self.write_frame(|buf| status::push_decrqss(buf, " q"))
    }

    /// Request the dark or light color scheme.
    pub fn request_color_scheme(&mut self) -> io::Result<()> {
        self.write_frame(|buf| buf.extend_from_slice(status::REQUEST_LIGHT_DARK_REPORT))
    }

    /// Request one visibility report.
    pub fn request_visibility(&mut self) -> io::Result<()> {
        self.write_frame(|buf| buf.extend_from_slice(status::REQUEST_VISIBILITY_REPORT))
    }
}
