//! Terminal capability flags used by the renderer.
//!
//! ## Purpose
//!
//! [`Optimizations`] is not a feature wishlist; it is the renderer's
//! contract for which byte sequences are safe to emit for the current
//! terminal and line discipline. Each flag unlocks a family of shorter
//! sequences. When a flag is absent, the renderer falls back to more
//! conservative cursor movement or explicit cell writes.
//!
//! ## Detection
//!
//! The built-in detector maps `$TERM` families to conservative baseline
//! sets. Unknown, empty, and `dumb` terminals use [`Optimizations::none`].
//! A missing `$TERM` uses [`Optimizations::default`] so in-memory tests
//! and sinks without environment information keep a useful baseline.
//!
//! ## Line-discipline flags
//!
//! [`Optimizations::TABS`], [`Optimizations::BS`], and
//! [`Optimizations::ONLCR`] describe the host's output processing, not
//! the terminal's own abilities, so no baseline here carries them: a
//! `\t` is only usable if the line discipline passes it through, which
//! `$TERM` cannot tell you. A [`Program`](crate::program::Program) enables
//! `TABS` and `BS` on *every* raw-mode entry —
//! [`init`](crate::program::Program::init) and
//! [`resume`](crate::program::Program::resume) alike — because raw mode
//! turns the host's output processing off, which is exactly what makes
//! `\t` and `\x08` safe to emit.
//!
//! `ONLCR` is never granted: raw mode is also what makes it false. It
//! stays opt-in for callers who know their output crosses a layer that
//! turns `\n` into `\r\n` anyway.
//!
//! Driving a [`Renderer`] yourself, or keeping the host in cooked mode?
//! Then the answer is yours to supply: use [`Optimizations::with_tabs`],
//! [`Optimizations::with_bs`], and [`Optimizations::with_onlcr`]. Leaving
//! all three off is always safe — the renderer then emits escape
//! sequences that no line discipline can rewrite.
//!
//! [`Renderer`]: crate::renderer::Renderer

use bitflags::bitflags;

use crate::terminal::Env;

bitflags! {
    /// Terminal capabilities the renderer may use for shorter output.
    ///
    /// # Usage
    ///
    /// Start from a detector result such as [`Optimizations::from_env`]
    /// or a baseline such as [`Optimizations::xterm`], then use the
    /// `with_*` methods to toggle assumptions confirmed by probing or
    /// terminal-mode setup.
    ///
    /// Flag names follow the short capability names used by `infocmp`
    /// where they exist. `BS` and `ONLCR` are not terminfo caps; they
    /// describe control-character and output-processing behavior.
    ///
    /// [`TABS`](Self::TABS), [`BS`](Self::BS), [`TAB_STOPS`](Self::TAB_STOPS)
    /// and [`ONLCR`](Self::ONLCR) are the odd ones out: they describe the
    /// *host*, not the terminal. A [`Program`](crate::program::Program)
    /// enables `TABS`, `BS` and `TAB_STOPS` on every raw-mode entry and
    /// never touches `ONLCR`. See the module docs.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct Optimizations: u32 {
        /// Terminal supports ECH (Erase Characters, `CSI Ps X`) for
        /// clearing a run on the current row.
        const ECH    = 1 <<  0;
        /// Terminal supports REP (Repeat preceding character,
        /// `CSI Ps b`) for compact repeated ASCII glyphs.
        const REP    = 1 <<  1;
        /// Terminal supports ICH (Insert Characters, `CSI Ps @`) for
        /// opening cells within a row.
        const ICH    = 1 <<  2;
        /// Terminal supports DCH (Delete Characters, `CSI Ps P`) for
        /// removing cells within a row.
        const DCH    = 1 <<  3;
        /// Terminal supports scroll regions (DECSTBM; terminfo `csr`).
        const CSR    = 1 <<  4;
        /// Terminal supports SU/SD (Scroll Up/Down, `CSI Ps S` /
        /// `CSI Ps T`) for moving full scroll regions.
        const SU_SD  = 1 <<  5;
        /// Terminal supports IL/DL (Insert/Delete Line, `CSI Ps L` /
        /// `CSI Ps M`) for line-level scroll fallbacks.
        const IL_DL  = 1 <<  6;
        /// Terminal supports BCE (Background Color Erase): erase
        /// operations paint with the active background color.
        ///
        /// Also governs cursor motion. An inline downward move is
        /// emitted as a literal `\n`, which scrolls the host when the
        /// destination row does not exist yet; with BCE that scroll
        /// paints the exposed row with the active background, so the
        /// planner resets the pen first. See `PenPolicy`.
        const BCE    = 1 <<  7;
        /// Terminal supports CHA (Cursor Horizontal Absolute,
        /// `CSI Ps G`) for absolute column moves.
        const CHA    = 1 <<  8;
        /// Terminal supports HPA (Horizontal Position Absolute,
        /// `CSI Ps \``) for absolute column moves.
        const HPA    = 1 <<  9;
        /// Terminal supports VPA (Vertical Position Absolute,
        /// `CSI Ps d`) for absolute row moves.
        const VPA    = 1 << 10;
        /// Literal tab bytes move to configured hardware tab stops.
        const TABS   = 1 << 11;
        /// Terminal supports CBT (Cursor Backward Tab, `CSI Ps Z`).
        const CBT    = 1 << 12;
        /// Terminal supports CHT (Cursor Horizontal Tab, `CSI Ps I`).
        const CHT    = 1 << 13;
        /// Terminal supports BS (the backspace control character,
        /// `\x08`) for cursor-left-by-one.
        const BS     = 1 << 14;
        /// Whether the terminal currently maps `\n` to `\r\n`
        /// (termios ONLCR). In raw mode this is unset and `\n` only
        /// moves the cursor down without resetting the column.
        const ONLCR  = 1 << 15;
        /// Terminal supports left and right margins: DECLRMM (DEC
        /// private mode 69) and DECSLRM (`CSI Pl ; Pr s`), which confine
        /// a scroll to the columns of one pane. VT420 and up; probe it
        /// with DECRQM.
        const SLRM   = 1 << 16;
        /// Terminal supports VT420 rectangular editing, such as DECCRA
        /// (Copy Rectangular Area, `CSI Pt ; Pl ; Pb ; Pr ; Pp ; Pt ;
        /// Pl ; Pp $ v`), which moves one pane's cells without moving
        /// the cursor, and DECCARA (`CSI Pt ; Pl ; Pb ; Pr ; Ps $ r`),
        /// which sets and clears bold, underline, blink and reverse video
        /// in place. Primary DA reports it as `28`.
        const RECT   = 1 << 17;
        /// Terminal changes the look of a rectangle of cells in place with
        /// DECCARA (`CSI Pt ; Pl ; Pb ; Pr ; <SGR> $ r`), taking every SGR
        /// parameter, colors and underline shapes among them, where
        /// [`RECT`](Self::RECT) alone promises a VT420's four attributes.
        /// kitty takes them all, and names itself.
        const RESTYLE = 1 << 18;
        /// Terminal saves and restores the cursor and its pen with DECSC
        /// and DECRC (`ESC 7`, `ESC 8`; terminfo `sc` and `rc`), and keeps
        /// the alternate screen's saved cursor apart from the normal
        /// screen's. A fullscreen frame that leaves the cursor where it
        /// found it then returns there in a few bytes. The saved cursor is
        /// the renderer's while this is on: leave it off where the
        /// application saves one of its own across frames.
        const SC_RC  = 1 << 19;
        /// Terminal scrolls sideways with DECIC and DECDC (Insert and
        /// Delete Column, `CSI Pn ' }` and `CSI Pn ' ~`), which move
        /// every row of the scroll region at once. Primary DA reports it
        /// as `21`.
        const HSCROLL = 1 << 20;
        /// Terminal fills a rectangle (DECFRA, `CSI Pc ; Pt ; Pl ; Pb ; Pr
        /// $ x`) with any character one column wide, such as a border's,
        /// where [`RECT`](Self::RECT) alone counts on those of Latin-1.
        const FILL = 1 << 21;
        /// Terminal draws the DEC Special Graphics set, lines and corners
        /// among it, from G1 once `ESC ) 0` names it there, and brings it in
        /// and out with SO and SI (`\x0e`, `\x0f`), whatever the encoding.
        /// A box's glyphs then take one byte each instead of three. G1 is
        /// named once and keeps the set from one frame to the next, until
        /// something else may have written; every frame leaves G0 in.
        const GRAPHICS = 1 << 22;
        /// The renderer may give the terminal tab stops of its own, with
        /// TBC (`CSI 3 g`) and HTS (`ESC H`), on the columns where its rows
        /// start, and the host puts back one every eight columns before
        /// the terminal changes hands, while
        /// [`Renderer::sets_tab_stops`](crate::renderer::Renderer::sets_tab_stops)
        /// says so. Needs [`TABS`](Self::TABS).
        const TAB_STOPS = 1 << 23;
        /// Terminal takes the DCS form of synchronized output, `ESC P = 1 s
        /// ESC \` and `ESC P = 2 s ESC \`, a byte shorter each way than DEC
        /// mode 2026. kitty and foot take it, and name themselves.
        const SYNC_DCS = 1 << 24;
    }
}

