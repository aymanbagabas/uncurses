//! Terminal events and event-stream decoding.
//!
//! This module owns the core [`Event`] enum together with the
//! internal decoder that parses raw terminal bytes into events, the
//! platform-specific [`EventSource`] that drives the decoder from a
//! tty, and the key/mouse types that events carry.
//!
//! ## The decode pipeline
//!
//! Input arrives as a raw byte stream. The source reads bytes (waking on a
//! self-pipe so another thread can interrupt a blocking read), feeds them to
//! the decoder, and hands back fully-formed [`Event`] values. Escape
//! sequences may straddle reads, so the decoder buffers partial input and a
//! short timeout disambiguates a lone `Esc` key from the start of a CSI/SS3
//! sequence.
//!
//! ```text
//!   tty input        EventSource              Decoder            caller
//!   ─────────        ───────────              ───────            ──────
//!   bytes  ───────▶  read + buffer  ───────▶  scan sequences ─▶  Event
//!     │                   ▲                        │
//!     │                   └── Esc-timeout ◀────────┘ (Esc key vs CSI/SS3?)
//!     └── self-pipe wake ─┘  (interrupt a blocking read from another thread)
//! ```
//!
//! Build an [`EventSource`] over a terminal's input half and read typed
//! events in a loop. Keys parse from strings and compare by canonical
//! chord, so matching a shortcut is plain equality.
//!
//! ```no_run
//! use uncurses::event::{Event, EventSource, Key};
//! use uncurses::terminal::Terminal;
//!
//! # fn main() -> std::io::Result<()> {
//! let mut term = Terminal::stdio();
//! term.make_raw()?;
//! let mut events = EventSource::new(term.input())?;
//!
//! let quit: Key = "ctrl+c".parse().unwrap();
//! loop {
//!     match events.read()? {
//!         Event::KeyPress(ref k) if *k == quit => break,
//!         Event::KeyPress(k) => { let _ = k.code; }
//!         Event::Resize(ws) => { let _ = (ws.col, ws.row); }
//!         _ => {}
//!     }
//! }
//! term.restore()
//! # }
//! ```
//!
//! ## Queries
//!
//! To ask the terminal a question (its background color, cell size,
//! device attributes, and so on), write the request bytes from the
//! [`ansi`](crate::ansi) module to the output and read the matching reply
//! event back through the same source. The
//! [`Screen`](crate::screen::Screen) facade wraps this in `request_*` methods
//! whose replies surface as ordinary events, never swallowing the user's
//! keystrokes in between.
//!
//! ## Async
//!
//! With the `async` feature, `EventStream` reads the same events through a
//! [`futures_core::Stream`], so the loop becomes `while let Some(ev) =
//! stream.next().await`.
//!
//! [`futures_core::Stream`]: https://docs.rs/futures-core/latest/futures_core/stream/trait.Stream.html

pub(crate) mod decode;
#[cfg(test)]
mod decode_safety_tests;
mod key;
mod mouse;
mod pending;
pub(crate) mod poll;
mod queue;
mod sigwinch;
mod source;
#[cfg(unix)]
mod source_unix;
#[cfg(windows)]
mod source_windows;
#[cfg(feature = "async")]
mod stream;

pub use decode::DecoderFlags;
pub use key::{Key, KeyCode, KeyLocation, KeyModifiers, ParseKeyError};
pub use mouse::{Mouse, MouseButton, mouse_pixel_to_cell};
pub use source::{
    DEFAULT_CLIPBOARD_IDLE_TIMEOUT, DEFAULT_ESC_TIMEOUT, DEFAULT_PASTE_IDLE_TIMEOUT,
    DEFAULT_STRING_IDLE_TIMEOUT, EventSource, Input, Waker,
};
#[cfg(feature = "async")]
pub use stream::EventStream;

use crate::ansi::mode::{Mode, ModeSetting};
use crate::color::Color;
use crate::layout::Size;
use crate::terminal::Winsize;

