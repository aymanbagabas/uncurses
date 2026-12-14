//! Terminal color profile detection and color downsampling.
//!
//! ## Detection inputs
//!
//! Detection combines TTY state with environment variables and `TERM`
//! heuristics:
//!
//! * Non-TTY output is [`Profile::Disabled`] unless `TTY_FORCE` or
//!   `CLICOLOR_FORCE` or `FORCE_COLOR` is set.
//! * `FORCE_COLOR` takes precedence over `NO_COLOR` and `CLICOLOR_FORCE`.
//!   `0` and `false` disable color; `2` forces at least [`Profile::Ansi256`];
//!   `3` selects [`Profile::TrueColor`]; all other values force at least
//!   [`Profile::Ansi`].
//! * Without `FORCE_COLOR`, `NO_COLOR` clamps a TTY to [`Profile::Ascii`]:
//!   colors are disabled, but text decoration may still be emitted.
//! * `CLICOLOR_FORCE` forces at least [`Profile::Ansi`] and can still be
//!   upgraded by other environment evidence.
//! * `CLICOLOR` bumps a non-dumb TTY to at least [`Profile::Ansi`].
//! * `COLORTERM=truecolor|24bit|yes|true` upgrades to [`Profile::TrueColor`],
//!   except inside `screen`.
//! * `TERM_PROGRAM=Apple_Terminal` with major
//!   `TERM_PROGRAM_VERSION >= 470` upgrades to [`Profile::TrueColor`], unless
//!   `TERM` starts with `screen`.
//! * `TERM=dumb` starts as [`Profile::Disabled`]; `*-256color` upgrades to
//!   [`Profile::Ansi256`]; `*-direct` upgrades to [`Profile::TrueColor`];
//!   selected known true-color terminal names are recognized by substring.
//! * `WT_SESSION`, `GOOGLE_CLOUD_SHELL`, and `CI` upgrade to
//!   [`Profile::TrueColor`].
//!
//! ## Downsampling
//!
//! [`Profile::convert`] maps any [`Color`] into the best representation this
//! profile should emit:
//!
//! ```text
//! TrueColor ─────────► Some(original Color)
//! Ansi256   ─────────► Some(nearest Color::Indexed(_))
//! Ansi      ─────────► Some(nearest named Color)
//! Ascii     ─┐
//! Disabled  ─┴──────► None
//! ```

use super::Color;
use crate::terminal::{Env, ProcessEnv, is_apple_terminal};

/// Terminal color capability profile.
///
/// Profiles are ordered by increasing capability:
/// `Disabled < Ascii < Ansi < Ansi256 < TrueColor`. Use this ordering when
/// clamping or choosing the maximum capability discovered from multiple
/// sources.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Profile {
    /// No styling output at all.
    ///
    /// Used for non-TTY output and terminals that should not receive escape
    /// sequences. Color conversion returns `None`; callers that convert whole
    /// styles drop colors, attributes, and underline state.
    /// Renderers and surface encoders also suppress hyperlinks.
    Disabled,
    /// ASCII/no-color profile where text decoration is still allowed.
    ///
    /// Color conversion returns `None`, but higher-level style conversion may
    /// preserve non-color SGR attributes such as bold or underline.
    Ascii,
    /// Standard 16-color ANSI palette.
    ///
    /// Color conversion returns the nearest named [`Color`](super::Color)
    /// using weighted RGB distance against the xterm palette entries `0..=15`.
    Ansi,
    /// xterm 256-color palette.
    ///
    /// Color conversion returns the nearest
    /// [`Color::Indexed`](super::Color::Indexed), choosing between the 6×6×6
    /// color cube and grayscale ramp by weighted RGB distance.
    Ansi256,
    /// 24-bit true color.
    ///
    /// Color conversion returns the original [`Color`] unchanged.
    #[default]
    TrueColor,
}