impl Default for Optimizations {
    /// The default is [`Optimizations::xterm`] — the modern baseline
    /// for the overwhelming majority of terminals reachable from a
    /// generic `TERM=xterm-256color` session.
    fn default() -> Self {
        Self::xterm()
    }
}

impl Optimizations {
    /// Return the most conservative useful capability set.
    ///
    /// Every escape-sequence optimization is disabled. Use this for
    /// unknown or genuinely capability-limited terminals when direct
    /// cell output is safer than specialized control sequences.
    pub const fn none() -> Self {
        Self::empty()
    }

    /// Return the modern full-feature baseline.
    ///
    /// Enables every renderer optimization a terminal can advertise.
    /// The line-discipline flags are absent: see the module docs.
    pub const fn modern() -> Self {
        Self::ECH
            .union(Self::REP)
            .union(Self::ICH)
            .union(Self::DCH)
            .union(Self::CSR)
            .union(Self::SU_SD)
            .union(Self::IL_DL)
            .union(Self::BCE)
            .union(Self::CHA)
            .union(Self::HPA)
            .union(Self::VPA)
            .union(Self::CBT)
            .union(Self::CHT)
    }

    /// Return the xterm-compatible conservative baseline.
    ///
    /// Compared to [`Self::modern`], `HPA`,
    /// `CHT`, and `REP` are off:
    /// - `HPA`: konsole and several xterm-compatible terminals lack
    ///   HPA; xterm-256color terminfo defines HPA via the same
    ///   sequence as CHA, so CHA is the safer choice.
    /// - `CHT`: forward-tab support is historically inconsistent
    ///   across xterm-compatible emulators.
    /// - `REP`: REP is not universally implemented across the
    ///   xterm-compatible family.
    pub const fn xterm() -> Self {
        Self::modern().difference(Self::HPA.union(Self::CHT).union(Self::REP))
    }

    /// Return the VT100/VT102 baseline.
    ///
    /// Predates the xterm extensions for
    /// absolute positioning (CHA/HPA/VPA), ECH, REP, BCE, SU/SD, and
    /// CBT, but supports DECSTBM and, on the VT102, the ICH/DCH/IL/DL
    /// editing pairs.
    pub const fn vt100() -> Self {
        Self::ICH
            .union(Self::DCH)
            .union(Self::CSR)
            .union(Self::IL_DL)
    }