/// Which system clipboard selection an OSC 52 event refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClipboardSelection {
    /// `c` — system clipboard.
    System,
    /// `p` — primary (X11 PRIMARY) selection.
    Primary,
    /// Any other / unknown selection character.
    Other(char),
}

/// Decoded modifyOtherKeys mode (`CSI > 4 ; n m`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModifyOtherKeysMode {
    /// Disabled.
    Disabled,
    /// Mode 1 — only modify keys that don't otherwise have an xterm sequence.
    Mode1,
    /// Mode 2 — modify all keys.
    Mode2,
}

impl ModifyOtherKeysMode {
    /// Convert a report value into a modifyOtherKeys mode.
    pub fn from_value(v: u8) -> Self {
        match v {
            1 => Self::Mode1,
            2 => Self::Mode2,
            _ => Self::Disabled,
        }
    }
}

/// Reported terminal color scheme (DEC mode 2031).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorScheme {
    /// Dark mode (`CSI ? 997 ; 1 n`).
    Dark,
    /// Light mode (`CSI ? 997 ; 2 n`).
    Light,
}

impl std::fmt::Display for ColorScheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ColorScheme::Dark => "dark",
            ColorScheme::Light => "light",
        })
    }
}

/// Reported terminal visibility (DEC mode 2033).
///
/// This is an advisory, deliberately conservative hint used to skip expensive
/// rendering that nobody can see. [`Hidden`](Visibility::Hidden) is precise:
/// the terminal has positive knowledge that the view is not observable.
/// [`Visible`](Visibility::Visible) only means it *may* be observable.
///
/// Only `1` and `2` decode to a report; any other value is left as an
/// [`Event::Unknown`] CSI sequence. Treat a terminal that reports nothing, or reports
/// something unrecognized, as visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Visibility {
    /// Potentially visible (`CSI ? 999 ; 1 n`). The view may be observable.
    ///
    /// This does not promise that any cell is onscreen: the terminal reports
    /// it whenever visibility is unknown or any view may be observed.
    Visible,
    /// Not visible (`CSI ? 999 ; 2 n`). The terminal knows the view is not
    /// ordinarily observable, so expensive visual updates can be paused.
    ///
    /// Never assume this lasts for any minimum duration.
    Hidden,
}

impl Visibility {
    /// Whether the terminal view may be observable, so visual work is worth
    /// doing. `true` for [`Visible`](Visibility::Visible).
    pub fn is_visible(self) -> bool {
        matches!(self, Visibility::Visible)
    }
}

impl std::fmt::Display for Visibility {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Visibility::Visible => "visible",
            Visibility::Hidden => "hidden",
        })
    }
}

/// Accepted program status names from an OSC 7501 query reply.
///
/// The decoder supplies fixed defaults for absent fields and preserves
/// explicit empty lists and names from protocol extensions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramStatusCapabilities {
    /// Accepted state names. An absent field means `idle`, `working`,
    /// `done`, `blocked`, and `error`. The list excludes `clear`.
    pub states: Vec<String>,
    /// Accepted kind names. An absent field means `permission`,
    /// `question`, and `auth`.
    pub kinds: Vec<String>,
}

/// Payload formats and capabilities from a Glyph Protocol support reply.
///
/// Names from future protocol revisions are preserved. Compare against the
/// names you use and ignore the others.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GlyphSupport {
    /// Accepted payload formats, such as `vg`, `glyf`, `colrv0`, and
    /// `colrv1`. An empty list means every registration is rejected.
    pub formats: Vec<String>,
    /// Optional capabilities, such as `grapheme` for cluster queries.
    pub capabilities: Vec<String>,
}

/// The subject of a Glyph Protocol coverage query.
///
/// Use [`to_string()`](std::string::ToString::to_string) to get the query text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GlyphQueryTarget {
    /// One codepoint (`cp=`).
    Codepoint(char),
    /// One grapheme cluster, as its scalar values in order (`grapheme=`).
    Grapheme(Vec<char>),
}