impl Profile {
    /// Downsample a color to fit this profile.
    ///
    /// Returns `Some(color)` when this profile supports color output and
    /// `None` for [`Profile::Disabled`] or [`Profile::Ascii`]. `TrueColor`
    /// preserves the original value; `Ansi256` and `Ansi` resolve the input to
    /// RGB and quantize to the nearest supported palette.
    #[inline]
    pub fn convert(self, color: Color) -> Option<Color> {
        use super::convert::*;
        match self {
            Profile::Disabled | Profile::Ascii => None,
            Profile::Ansi => Some(rgb_to_ansi16(color.to_rgb())),
            Profile::Ansi256 => Some(rgb_to_ansi256(color.to_rgb())),
            Profile::TrueColor => Some(color),
        }
    }

    /// Detect the color profile from the current process environment.
    ///
    /// This assumes the output stream is a TTY. For explicit TTY state or
    /// deterministic tests, use [`Profile::detect_from`].
    pub fn detect() -> Self {
        Self::detect_from(&ProcessEnv, true)
    }

    /// Detect the color profile from an explicit environment.
    ///
    /// `is_tty` should be `true` if the output stream is a terminal. A false
    /// value clamps to [`Profile::Disabled`] unless `TTY_FORCE` makes the
    /// stream act like a TTY or `CLICOLOR_FORCE` or `FORCE_COLOR` forces color.
    /// A present `FORCE_COLOR` takes precedence over `NO_COLOR` and
    /// `CLICOLOR_FORCE`. Values `0` and `false` disable color; `2` sets a
    /// minimum of [`Profile::Ansi256`], and `3` selects
    /// [`Profile::TrueColor`]. Any other present value sets a minimum of
    /// [`Profile::Ansi`]. `TERM=dumb` and, on non-Windows platforms, an empty
    /// `TERM` start as disabled before other forcing/upgrading rules are applied.
    pub fn detect_from(env: &dyn Env, is_tty: bool) -> Self {
        let is_tty = is_tty || is_truthy(env, "TTY_FORCE");
        let term = env.get("TERM").unwrap_or_default();

        // `env_color_profile` is responsible for translating the
        // environment to a profile, including the empty-or-`dumb` TERM
        // case: on Unix that means Disabled, on Windows it falls back
        // to a platform-specific probe (e.g. WT_SESSION → TrueColor)
        // because Windows shells routinely leave TERM unset. The only
        // unconditional clamp here is non-TTY output.
        let envp = env_color_profile(env, &term);
        if let Some(forced) = force_color_profile(env) {
            return if forced == Profile::Disabled {
                Profile::Disabled
            } else {
                envp.max(forced)
            };
        }

        let mut p = if !is_tty { Profile::Disabled } else { envp };

        // NO_COLOR: clamp to Ascii (decoration still allowed). The spec is
        // presence-based, not boolean: any non-empty value disables color,
        // including `0` and `false`. `has` is exactly that test.
        if env.has("NO_COLOR") && is_tty {
            if p > Profile::Ascii {
                p = Profile::Ascii;
            }
            return p;
        }

        // CLICOLOR_FORCE: at least Ansi, take max of env-derived.
        if is_truthy(env, "CLICOLOR_FORCE") {
            if p < Profile::Ansi {
                p = Profile::Ansi;
            }
            if envp > p {
                p = envp;
            }
            return p;
        }

        let is_dumb = term.is_empty() || term == DUMB_TERM;
        // CLICOLOR: bump non-dumb TTY to at least Ansi.
        if is_truthy(env, "CLICOLOR") && is_tty && !is_dumb && p < Profile::Ansi {
            p = Profile::Ansi;
        }

        p
    }
}

const DUMB_TERM: &str = "dumb";

/// Return the profile requested by `FORCE_COLOR`, if the variable is present.
fn force_color_profile(env: &dyn Env) -> Option<Profile> {
    env.get("FORCE_COLOR").map(|value| match value.as_str() {
        "0" | "false" => Profile::Disabled,
        "2" => Profile::Ansi256,
        "3" => Profile::TrueColor,
        _ => Profile::Ansi,
    })
}