    /// Return the Linux console baseline.
    ///
    /// The kernel's terminal driver implements a subset of ECMA-48:
    /// absolute positioning (CHA/HPA/VPA), ECH, the ICH/DCH and IL/DL
    /// editing pairs and DECSTBM, and it erases with the background of the
    /// current pen. It has no SU/SD, REP, CHT or CBT.
    /// See `console_codes(4)` and `drivers/tty/vt/vt.c`.
    pub const fn linux() -> Self {
        Self::ECH
            .union(Self::ICH)
            .union(Self::DCH)
            .union(Self::IL_DL)
            .union(Self::CSR)
            .union(Self::BCE)
            .union(Self::CHA)
            .union(Self::HPA)
            .union(Self::VPA)
    }

    /// Return the GNU screen baseline, derived from
    /// `infocmp -x1 screen-256color`. screen multiplexes onto the
    /// host terminal and only re-advertises a conservative subset:
    /// no `BCE`, `ECH`, `REP`, `CHA`, or `CHT`.
    pub const fn screen() -> Self {
        Self::ICH
            .union(Self::DCH)
            .union(Self::CSR)
            .union(Self::SU_SD)
            .union(Self::IL_DL)
            .union(Self::HPA)
            .union(Self::VPA)
            .union(Self::CBT)
    }

    /// Return `self` with what a terminal's answers to
    /// [`Probe::query_capabilities`](crate::probe::Probe::query_capabilities)
    /// confirm added:
    ///
    /// - left and right margins when DECRQM recognizes mode 69;
    /// - rectangular editing when Primary DA lists `28` for a terminal that
    ///   carries it out;
    /// - horizontal scrolling when Primary DA lists `21`;
    /// - what the terminal XTVERSION names is known to take, from the
    ///   version that takes it. The terminal itself answers, through SSH as
    ///   well as beside it, and a multiplexer answers for its own panes, so
    ///   the name stands where the environment is only a hint. This is where
    ///   [`RESTYLE`](Self::RESTYLE) and [`SC_RC`](Self::SC_RC) come from.
    ///
    /// The answers add to `self`, a guess from the environment, except a
    /// name: a terminal that names itself takes what it is known to take in
    /// place of the guess, so an older version loses what a newer one
    /// gained. The flags of the host's line discipline ([`TABS`](Self::TABS),
    /// [`BS`](Self::BS), [`TAB_STOPS`](Self::TAB_STOPS) and
    /// [`ONLCR`](Self::ONLCR)) stay as they are. The result
    /// depends only on `self` and the answers, so applying newer answers to
    /// the same guess corrects older ones.
    #[must_use]
    pub fn with_probed(self, capabilities: &crate::probe::Capabilities) -> Self {
        use crate::ansi::mode::{Mode, ModeSetting};
        // Only a VT220-style reply, class 61 and up, lists capabilities.
        let listed = match capabilities.primary_device_attributes() {
            Some([Some(61..), listed @ ..]) => listed,
            _ => &[],
        };
        // Margins the renderer sets it must reset again.
        let margins = matches!(
            capabilities.mode(Mode::LEFT_RIGHT_MARGIN),
            Some(ModeSetting::Set | ModeSetting::Reset)
        );
        let confirmed = Self::none()
            .with_flag(Self::SLRM, margins)
            .with_flag(Self::RECT, Self::edits_rectangles(capabilities))
            .with_flag(Self::HSCROLL, listed.contains(&Some(21)));
        let guess = match capabilities.terminal_name().and_then(Self::named) {
            Some(named) => named | self.intersection(Self::HOST),
            None => self,
        };
        guess | confirmed
    }

    /// The flags of the host's line discipline, which no terminal answers
    /// for: raw mode and the caller set them.
    pub(crate) const HOST: Self = Self::TABS
        .union(Self::BS)
        .union(Self::TAB_STOPS)
        .union(Self::ONLCR);

    /// Whether the terminal that XTVERSION calls `name` resets its tab
    /// stops to one every eight columns for DECST8C (`CSI ? 5 W`): kitty
    /// from 0.47.1, and the terminals the environment vouches for
    /// otherwise.
    pub(crate) fn named_decst8c(name: &str) -> Option<bool> {
        let (head, version) = Self::name_and_version(name);
        match head.to_ascii_lowercase().as_str() {
            "kitty" => Some(version >= Some([0, 47, 1])),
            "ghostty" | "wezterm" => Some(true),
            _ => None,
        }
    }

    /// The family and the release XTVERSION gives in `name`, such as
    /// `kitty(0.39.0)`, `XTerm(390)` or `tmux 3.5a`: up to three numbers
    /// that follow the family in parentheses or after a space, a letter
    /// after the last allowed. Anything else names no release.
    fn name_and_version(name: &str) -> (&str, Option<[u32; 3]>) {
        let head = name.split(['(', ' ']).next().unwrap_or("");
        let rest = &name[head.len()..];
        let text = match rest.as_bytes().first() {
            Some(b'(') => rest[1..].strip_suffix(')'),
            Some(b' ') => Some(&rest[1..]),
            _ => None,
        };
        let version = text.and_then(|text| {
            // tmux names a build of its next release `next-3.6`.
            let text = text.strip_prefix("next-").unwrap_or(text);
            let text = text.trim_end_matches(|c: char| c.is_ascii_lowercase());
            let mut numbers = [0; 3];
            let mut parts = text.split('.');
            for (slot, part) in numbers.iter_mut().zip(parts.by_ref()) {
                if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                *slot = part.parse().ok()?;
            }
            parts.next().is_none().then_some(numbers)
        });
        (head, version)
    }