impl std::fmt::Display for GlyphQueryTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Codepoint(codepoint) => write!(f, "{codepoint}"),
            Self::Grapheme(cluster) => {
                for codepoint in cluster {
                    write!(f, "{codepoint}")?;
                }
                Ok(())
            }
        }
    }
}

/// A Glyph Protocol reply (APC `25a1;` payload).
///
/// A `status` of `0` reports success. A nonzero `status` comes with a
/// `reason`, such as `out_of_namespace` or `unsupported_format`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GlyphReply {
    /// Reply to [`REQUEST_GLYPH_SUPPORT`](crate::ansi::glyph::REQUEST_GLYPH_SUPPORT).
    Support(GlyphSupport),
    /// Reply to a coverage query.
    Query {
        /// The echoed subject, when the terminal parsed one.
        target: Option<GlyphQueryTarget>,
        /// The sources that draw the subject, such as `system` and
        /// `glossary`. An empty list means the subject renders as a missing
        /// glyph. `None` means the terminal could not answer; see `reason`.
        coverage: Option<Vec<String>>,
        /// Why the terminal could not answer, such as `unknown`.
        reason: Option<String>,
    },
    /// Reply to a registration.
    Register {
        /// The echoed codepoint.
        codepoint: char,
        /// `0` on success.
        status: u8,
        /// The failure reason.
        reason: Option<String>,
    },
    /// Reply to a clear request.
    Clear {
        /// The echoed codepoint. `None` answers a request to clear every slot.
        codepoint: Option<char>,
        /// `0` on success.
        status: u8,
        /// The failure reason.
        reason: Option<String>,
    },
}