/// Return whether an environment variable reads as a truthy boolean.
///
/// Accepts `1`, `t`, `T`, `TRUE`, `true`, and `True` — the values Go's
/// `strconv.ParseBool` reads as true. Anything else, including an empty or
/// absent value, is false.
fn is_truthy(env: &dyn Env, key: &str) -> bool {
    matches!(
        env.get(key).as_deref().unwrap_or_default(),
        "1" | "t" | "T" | "TRUE" | "true" | "True"
    )
}

/// Environment-driven profile inference. Knows nothing about TTY-ness.
fn env_color_profile(env: &dyn Env, term: &str) -> Profile {
    let mut p = if term == DUMB_TERM {
        // An explicit `dumb` terminal opts out of styling everywhere.
        Profile::Disabled
    } else if term.is_empty() {
        // On Windows, the lack of TERM is normal — Windows Terminal and
        // cmd.exe don't set it. Defer to a Windows-specific fallback when
        // we know we're on Windows; otherwise treat as Disabled.
        #[cfg(windows)]
        {
            windows_color_profile(env).unwrap_or(Profile::Disabled)
        }
        #[cfg(not(windows))]
        {
            let _ = env;
            Profile::Disabled
        }
    } else {
        Profile::Ansi
    };

    // Known-good terminals: full TrueColor.
    if KNOWN_TRUECOLOR_TERMS.iter().any(|t| term.contains(t)) {
        return Profile::TrueColor;
    }

    // Screen can inherit these variables from its outer Terminal.app, so
    // they do not establish whether the screen session supports true color.
    if !term.starts_with("screen") && apple_terminal_supports_truecolor(env) {
        return Profile::TrueColor;
    }

    if term.starts_with("tmux") || term.starts_with("screen") {
        if p < Profile::Ansi256 {
            p = Profile::Ansi256;
        }
    } else if term.starts_with("xterm") && p < Profile::Ansi {
        p = Profile::Ansi;
    }

    // Windows Terminal session variable — set even when TERM isn't.
    if env.has("WT_SESSION") {
        return Profile::TrueColor;
    }

    if is_truthy(env, "GOOGLE_CLOUD_SHELL") {
        return Profile::TrueColor;
    }

    // CI runners advertise themselves with CI=true and render ANSI
    // color in their logs even though TERM is usually unset or `dumb`.
    if is_truthy(env, "CI") {
        return Profile::TrueColor;
    }

    // Screen can inherit COLORTERM from its outer terminal, so it does not
    // establish the screen session's color support. Modern tmux (3.2+)
    // forwards COLORTERM to its panes.
    if colorterm_says_truecolor(env) && !term.starts_with("screen") {
        return Profile::TrueColor;
    }

    if term.ends_with("256color") && p < Profile::Ansi256 {
        p = Profile::Ansi256;
    }

    if term.ends_with("direct") {
        return Profile::TrueColor;
    }

    p
}

/// Terminals known to support TrueColor regardless of `TERM` suffix.
const KNOWN_TRUECOLOR_TERMS: &[&str] = &[
    "alacritty",
    "contour",
    "foot",
    "ghostty",
    "kitty",
    "rio",
    "st",
    "wezterm",
];