    /// Whether Primary DA lists rectangular editing (`28`) and the terminal
    /// carries it out.
    ///
    /// A terminal of class 64, a VT420, or above does. Below that, xterm
    /// lists `28` and ignores the sequences, and iTerm2 up to 3.6 copies to
    /// the wrong place. Windows Terminal, whose class is 61, and foot, which
    /// XTVERSION names, take them.
    fn edits_rectangles(capabilities: &crate::probe::Capabilities) -> bool {
        let Some([Some(class), listed @ ..]) = capabilities.primary_device_attributes() else {
            return false;
        };
        let foot = || {
            capabilities
                .terminal_name()
                .is_some_and(|name| name.starts_with("foot("))
        };
        listed.contains(&Some(28)) && (matches!(class, 61 | 64..) || foot())
    }

    /// What the terminal that XTVERSION calls `name` is known to take, such
    /// as `kitty(0.39.0)`, `XTerm(380)` or `tmux 3.5a`, or `None` for a
    /// name not known.
    ///
    /// Each entry follows that terminal's source. A terminal joins once its
    /// own has been read for every sequence granted. A release that comes
    /// in no form its family uses counts as the oldest.
    fn named(name: &str) -> Option<Self> {
        let (head, version) = Self::name_and_version(name);
        let version = version.unwrap_or_default();
        let known = Self::modern() | Self::SC_RC | Self::GRAPHICS;
        Some(match head.to_ascii_lowercase().as_str() {
            "kitty" => known | Self::RESTYLE | Self::SYNC_DCS,
            "foot" => known | Self::SYNC_DCS,
            "ghostty" | "wezterm" => known,
            // Its Primary DA lists nothing.
            "xterm.js" => known | Self::HSCROLL,
            // Patch 357 taught REP and DECFRA every graphic character.
            "xterm" => {
                let any = version >= [357, 0, 0];
                known.with_rep(any).with_flag(Self::FILL, any)
            }
            // tmux 3.5 taught REP the same.
            "tmux" => known.with_cht(false).with_rep(version >= [3, 5, 0]),
            _ => return None,
        })
    }

    /// Return `self` with hardware tab support (`TABS`) toggled.
    ///
    /// Disable when the
    /// receiving terminal is in cooked mode without `TAB0` set on
    /// `c_oflag` and `\t` would otherwise be expanded to spaces.
    ///
    /// A [`Program`](crate::program::Program) enables this on every raw-mode
    /// entry, since raw mode is what makes `\t` safe, so setting it here
    /// matters only when driving a renderer directly.
    #[must_use]
    pub const fn with_tabs(self, enabled: bool) -> Self {
        self.with_flag(Self::TABS, enabled)
    }

    /// Return `self` with backspace-character support (`BS`) toggled.
    ///
    /// Disable when the
    /// receiving terminal does not interpret `\x08` as cursor-left
    /// by one cell.
    ///
    /// A [`Program`](crate::program::Program) enables this on every raw-mode
    /// entry, since raw mode is what makes `\x08` safe, so setting it here
    /// matters only when driving a renderer directly.
    #[must_use]
    pub const fn with_bs(self, enabled: bool) -> Self {
        self.with_flag(Self::BS, enabled)
    }

    /// Return `self` with the `\n` → `\r\n` assumption (`ONLCR`)
    /// toggled.
    ///
    /// Enable when the terminal is in cooked mode with `ONLCR` set so a
    /// newline both advances a row and resets the column.
    ///
    /// A [`Program`](crate::program::Program) never sets this — raw mode
    /// clears `OPOST`, so `\n` carries no carriage return — but it never
    /// clears it either. It is yours to opt into and yours to keep.
    #[must_use]
    pub const fn with_onlcr(self, enabled: bool) -> Self {
        self.with_flag(Self::ONLCR, enabled)
    }

    /// Return `self` with erase-character (`ECH`) support toggled.
    #[must_use]
    pub const fn with_ech(self, enabled: bool) -> Self {
        self.with_flag(Self::ECH, enabled)
    }

    /// Return `self` with repeat-character (`REP`) support toggled.
    #[must_use]
    pub const fn with_rep(self, enabled: bool) -> Self {
        self.with_flag(Self::REP, enabled)
    }

    /// Return `self` with insert-character (`ICH`) support toggled.
    #[must_use]
    pub const fn with_ich(self, enabled: bool) -> Self {
        self.with_flag(Self::ICH, enabled)
    }

    /// Return `self` with delete-character (`DCH`) support toggled.
    #[must_use]
    pub const fn with_dch(self, enabled: bool) -> Self {
        self.with_flag(Self::DCH, enabled)
    }

    /// Return `self` with DECSTBM scroll-region (`CSR`) support toggled.
    #[must_use]
    pub const fn with_csr(self, enabled: bool) -> Self {
        self.with_flag(Self::CSR, enabled)
    }

    /// Return `self` with scroll-up/scroll-down (`SU_SD`) support toggled.
    #[must_use]
    pub const fn with_su_sd(self, enabled: bool) -> Self {
        self.with_flag(Self::SU_SD, enabled)
    }

    /// Return `self` with insert/delete-line (`IL_DL`) support toggled.
    #[must_use]
    pub const fn with_il_dl(self, enabled: bool) -> Self {
        self.with_flag(Self::IL_DL, enabled)
    }

    /// Return `self` with background-color-erase (`BCE`) support toggled.
    #[must_use]
    pub const fn with_bce(self, enabled: bool) -> Self {
        self.with_flag(Self::BCE, enabled)
    }

    /// Return `self` with cursor-horizontal-absolute (`CHA`) support toggled.
    #[must_use]
    pub const fn with_cha(self, enabled: bool) -> Self {
        self.with_flag(Self::CHA, enabled)
    }

    /// Return `self` with horizontal-position-absolute (`HPA`) support toggled.
    #[must_use]
    pub const fn with_hpa(self, enabled: bool) -> Self {
        self.with_flag(Self::HPA, enabled)
    }

    /// Return `self` with vertical-position-absolute (`VPA`) support toggled.
    #[must_use]
    pub const fn with_vpa(self, enabled: bool) -> Self {
        self.with_flag(Self::VPA, enabled)
    }