/// A terminal event.
///
/// Key events compare their [`Key`] identities. Inspect [`Key::repeat`]
/// separately when repeat status matters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    // -- Input ---------------------------------------------------------------
    /// Key was pressed or repeated. Inspect [`Key::repeat`] for repeat status.
    KeyPress(Key),
    /// Key was released. Decoder-generated releases have [`Key::repeat`] set to `false`.
    KeyRelease(Key),
    /// Mouse button was pressed.
    MouseClick(Mouse),
    /// Mouse button was released.
    MouseRelease(Mouse),
    /// Mouse wheel scrolled.
    MouseWheel(Mouse),
    /// Mouse moved (with or without a button held).
    MouseMove(Mouse),

    // -- Size / geometry -----------------------------------------------------
    /// The terminal surface changed size. Emitted only for genuine
    /// change notifications: kernel SIGWINCH (full `Winsize`),
    /// `ReadConsoleInput` window-buffer-size events on Windows
    /// (cells only), and in-band CSI 48 t reports under mode 2048
    /// (full `Winsize`). Replies to explicit size queries are
    /// delivered as `WindowCellSize` / `WindowPixelSize` /
    /// `CellPixelSize` instead.
    Resize(Winsize),
    /// Reply to a `CSI 18 t` query: window size in columns by rows.
    WindowCellSize(Size),
    /// Reply to a `CSI 14 t` query: text-area pixel dimensions (width by height).
    WindowPixelSize(Size),
    /// Reply to a `CSI 16 t` query: one cell's pixel width by pixel height.
    CellPixelSize(Size),

    // -- Focus / paste -------------------------------------------------------
    /// Focus gained.
    FocusIn,
    /// Focus lost.
    FocusOut,
    /// Bracketed paste started.
    PasteStart,
    /// Bracketed paste ended.
    ///
    /// Idle recovery, explicit recovery, and input read failures produce an
    /// incomplete end after any retained payload bytes.
    PasteEnd {
        /// Whether the terminal sent the paste terminator.
        complete: bool,
    },
    /// Streaming chunk of pasted bytes emitted between [`Event::PasteStart`]
    /// and [`Event::PasteEnd`]. Pastes that exceed the source's read
    /// buffer are split across multiple chunks; reassembly and any
    /// text decoding are the caller's responsibility (terminals may
    /// paste arbitrary binary content, not just valid UTF-8).
    PasteChunk(Vec<u8>),

    // -- Position / device attrs --------------------------------------------
    /// Cursor position report (CPR or DECXCPR). Coordinates are zero-based (the
    /// 1-based wire form is normalized when parsed).
    ///
    /// A standard report on row 1, column 1 to 16, has the same bytes as
    /// legacy modified F3 (`CSI 1 ; m R`). For that report, the decoder emits
    /// a [`KeyPress`](Event::KeyPress) for F3 first and this event second.
    /// The code that owns the cursor request drops that key.
    ///
    /// DECXCPR replies use `CSI ? row ; column R` or
    /// `CSI ? row ; column ; page R`. The decoder retains the page number
    /// and ignores additional parameters after it. These private replies
    /// always produce a single cursor event.
    CursorPosition {
        /// Zero-based cell coordinates.
        position: crate::layout::Position,
        /// One-based page number, or zero when absent.
        page: u32,
    },
    /// Primary device attributes (DA1) — list of decoded numeric attributes.
    PrimaryDeviceAttributes(Vec<Option<u32>>),
    /// Secondary device attributes (DA2).
    SecondaryDeviceAttributes(Vec<Option<u32>>),
    /// Tertiary device attributes (DA3) — terminal ID string.
    TertiaryDeviceAttributes(String),
    /// Terminal name reply (XTVERSION). Carries the raw identifier string,
    /// which typically combines a name and version (e.g. `"XTerm(380)"`).
    TerminalName(String),

    // -- Mode / capability reports ------------------------------------------
    /// DECRPM / RM mode report.
    ///
    /// The `setting` distinguishes all five DECRPM states. A terminal can
    /// report a mode as permanently set or permanently reset, meaning it
    /// recognizes the mode but will not let the host toggle it. When deciding
    /// whether a feature is usable, prefer
    /// [`ModeSetting::is_available`](crate::ansi::mode::ModeSetting::is_available)
    /// over [`is_recognized`](crate::ansi::mode::ModeSetting::is_recognized): a
    /// permanently reset mode is recognized yet can never be enabled.
    ModeReport {
        /// Reported mode.
        mode: Mode,
        /// Current mode setting.
        setting: ModeSetting,
    },
    /// modifyOtherKeys report.
    ModifyOtherKeys(ModifyOtherKeysMode),
    /// Kitty keyboard protocol active-enhancements report
    /// (`CSI ? <flags> u`). The payload is the parsed
    /// [`crate::ansi::kitty::KittyKeyboardFlags`] bitset.
    KittyKeyboardEnhancements(crate::ansi::kitty::KittyKeyboardFlags),
    /// XTWINOPS reply (window operation).
    WindowOp {
        /// Window operation number.
        op: u32,
        /// Window operation arguments.
        args: Vec<Option<u32>>,
    },
    /// XTGETTCAP / termcap capability reply. `recognized` is `true` for a
    /// successful reply (`DCS 1 + r`) and `false` for a failure
    /// (`DCS 0 + r`); the entries are decoded the same way in both cases (a
    /// failure echoes the requested, now known-unsupported, capability
    /// names).
    Termcap {
        /// Whether the requested capabilities were recognized.
        recognized: bool,
        /// Decoded `(name, value)` pairs. The value is `None` when the entry
        /// carried no `=`: either a boolean capability, reported as a bare
        /// name, or a failure reply echoing a name it does not support.
        /// `recognized` is what tells those apart.
        ///
        /// Kept as pairs because only the hex wire form is delimiter-safe:
        /// decoded values commonly contain `;` and `=` (`kf13` is
        /// `\E[1;2P`), so a joined string could not be split back apart.
        entries: Vec<(String, Option<String>)>,
    },
    /// DECRPSS setting report (`DCS 1 $ r` on success, `DCS 0 $ r` on
    /// failure), reporting a current setting such as the active SGR
    /// attributes or cursor style. Sent in answer to
    /// [`write_decrqss`](crate::ansi::status::write_decrqss).
    SettingReport(SettingReport),

    // -- Colors --------------------------------------------------------------
    /// OSC 10 default foreground color reply.
    ForegroundColor(Color),
    /// OSC 11 default background color reply.
    BackgroundColor(Color),
    /// OSC 12 cursor color reply.
    CursorColor(Color),
    /// OSC 4 indexed palette color reply (`OSC 4 ; index ; color`).
    PaletteColor {
        /// Palette color index.
        index: u8,
        /// Reported palette color.
        color: Color,
    },
    /// Color-scheme report (DEC mode 2031): whether the terminal is in its
    /// dark or light scheme. Indicates only the dark/light preference, not
    /// the actual colors.
    ColorScheme(ColorScheme),

    /// Terminal visibility report (DEC mode 2033): whether the terminal view
    /// may be observed. Arrives unsolicited while
    /// [`Program::enable_visibility_reports`] is active, and as the reply to
    /// [`Program::request_visibility`].
    ///
    /// This is independent of focus: focus says which view receives keyboard
    /// input, visibility says whether output can be seen.
    ///
    /// [`Program::enable_visibility_reports`]: crate::program::Program::enable_visibility_reports
    /// [`Program::request_visibility`]: crate::program::Program::request_visibility
    Visibility(Visibility),

    /// Supported program status states and kinds (OSC 7501).
    ///
    /// Sent in reply to [`Program::request_program_status`]. Absent lists
    /// use the protocol's fixed defaults. Names from future revisions are
    /// preserved; unknown pairs are ignored.
    ///
    /// [`Program::request_program_status`]: crate::program::Program::request_program_status
    ProgramStatus(ProgramStatusCapabilities),

    // -- Clipboard / graphics ------------------------------------------------
    /// Start of an OSC 52 clipboard reply, after its header.
    ///
    /// Every recognized reply starts with this event, including empty replies.
    /// Zero or more chunks follow with the wire payload, normally base64.
    ClipboardStart {
        /// Clipboard selection that was reported.
        selection: ClipboardSelection,
    },
    /// Raw OSC 52 payload bytes, excluding the header and terminator.
    ///
    /// Chunk boundaries follow input availability, not base64 groups or text
    /// boundaries. Callers can consume chunks incrementally or assemble them.
    ClipboardChunk(Vec<u8>),
    /// End of an OSC 52 clipboard reply.
    ///
    /// Caller timeouts and wakes preserve an active reply, subject to the
    /// source's independent clipboard idle timeout. Idle or explicit recovery
    /// flushes retained bytes and ends the reply with `complete: false`.
    /// An interrupting escape sequence ends it before that sequence is decoded.
    /// An input read failure flushes retained bytes and ends it before the error.
    /// Readiness errors propagate directly and can leave a reply unfinished.
    ClipboardEnd {
        /// Whether BEL or ST terminated the reply normally.
        complete: bool,
    },
    /// Kitty graphics response (APC `G ...` payload).
    KittyGraphics {
        /// Response options.
        options: Vec<(String, String)>,
        /// Response payload bytes.
        payload: Vec<u8>,
    },
    /// Glyph Protocol reply (APC `25a1;` payload).
    ///
    /// See [`crate::ansi::glyph`] for the requests.
    Glyph(GlyphReply),
    /// One Kitty OSC 72 drag and drop message.
    ///
    /// Metadata and payload are wire values. Callers retain the first chunk's
    /// metadata, decode base64 when applicable, and manage transfer lifetime.
    /// An empty final data response ends a transfer; `m=0` alone ends a message.
    DragDrop {
        /// Colon-separated metadata pairs, including extension and routing keys.
        options: Vec<(String, String)>,
        /// Unchanged payload bytes, including base64 for binary data.
        payload: Vec<u8>,
    },

    // -- Unknown input -------------------------------------------------------
    /// A sequence that the decoder frames but does not recognize.
    ///
    /// For [`SequenceKind::Csi`] and [`SequenceKind::Ss3`], `bytes` holds the
    /// parameters, intermediates, and final byte. For the string kinds,
    /// `bytes` holds the string body. The introducer and the terminator are
    /// not included, in either the 7-bit or the 8-bit form.
    ///
    /// A string body of more than 4096 bytes arrives as
    /// [`StringStart`](Event::StringStart), [`StringChunk`](Event::StringChunk),
    /// and [`StringEnd`](Event::StringEnd) events instead.
    ///
    /// [`SequenceKind::Raw`] holds the exact input bytes, including any
    /// introducer. The decoder uses it for a stray byte, and for a CSI
    /// sequence or a short control string that another Escape sequence
    /// interrupts.
    Unknown {
        /// The sequence family.
        kind: SequenceKind,
        /// The sequence bytes, as described above.
        bytes: Vec<u8>,
    },
    /// Start of a control string body of more than 4096 bytes that has no
    /// typed event.
    ///
    /// [`StringChunk`](Event::StringChunk) events follow with the body, then
    /// one [`StringEnd`](Event::StringEnd). A recognized reply of up to
    /// 4096 bytes keeps its own event. Drag and drop, XTGETTCAP, Kitty
    /// graphics, and Glyph Protocol replies keep their events up to the source
    /// buffer size.
    StringStart {
        /// The string family. This is never [`SequenceKind::Csi`],
        /// [`SequenceKind::Ss3`], or [`SequenceKind::Raw`].
        kind: SequenceKind,
    },
    /// Raw body bytes of a streamed control string, without the introducer
    /// or the terminator.
    ///
    /// Chunk boundaries follow input availability, not text boundaries.
    StringChunk(Vec<u8>),
    /// End of a streamed control string.
    ///
    /// An interrupting Escape sequence ends the string before that sequence
    /// is decoded. An input read failure flushes retained bytes and ends the
    /// string before the error.
    StringEnd {
        /// Whether ST, or BEL for OSC, terminated the string normally.
        complete: bool,
    },
}