fn colorterm_says_truecolor(env: &dyn Env) -> bool {
    let v = env
        .get("COLORTERM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(v.as_str(), "truecolor" | "24bit" | "yes" | "true")
}

fn apple_terminal_supports_truecolor(env: &dyn Env) -> bool {
    if !is_apple_terminal(env) {
        return false;
    }
    env.get("TERM_PROGRAM_VERSION")
        .and_then(|version| {
            version
                .split('.')
                .next()
                .and_then(|major| major.trim().parse::<u32>().ok())
        })
        .is_some_and(|major| major >= 470)
}

#[cfg(windows)]
fn windows_color_profile(env: &dyn Env) -> Option<Profile> {
    // Windows 10+ conhost and Windows Terminal both support virtual
    // terminal sequences. WT_SESSION pins TrueColor; otherwise assume
    // ANSI256 (conhost's legacy floor) — TrueColor support arrived in
    // build 14931 and is universally available on supported Windows
    // versions, but we stay conservative without further probing.
    if env.has("WT_SESSION") {
        return Some(Profile::TrueColor);
    }
    Some(Profile::Ansi256)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::EnvList;

    fn env(pairs: &[(&str, &str)]) -> EnvList {
        EnvList::from_pairs(pairs.iter().map(|(k, v)| (*k, *v)))
    }

    #[test]
    fn default_is_truecolor() {
        assert_eq!(Profile::default(), Profile::TrueColor);
    }

    #[test]
    fn ordering_is_capability_ascending() {
        assert!(Profile::Disabled < Profile::Ascii);
        assert!(Profile::Ascii < Profile::Ansi);
        assert!(Profile::Ansi < Profile::Ansi256);
        assert!(Profile::Ansi256 < Profile::TrueColor);
    }

    #[test]
    fn no_tty_clamps_to_notty() {
        let e = env(&[("TERM", "xterm-256color")]);
        assert_eq!(Profile::detect_from(&e, false), Profile::Disabled);
    }

    #[test]
    fn force_color_values_select_profiles_off_tty() {
        for (value, expected) in [
            ("0", Profile::Disabled),
            ("false", Profile::Disabled),
            ("", Profile::Ansi),
            ("1", Profile::Ansi),
            ("true", Profile::Ansi),
            ("2", Profile::Ansi256),
            ("3", Profile::TrueColor),
            ("4", Profile::Ansi),
            ("unexpected", Profile::Ansi),
        ] {
            let e = env(&[("TERM", "dumb"), ("FORCE_COLOR", value)]);
            assert_eq!(
                Profile::detect_from(&e, false),
                expected,
                "FORCE_COLOR={value:?}"
            );
        }
    }

    #[test]
    fn force_color_is_a_floor_for_detected_profiles() {
        let e = env(&[("TERM", "xterm-256color"), ("FORCE_COLOR", "1")]);
        assert_eq!(Profile::detect_from(&e, true), Profile::Ansi256);

        let e = env(&[
            ("TERM", "xterm"),
            ("COLORTERM", "truecolor"),
            ("FORCE_COLOR", "2"),
        ]);
        assert_eq!(Profile::detect_from(&e, true), Profile::TrueColor);
    }

    #[test]
    fn force_color_takes_precedence_over_no_color_and_clicolor_force() {
        let e = env(&[
            ("TERM", "xterm-256color"),
            ("NO_COLOR", "1"),
            ("FORCE_COLOR", "2"),
        ]);
        assert_eq!(Profile::detect_from(&e, true), Profile::Ansi256);

        let e = env(&[
            ("TERM", "xterm-256color"),
            ("NO_COLOR", "1"),
            ("CLICOLOR_FORCE", "1"),
            ("FORCE_COLOR", "0"),
        ]);
        assert_eq!(Profile::detect_from(&e, true), Profile::Disabled);
    }

    #[test]
    fn dumb_term_is_notty() {
        let e = env(&[("TERM", "dumb")]);
        assert_eq!(Profile::detect_from(&e, true), Profile::Disabled);
    }

    /// NO_COLOR is presence-based: any non-empty value disables color,
    /// however little it reads as a boolean. Only an absent or empty value
    /// leaves color on.
    #[test]
    fn no_color_clamps_for_any_non_empty_value() {
        for v in ["1", "0", "false", "no", "yes", "please", " "] {
            let e = env(&[("TERM", "xterm-256color"), ("NO_COLOR", v)]);
            assert_eq!(
                Profile::detect_from(&e, true),
                Profile::Ascii,
                "NO_COLOR={v:?} should disable color"
            );
        }
        let e = env(&[("TERM", "xterm-256color"), ("NO_COLOR", "")]);
        assert!(Profile::detect_from(&e, true) > Profile::Ascii);
    }

    #[test]
    fn no_color_does_not_apply_off_tty() {
        // off-tty + no_color: still Disabled (no_color clamp only applies when isatty).
        let e = env(&[("TERM", "xterm-256color"), ("NO_COLOR", "1")]);
        assert_eq!(Profile::detect_from(&e, false), Profile::Disabled);
    }

    #[test]
    fn clicolor_force_overrides_notty() {
        let e = env(&[("TERM", "dumb"), ("CLICOLOR_FORCE", "1")]);
        // CLICOLOR_FORCE guarantees at least Ansi; the platform/env floor may
        // be higher (e.g. Ansi256 on Windows conhost).
        assert!(Profile::detect_from(&e, true) >= Profile::Ansi);
    }

    #[test]
    fn clicolor_preserves_screen_ansi256_on_tty() {
        let e = env(&[("CLICOLOR", "1"), ("TERM", "screen")]);
        let p = Profile::detect_from(&e, true);
        assert_eq!(p, Profile::Ansi256);
    }

    #[test]
    fn colorterm_truecolor_upgrades() {
        let e = env(&[("TERM", "xterm"), ("COLORTERM", "truecolor")]);
        assert_eq!(Profile::detect_from(&e, true), Profile::TrueColor);
    }

    #[test]
    fn colorterm_24bit_upgrades() {
        let e = env(&[("TERM", "xterm"), ("COLORTERM", "24bit")]);
        assert_eq!(Profile::detect_from(&e, true), Profile::TrueColor);
    }

    #[test]
    fn colorterm_does_not_upgrade_inside_screen() {
        let e = env(&[("TERM", "screen-256color"), ("COLORTERM", "truecolor")]);
        let p = Profile::detect_from(&e, true);
        assert!(p < Profile::TrueColor);
    }

    #[test]
    fn colorterm_upgrades_inside_tmux() {
        let e = env(&[("TERM", "tmux-256color"), ("COLORTERM", "truecolor")]);
        // Modern tmux forwards COLORTERM, so the upgrade applies.
        assert_eq!(Profile::detect_from(&e, true), Profile::TrueColor);
    }

    #[test]
    fn apple_terminal_version_upgrades_to_truecolor() {
        for (version, expected) in [
            ("469", Profile::Ansi256),
            ("470", Profile::TrueColor),
            ("470.1", Profile::TrueColor),
            ("invalid", Profile::Ansi256),
        ] {
            let e = env(&[
                ("TERM", "xterm-256color"),
                ("TERM_PROGRAM", "Apple_Terminal"),
                ("TERM_PROGRAM_VERSION", version),
            ]);
            assert_eq!(Profile::detect_from(&e, true), expected, "{version}");
        }
    }

    #[test]
    fn apple_terminal_hint_respects_screen_terminal_type() {
        for (term, expected) in [
            ("screen-256color", Profile::Ansi256),
            ("screen", Profile::Ansi256),
            ("screen-direct", Profile::TrueColor),
        ] {
            let e = env(&[
                ("TERM", term),
                ("TERM_PROGRAM", "Apple_Terminal"),
                ("TERM_PROGRAM_VERSION", "470"),
            ]);
            assert_eq!(Profile::detect_from(&e, true), expected, "TERM={term}");
        }
    }

    #[test]
    fn apple_terminal_truecolor_respects_color_clamps() {
        let no_color = env(&[
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "Apple_Terminal"),
            ("TERM_PROGRAM_VERSION", "470"),
            ("NO_COLOR", "1"),
        ]);
        assert_eq!(Profile::detect_from(&no_color, true), Profile::Ascii);

        let not_tty = env(&[
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "Apple_Terminal"),
            ("TERM_PROGRAM_VERSION", "470"),
        ]);
        assert_eq!(Profile::detect_from(&not_tty, false), Profile::Disabled);
    }

    #[test]
    fn known_terminal_is_truecolor() {
        for name in [
            "alacritty",
            "wezterm",
            "ghostty",
            "kitty-direct",
            "xterm-kitty",
        ] {
            let e = env(&[("TERM", name)]);
            assert_eq!(
                Profile::detect_from(&e, true),
                Profile::TrueColor,
                "TERM={name} should detect as TrueColor",
            );
        }
    }

    #[test]
    fn term_256color_suffix_is_ansi256() {
        let e = env(&[("TERM", "xterm-256color")]);
        assert_eq!(Profile::detect_from(&e, true), Profile::Ansi256);
    }

    #[test]
    fn term_direct_suffix_is_truecolor() {
        let e = env(&[("TERM", "tmux-direct")]);
        assert_eq!(Profile::detect_from(&e, true), Profile::TrueColor);
    }

    #[test]
    fn screen_floor_is_ansi256() {
        let e = env(&[("TERM", "screen")]);
        assert_eq!(Profile::detect_from(&e, true), Profile::Ansi256);
    }

    #[test]
    fn tmux_floor_is_ansi256() {
        let e = env(&[("TERM", "tmux")]);
        assert_eq!(Profile::detect_from(&e, true), Profile::Ansi256);
    }

    #[test]
    fn wt_session_implies_truecolor() {
        let e = env(&[("TERM", "xterm"), ("WT_SESSION", "1234")]);
        assert_eq!(Profile::detect_from(&e, true), Profile::TrueColor);
    }

    #[cfg(windows)]
    #[test]
    fn wt_session_without_term_is_truecolor_on_windows() {
        // Windows shells (PowerShell, cmd, Windows Terminal) routinely
        // leave TERM unset. WT_SESSION must still pin TrueColor.
        let e = env(&[("WT_SESSION", "1234")]);
        assert_eq!(Profile::detect_from(&e, true), Profile::TrueColor);
    }

    #[cfg(windows)]
    #[test]
    fn empty_term_falls_back_to_ansi256_on_windows() {
        // Without WT_SESSION, conhost still supports VT sequences on
        // supported Windows versions; floor is Ansi256.
        let e = env(&[]);
        assert_eq!(Profile::detect_from(&e, true), Profile::Ansi256);
    }

    #[test]
    fn google_cloud_shell_implies_truecolor() {
        let e = env(&[("GOOGLE_CLOUD_SHELL", "true"), ("TERM", "xterm")]);
        assert_eq!(Profile::detect_from(&e, true), Profile::TrueColor);
    }

    #[test]
    fn ci_implies_truecolor() {
        let e = env(&[("CI", "true"), ("TERM", "dumb")]);
        assert_eq!(Profile::detect_from(&e, true), Profile::TrueColor);
    }

    #[test]
    fn xterm_plain_is_ansi() {
        let e = env(&[("TERM", "xterm")]);
        assert_eq!(Profile::detect_from(&e, true), Profile::Ansi);
    }

    #[test]
    fn env_bool_parses_truthy_values() {
        let cases = [
            ("1", true),
            ("0", false),
            ("true", true),
            ("True", true),
            ("TRUE", true),
            ("t", true),
            ("T", true),
            ("false", false),
            ("False", false),
            ("FALSE", false),
            ("", false),
            ("yes", false),
            ("garbage", false),
        ];
        for (v, want) in cases {
            let e = env(&[("X", v)]);
            assert_eq!(is_truthy(&e, "X"), want, "bool({v:?})");
        }
    }

    #[test]
    fn convert_to_each_profile() {
        let red = Color::Rgb(255, 0, 0);
        assert!(Profile::Disabled.convert(red).is_none());
        assert!(Profile::Ascii.convert(red).is_none());
        assert!(Profile::Ansi.convert(red).is_some());
        assert!(Profile::Ansi256.convert(red).is_some());
        assert_eq!(Profile::TrueColor.convert(red), Some(red));
    }
}