    /// Return `self` with cursor-backward-tab (`CBT`) support toggled.
    #[must_use]
    pub const fn with_cbt(self, enabled: bool) -> Self {
        self.with_flag(Self::CBT, enabled)
    }

    /// Return `self` with cursor-horizontal-tab (`CHT`) support toggled.
    #[must_use]
    pub const fn with_cht(self, enabled: bool) -> Self {
        self.with_flag(Self::CHT, enabled)
    }

    /// Const-friendly helper used by the `with_*` builders.
    const fn with_flag(self, flag: Self, enabled: bool) -> Self {
        if enabled {
            self.union(flag)
        } else {
            self.difference(flag)
        }
    }

    /// Derive an optimization set from a `TERM` value.
    ///
    /// # Parameters
    ///
    /// - `term`: terminal name, usually from `$TERM`.
    ///
    /// # Returns
    ///
    /// A baseline capability set for the terminal family. Unknown,
    /// empty, and `dumb` values return [`Self::none`].
    pub fn from_term(term: &str) -> Self {
        let head = term.split('-').next().unwrap_or("");
        // xterm-<vendor> reassignment when the vendor is a known modern
        // terminal advertising xterm compatibility.
        if head == "xterm"
            && let Some(rest) = term.strip_prefix("xterm-")
        {
            let vendor = rest.split('-').next().unwrap_or("");
            if matches!(vendor, "ghostty" | "kitty" | "rio") {
                return Self::modern();
            }
        }
        match head {
            "" | "dumb" => Self::none(),
            // Modern terminals that advertise the full xterm-era cap
            // set. Alacritty falls into this bucket too; the detector
            // uses the shared modern baseline rather than maintaining a
            // vendor-specific single-flag variant here.
            "alacritty" | "contour" | "foot" | "ghostty" | "kitty" | "rio" | "st" | "wezterm" => {
                Self::modern()
            }
            // tmux 3.8 ignores CHT; literal tabs still work.
            "tmux" => Self::modern().difference(Self::CHT),
            "xterm" => Self::xterm(),
            "screen" => Self::screen(),
            "linux" => Self::linux(),
            _ => Self::none(),
        }
    }

    /// Derive an optimization set from an [`Env`].
    ///
    /// Routes `$TERM` through [`Self::from_term`] when it is set, and
    /// falls back to [`Self::default`] when `$TERM` is unset entirely.
    /// This keeps callers with no environment information (CI harnesses,
    /// embedded sinks, tests) on the xterm baseline rather than
    /// collapsing to [`Self::none`]. SSH and multiplexers use a conservative
    /// subset and disable optional edits entirely if `TERM` is missing.
    pub fn from_env(env: &dyn Env) -> Self {
        let term = env.get("TERM");
        let baseline = term.as_deref().map_or_else(Self::default, Self::from_term);
        if Self::relayed(env) {
            // A multiplexer can inherit the outer emulator's identity.
            // Keep safe edits while declining assumptions about erase
            // colors, tab stops and repetition on the intervening hop.
            if term.is_none() {
                return Self::none();
            }
            return baseline.difference(Self::REP | Self::BCE | Self::CHT | Self::CBT);
        }
        baseline
    }

    /// Whether environment hints may belong to another end of a relay.
    pub fn relayed(env: &dyn Env) -> bool {
        ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY", "TMUX", "STY"]
            .iter()
            .any(|key| env.has(key))
            || env.get("TERM").is_some_and(|term| {
                matches!(term.split(['-', '.']).next(), Some("tmux" | "screen"))
            })
    }

    /// Report whether `env` names a terminal known to implement DECST8C,
    /// the `ESC [ ? 5 W` sequence that resets tab stops to one every
    /// eight columns in a single, cursor-safe write.
    ///
    /// The allowlist covers Ghostty, Rio, Alacritty, iTerm2, and Windows
    /// Terminal; kitty takes it from 0.47.1, which only its XTVERSION reply
    /// tells (see [`named_decst8c`](Self::named_decst8c)). Terminals
    /// outside it fall back to the portable
    /// TBC-then-HTS reset, so a false negative only costs a few extra
    /// bytes, never correctness. This inspects the environment only and
    /// never probes the terminal. tmux and GNU Screen use the portable
    /// reset even when they inherit an outer terminal's environment.
    pub(crate) fn supports_decst8c(env: &dyn Env) -> bool {
        let term = env.get("TERM");
        if Self::relayed(env) {
            return false;
        }
        // Windows Terminal announces itself with a session token rather
        // than through $TERM.
        if env.has("WT_SESSION") {
            return true;
        }
        // Alacritty and iTerm2 export a session/window id that survives
        // login shells rewriting $TERM. kitty's names no release, and kitty
        // takes DECST8C only from 0.47.1: its XTVERSION reply says.
        if env.has("ALACRITTY_WINDOW_ID") || env.has("ITERM_SESSION_ID") {
            return true;
        }
        // iTerm2 sets $LC_TERMINAL, which also propagates across ssh.
        if env
            .get("LC_TERMINAL")
            .is_some_and(|t| t.eq_ignore_ascii_case("iterm2"))
        {
            return true;
        }
        // $TERM_PROGRAM outlives some xterm-compatible $TERM rewrites.
        if let Some(program) = env.get("TERM_PROGRAM")
            && matches!(
                program.to_ascii_lowercase().as_str(),
                "ghostty" | "rio" | "iterm.app"
            )
        {
            return true;
        }
        let Some(term) = term else {
            return false;
        };
        // Match the bare vendor head and the xterm-<vendor> promotion
        // form, mirroring how `from_term` resolves these terminals.
        let head = term.split('-').next().unwrap_or("");
        if matches!(head, "alacritty" | "ghostty" | "rio") {
            return true;
        }
        if let Some(rest) = term.strip_prefix("xterm-") {
            let vendor = rest.split('-').next().unwrap_or("");
            return matches!(vendor, "ghostty" | "rio");
        }
        false
    }
}