/// The family of an [`Event::Unknown`] sequence or a streamed string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SequenceKind {
    /// Exact input bytes with no recognized framing.
    Raw,
    /// Control Sequence Introducer: `ESC [` or `0x9B`.
    Csi,
    /// Single Shift 3: `ESC O` or `0x8F`.
    Ss3,
    /// Operating System Command: `ESC ]` or `0x9D`.
    Osc,
    /// Device Control String: `ESC P` or `0x90`.
    Dcs,
    /// Application Program Command: `ESC _` or `0x9F`.
    Apc,
    /// Start of String: `ESC X` or `0x98`.
    Sos,
    /// Privacy Message: `ESC ^` or `0x9E`.
    Pm,
}

/// The payload of a DECRPSS reply, [`Event::SettingReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SettingReport {
    /// The terminal did not recognize the requested setting (`DCS 0 $ r ST`).
    /// The reply carries no data at all, so only the request that provoked it
    /// says which setting was turned down.
    Unrecognized,
    /// The cursor style the terminal is using, from a DECRPSS reply
    /// reporting its `DECSCUSR` setting. Ask for it with
    /// [`Program::request_cursor_style`](crate::program::Program::request_cursor_style).
    CursorStyle(crate::ansi::cursor::CursorStyle),
    /// SGR parameters for the terminal's current text attributes.
    ///
    /// Request them with [`write_decrqss`](crate::ansi::status::write_decrqss)
    /// and selector `"m"`. Use [`Sgr::style`](crate::ansi::sgr::Sgr::style)
    /// to obtain a [`Style`](crate::style::Style).
    Sgr(crate::ansi::sgr::Sgr),
    /// The setting as the terminal spelled it, for a control function this
    /// library does not decode: the whole CSI sequence without its
    /// introducer, such as `>4;2m` for xterm's `XTQMODKEYS`.
    /// SGR replies with values above `u16::MAX` also use this variant.
    Raw(String),
}