#[cfg(test)]
mod tests {
    /// The host-dependent flags, as a test-local group: the public API
    /// deliberately has no name for them, since `Screen` grants `TABS`
    /// and `BS` but leaves `ONLCR` alone.
    const LINE_DISCIPLINE: Optimizations = Optimizations::TABS
        .union(Optimizations::BS)
        .union(Optimizations::TAB_STOPS)
        .union(Optimizations::ONLCR);

    use super::*;
    use crate::terminal::EnvList;

    fn env_with(pairs: &[(&str, &str)]) -> EnvList {
        EnvList::from_pairs(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())))
    }

    #[test]
    fn rectangular_editing_takes_a_terminal_that_carries_it_out() {
        use crate::event::Event;
        use crate::probe::Capabilities;

        for (name, class, taken) in [
            (None, 64, true),
            (None, 65, true),
            (Some("XTerm(390)"), 64, true),
            (Some("XTerm(390)"), 63, false),
            (Some("iTerm2 3.6.0"), 62, false),
            (None, 62, false),
            (None, 61, true),
            (Some("foot(1.22.3)"), 62, true),
            (None, 1, false),
        ] {
            let mut caps = Capabilities::default();
            if let Some(name) = name {
                caps.record(&Event::TerminalName(name.into()));
            }
            caps.record(&Event::PrimaryDeviceAttributes(vec![Some(class), Some(28)]));
            let flags = Optimizations::none().with_probed(&caps);
            let rect = flags.contains(Optimizations::RECT);
            assert_eq!(rect, taken, "{name:?} class {class}");
        }
    }

    #[test]
    fn a_named_terminal_adds_what_its_version_takes() {
        use crate::event::Event;
        use crate::probe::Capabilities;

        let modern = Optimizations::modern() | Optimizations::SC_RC | Optimizations::GRAPHICS;
        let tmux = modern.with_cht(false);
        for (name, takes) in [
            (
                "kitty(0.39.0)",
                modern | Optimizations::RESTYLE | Optimizations::SYNC_DCS,
            ),
            ("ghostty 1.2.0", modern),
            ("foot(1.22.3)", modern | Optimizations::SYNC_DCS),
            ("WezTerm 20240203-110809-5046fc22", modern),
            ("xterm.js(5.6.0)", modern | Optimizations::HSCROLL),
            ("XTerm(380)", modern | Optimizations::FILL),
            ("XTerm(356)", modern.with_rep(false)),
            ("XTerm", modern.with_rep(false)),
            ("tmux 3.5a", tmux),
            ("tmux next-3.10", tmux),
            ("tmux 3.4", tmux.with_rep(false)),
            ("tmux master", tmux.with_rep(false)),
            // Numbers in no form the family uses name no release.
            ("XTerm(build 390 experimental)", modern.with_rep(false)),
            ("tmux build-2026", tmux.with_rep(false)),
            ("kittyish 1.0", Optimizations::none()),
            ("", Optimizations::none()),
        ] {
            let mut caps = Capabilities::default();
            caps.record(&Event::TerminalName(name.into()));
            let base = Optimizations::none().with_tabs(true);
            assert_eq!(base.with_probed(&caps), base | takes, "{name}");
        }
    }

    /// A name takes the place of what the environment guessed, so an older
    /// release loses what the guess gave it; margins count only where the
    /// terminal can reset them.
    #[test]
    fn answers_correct_the_environment() {
        use crate::ansi::mode::{Mode, ModeSetting};
        use crate::event::Event;
        use crate::probe::Capabilities;
        let mut caps = Capabilities::default();
        caps.record(&Event::TerminalName("tmux 3.4".into()));
        let guess = Optimizations::from_term("tmux-256color");
        assert!(guess.contains(Optimizations::REP));
        assert!(!guess.with_probed(&caps).contains(Optimizations::REP));
        for (setting, margins) in [
            (ModeSetting::Reset, true),
            (ModeSetting::Set, true),
            (ModeSetting::PermanentlySet, false),
            (ModeSetting::PermanentlyReset, false),
        ] {
            let mut caps = Capabilities::default();
            caps.record(&Event::ModeReport {
                mode: Mode::LEFT_RIGHT_MARGIN,
                setting,
            });
            let probed = Optimizations::none().with_probed(&caps);
            assert_eq!(probed.contains(Optimizations::SLRM), margins, "{setting:?}");
        }
    }

    #[test]
    fn supports_decst8c_matches_allowlisted_terms() {
        for term in ["alacritty", "ghostty", "rio", "xterm-ghostty"] {
            assert!(
                Optimizations::supports_decst8c(&env_with(&[("TERM", term)])),
                "expected DECST8C support for TERM={term}",
            );
        }
    }

    #[test]
    fn supports_decst8c_rejects_plain_xterm_and_unknown() {
        for term in [
            "xterm-256color",
            "screen-256color",
            "tmux",
            "vt100",
            "dumb",
            "",
        ] {
            assert!(
                !Optimizations::supports_decst8c(&env_with(&[("TERM", term)])),
                "did not expect DECST8C support for TERM={term}",
            );
        }
    }

    #[test]
    fn supports_decst8c_rejects_multiplexers_with_outer_terminal_hints() {
        for pairs in [
            [("TERM", "tmux"), ("WT_SESSION", "abc")],
            [("TERM", "tmux-256color"), ("KITTY_WINDOW_ID", "1")],
            [("TERM", "screen"), ("TERM_PROGRAM", "ghostty")],
            [("TERM", "screen-256color"), ("LC_TERMINAL", "iTerm2")],
            [
                ("TERM", "screen.xterm-256color"),
                ("ITERM_SESSION_ID", "w0t0p0:abc"),
            ],
            [
                ("TERM", "xterm-kitty"),
                ("TMUX", "/tmp/tmux-1000/default,123,0"),
            ],
            [("TERM", "alacritty"), ("STY", "123.session")],
            [
                ("ALACRITTY_WINDOW_ID", "1"),
                ("TMUX", "/tmp/tmux-1000/default,123,0"),
            ],
        ] {
            assert!(
                !Optimizations::supports_decst8c(&env_with(&pairs)),
                "multiplexer must use the portable tab reset: {pairs:?}",
            );
        }
    }

    #[test]
    fn supports_decst8c_detects_terminals_via_env_tokens() {
        // Windows Terminal and window-id exporters are recognized even when
        // $TERM is rewritten to a generic value.
        assert!(Optimizations::supports_decst8c(&env_with(&[
            ("TERM", "xterm-256color"),
            ("WT_SESSION", "abc"),
        ])));
        // kitty's names no release, and kitty takes it only from 0.47.1.
        assert!(!Optimizations::supports_decst8c(&env_with(&[
            ("TERM", "xterm-256color"),
            ("KITTY_WINDOW_ID", "1"),
        ])));
        assert_eq!(Optimizations::named_decst8c("kitty(0.39.0)"), Some(false));
        assert_eq!(Optimizations::named_decst8c("kitty(0.47.1)"), Some(true));
        assert_eq!(Optimizations::named_decst8c("XTerm(390)"), None);
        assert!(Optimizations::supports_decst8c(&env_with(&[
            ("TERM", "xterm-256color"),
            ("ALACRITTY_WINDOW_ID", "1"),
        ])));
        assert!(Optimizations::supports_decst8c(&env_with(&[
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "ghostty"),
        ])));
        // iTerm2 keeps $TERM generic and identifies itself through its own
        // tokens, including $LC_TERMINAL which survives ssh.
        assert!(Optimizations::supports_decst8c(&env_with(&[
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "iTerm.app"),
        ])));
        assert!(Optimizations::supports_decst8c(&env_with(&[
            ("TERM", "xterm-256color"),
            ("ITERM_SESSION_ID", "w0t0p0:abc"),
        ])));
        assert!(Optimizations::supports_decst8c(&env_with(&[
            ("TERM", "xterm-256color"),
            ("LC_TERMINAL", "iTerm2"),
        ])));
    }

    #[test]
    fn default_is_xterm() {
        assert_eq!(Optimizations::default(), Optimizations::xterm());
    }

    #[test]
    fn none_disables_escape_caps_only() {
        let o = Optimizations::none();
        // The line discipline is not a $TERM question; `Screen::init`
        // grants TABS and BS once raw mode has settled it instead.
        assert!(o.is_empty());
    }

    #[test]
    fn modern_enables_every_escape_cap() {
        // What many modern terminals lack is left to probing.
        let probed = Optimizations::SLRM
            | Optimizations::RECT
            | Optimizations::RESTYLE
            | Optimizations::SC_RC
            | Optimizations::HSCROLL
            | Optimizations::FILL
            | Optimizations::GRAPHICS
            | Optimizations::SYNC_DCS;
        let o = Optimizations::modern();
        assert_eq!(o, Optimizations::all().difference(LINE_DISCIPLINE | probed));
    }

    #[test]
    fn xterm_drops_hpa_cht_rep() {
        let o = Optimizations::xterm();
        let expected = Optimizations::modern()
            .difference(Optimizations::HPA | Optimizations::CHT | Optimizations::REP);
        assert_eq!(o, expected);
    }

    #[test]
    fn vt100_predates_xterm_extensions() {
        let o = Optimizations::vt100();
        // No xterm-era absolute positioning or extensions.
        let missing = Optimizations::CHA
            | Optimizations::HPA
            | Optimizations::VPA
            | Optimizations::ECH
            | Optimizations::REP
            | Optimizations::SU_SD
            | Optimizations::BCE
            | Optimizations::CBT
            | Optimizations::CHT;
        assert!(!o.intersects(missing));
        // VT100 era margins + VT102 editing pairs.
        let present =
            Optimizations::CSR | Optimizations::ICH | Optimizations::DCH | Optimizations::IL_DL;
        assert!(o.contains(present));
    }

    #[test]
    fn linux_matches_console_codes_4() {
        let o = Optimizations::linux();
        let present = Optimizations::ECH
            | Optimizations::ICH
            | Optimizations::DCH
            | Optimizations::IL_DL
            | Optimizations::CSR
            | Optimizations::BCE
            | Optimizations::CHA
            | Optimizations::HPA
            | Optimizations::VPA;
        assert_eq!(o, present);
    }

    #[test]
    fn screen_matches_infocmp_x1_screen_256color() {
        let o = Optimizations::screen();
        let present = Optimizations::ICH
            | Optimizations::DCH
            | Optimizations::CSR
            | Optimizations::SU_SD
            | Optimizations::IL_DL
            | Optimizations::HPA
            | Optimizations::VPA
            | Optimizations::CBT;
        assert_eq!(o, present);
    }

    /// No `$TERM` baseline may carry a line-discipline flag. `\t`,
    /// `\x08`, and `\n` behave according to the host's output
    /// processing, which `$TERM` cannot describe; `Screen::init` enables
    /// `TABS` and `BS` once raw mode has disabled that processing, and
    /// leaves `ONLCR` to the caller.
    #[test]
    fn no_baseline_carries_line_discipline_flags() {
        let o = Optimizations::vt100();
        assert!(
            !o.intersects(LINE_DISCIPLINE),
            "vt100 baseline must not assume the line discipline: {o:?}"
        );
    }

    /// Every `$TERM` the detector recognizes routes to one of the
    /// baselines above, so none of them may carry the flags either.
    #[test]
    fn no_term_carries_line_discipline_flags() {
        let line_discipline = LINE_DISCIPLINE;
        for term in [
            "alacritty",
            "contour",
            "foot",
            "ghostty",
            "kitty",
            "rio",
            "st",
            "tmux",
            "tmux-256color",
            "wezterm",
            "xterm",
            "xterm-256color",
            "screen",
            "vt100",
        ] {
            let o = Optimizations::from_term(term);
            assert!(
                !o.intersects(line_discipline),
                "{term} must not assume the line discipline: {o:?}"
            );
        }
    }

    #[test]
    fn from_term_kitty() {
        let o = Optimizations::from_term("kitty");
        assert!(o.contains(Optimizations::REP | Optimizations::HPA | Optimizations::VPA));
    }

    #[test]
    fn from_term_xterm_excludes_hpa_cht_rep() {
        let o = Optimizations::from_term("xterm-256color");
        assert!(!o.contains(Optimizations::HPA));
        assert!(!o.contains(Optimizations::CHT));
        assert!(!o.contains(Optimizations::REP));
        assert!(o.contains(Optimizations::CHA));
    }

    #[test]
    fn from_term_xterm_kitty_promotes() {
        let o = Optimizations::from_term("xterm-kitty");
        assert!(o.contains(Optimizations::HPA | Optimizations::REP));
    }

    #[test]
    fn from_term_xterm_ghostty_promotes() {
        let o = Optimizations::from_term("xterm-ghostty");
        assert!(o.contains(Optimizations::HPA | Optimizations::REP));
    }

    #[test]
    fn from_term_xterm_rio_promotes() {
        let o = Optimizations::from_term("xterm-rio");
        assert!(o.contains(Optimizations::HPA | Optimizations::REP));
    }

    #[test]
    fn from_term_linux_console() {
        assert_eq!(Optimizations::from_term("linux"), Optimizations::linux());
    }

    #[test]
    fn from_term_dumb_is_none() {
        assert_eq!(Optimizations::from_term("dumb"), Optimizations::none());
    }

    #[test]
    fn from_term_empty_is_none() {
        assert_eq!(Optimizations::from_term(""), Optimizations::none());
    }

    #[test]
    fn from_term_unknown_falls_back_to_none() {
        assert_eq!(
            Optimizations::from_term("madeupterm-256color"),
            Optimizations::none(),
        );
    }

    #[test]
    fn alacritty_term_has_explicit_caps() {
        let o = Optimizations::from_term("alacritty");
        assert!(o.contains(Optimizations::CHA | Optimizations::ECH | Optimizations::REP));
    }

    #[test]
    fn screen_term_uses_screen_profile() {
        for term in ["screen", "screen-256color"] {
            assert_eq!(Optimizations::from_term(term), Optimizations::screen());
        }
    }

    #[test]
    fn tmux_term_excludes_cht() {
        for term in ["tmux", "tmux-256color"] {
            assert_eq!(
                Optimizations::from_term(term),
                Optimizations::modern().difference(Optimizations::CHT),
                "TERM={term}",
            );
        }
    }

    #[test]
    fn from_term_modern_families_all_enable_rep() {
        for term in [
            "contour",
            "foot",
            "ghostty",
            "rio",
            "st",
            "tmux",
            "wezterm",
            "alacritty",
        ] {
            let o = Optimizations::from_term(term);
            assert!(
                o.contains(Optimizations::REP | Optimizations::HPA),
                "{term} should enable REP and HPA"
            );
        }
    }

    #[test]
    fn with_tabs_toggles_tabs() {
        let on = Optimizations::none().with_tabs(true);
        let off = Optimizations::none().with_tabs(false);
        assert!(on.contains(Optimizations::TABS));
        assert!(!off.contains(Optimizations::TABS));
    }

    #[test]
    fn with_bs_toggles_bs() {
        let on = Optimizations::none().with_bs(true);
        let off = Optimizations::none().with_bs(false);
        assert!(on.contains(Optimizations::BS));
        assert!(!off.contains(Optimizations::BS));
    }

    #[test]
    fn with_onlcr_toggles_onlcr() {
        let on = Optimizations::none().with_onlcr(true);
        let off = Optimizations::modern().with_onlcr(false);
        assert!(on.contains(Optimizations::ONLCR));
        assert!(!off.contains(Optimizations::ONLCR));
    }

    #[test]
    fn with_builders_compose() {
        let o = Optimizations::xterm()
            .with_rep(true)
            .with_hpa(true)
            .with_cha(false);
        assert!(o.contains(Optimizations::REP | Optimizations::HPA));
        assert!(!o.contains(Optimizations::CHA));
    }

    #[test]
    fn from_env_uses_term_when_set() {
        let env = EnvList::from_pairs([("TERM", "xterm-kitty")]);
        assert_eq!(Optimizations::from_env(&env), Optimizations::modern());
    }

    #[test]
    fn from_env_dumb_collapses_to_none() {
        let env = EnvList::from_pairs([("TERM", "dumb")]);
        assert_eq!(Optimizations::from_env(&env), Optimizations::none());
    }

    #[test]
    fn from_env_empty_term_collapses_to_none() {
        let env = EnvList::from_pairs([("TERM", "")]);
        assert_eq!(Optimizations::from_env(&env), Optimizations::none());
    }

    #[test]
    fn from_env_missing_term_falls_back_to_default() {
        let env = EnvList::new();
        assert_eq!(Optimizations::from_env(&env), Optimizations::default());
    }

    #[test]
    fn with_builders_are_idempotent() {
        let a = Optimizations::modern().with_tabs(true).with_tabs(true);
        let b = Optimizations::modern().with_tabs(true);
        assert_eq!(a, b);
        let c = Optimizations::modern().with_rep(false).with_rep(false);
        let d = Optimizations::modern().with_rep(false);
        assert_eq!(c, d);
    }
}