impl Event {
    /// Borrow the [`Key`] payload if this is any key event
    /// ([`Event::KeyPress`] or [`Event::KeyRelease`]).
    pub fn as_key(&self) -> Option<&Key> {
        match self {
            Event::KeyPress(k) | Event::KeyRelease(k) => Some(k),
            _ => None,
        }
    }

    /// Borrow the [`Key`] payload if this is a key press
    /// ([`Event::KeyPress`]).
    ///
    /// Auto-repeats are key presses too. Check [`Key::repeat`] to tell them
    /// apart.
    ///
    /// # Examples
    ///
    /// ```
    /// use uncurses::event::{Event, Key, KeyCode, KeyModifiers};
    ///
    /// let key = Key::new(KeyCode::Enter, KeyModifiers::empty());
    /// let submitted = |event: &Event| {
    ///     event
    ///         .as_key_press()
    ///         .is_some_and(|key| key.code == KeyCode::Enter && !key.repeat)
    /// };
    /// assert!(submitted(&Event::KeyPress(key.clone())));
    /// assert!(!submitted(&Event::KeyRelease(key)));
    /// ```
    pub fn as_key_press(&self) -> Option<&Key> {
        match self {
            Event::KeyPress(k) => Some(k),
            _ => None,
        }
    }

    /// Whether this is a key press ([`Event::KeyPress`]), including
    /// auto-repeats.
    ///
    /// Use [`as_key_press`](Self::as_key_press) to inspect the key.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn main() -> std::io::Result<()> {
    /// # let mut program = uncurses::program::Program::stdio()?;
    /// // Wait for any key.
    /// while !program.read_event()?.is_key_press() {}
    /// # Ok(())
    /// # }
    /// ```
    pub fn is_key_press(&self) -> bool {
        matches!(self, Event::KeyPress(_))
    }

    /// Borrow the [`Mouse`] payload if this is any mouse event
    /// ([`Event::MouseClick`], [`Event::MouseRelease`],
    /// [`Event::MouseWheel`], or [`Event::MouseMove`]).
    pub fn as_mouse(&self) -> Option<&Mouse> {
        match self {
            Event::MouseClick(m)
            | Event::MouseRelease(m)
            | Event::MouseWheel(m)
            | Event::MouseMove(m) => Some(m),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_press_accessors_accept_repeats_and_reject_releases() {
        let mut key = Key::new(KeyCode::Down, KeyModifiers::empty());
        key.repeat = true;

        let press = Event::KeyPress(key.clone());
        assert!(press.is_key_press());
        assert!(press.as_key_press().is_some_and(|key| key.repeat));

        for event in [Event::KeyRelease(key), Event::FocusIn] {
            assert!(!event.is_key_press());
            assert_eq!(event.as_key_press(), None);
        }
    }

    #[test]
    fn color_scheme_display() {
        assert_eq!(ColorScheme::Dark.to_string(), "dark");
        assert_eq!(ColorScheme::Light.to_string(), "light");
    }

    #[test]
    fn glyph_query_target_display() {
        assert_eq!(
            GlyphQueryTarget::Codepoint('\u{100000}').to_string(),
            "\u{100000}"
        );
        assert_eq!(
            GlyphQueryTarget::Grapheme(vec!['\u{1f3f3}', '\u{fe0f}', '\u{200d}', '\u{1f308}'])
                .to_string(),
            "\u{1f3f3}\u{fe0f}\u{200d}\u{1f308}"
        );
    }

    #[test]
    fn visibility_display_and_predicate() {
        assert_eq!(Visibility::Visible.to_string(), "visible");
        assert_eq!(Visibility::Hidden.to_string(), "hidden");
        assert!(Visibility::Visible.is_visible());
        assert!(!Visibility::Hidden.is_visible());
    }
}
