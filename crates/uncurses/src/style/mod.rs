//! Visual text styles and terminal SGR output.
//!
//! ## Style as a value
//!
//! [`Style`] is a small, copyable visual value. It contains optional colors,
//! an [`UnderlineStyle`], and [`AttrFlags`]. Cells store their shared OSC 8
//! [`Link`] separately. Use [`crate::cell::Cell::set_link`] to attach a link.
//!
//! ## Open/close versus wrapped rendering
//!
//! The [`std::fmt::Display`] implementation for [`Style`] emits the opener: the
//! SGR sequence (`CSI ... m`). Following output remains in that style until another style
//! or reset is written.
//!
//! The alternate form (`{style:#}`) emits the matching SGR reset (`CSI m`).
//! Used together, `{style}` and `{style:#}` wrap a complete
//! span with a single style value. The SGR reset clears to defaults rather than
//! restoring a previously active style, so wrap each span independently:
//!
//! [`Link`] uses the same format syntax for OSC 8 hyperlinks:
//! `{link}` opens the link and `{link:#}` closes it. Hyperlink controls
//! preserve the visual style.
//!
//! ## Attributes and underline
//!
//! Boolean SGR attributes such as bold, italic, blinking, reverse video,
//! conceal, and strikethrough live in [`AttrFlags`]. Underlining is modeled
//! separately with [`UnderlineStyle`] because SGR supports multiple underline
//! shapes (`4`, `4:2`, `4:3`, `4:4`, `4:5`) and an independent underline
//! color.
//!
//! ## SGR encoding
//!
//! Style emission uses a single `CSI … m` sequence for all SGR state. Standard
//! foreground/background colors use `30`–`37`/`40`–`47`, bright colors use
//! `90`–`97`/`100`–`107`, indexed colors use `38;5;n`/`48;5;n`, true color
//! uses `38;2;r;g;b`/`48;2;r;g;b`, and underline color uses the colon
//! subparameter form (`58:5:n` or `58:2::r:g:b`).
//!
//! ```text
//! ESC [   1 ;   4:3  ;    38;2;255;128;0  ; 58:2::0:255:255     m
//! └─┬─┘ └─────────────── SGR parameters ─────────────────────┘ └┬┘
//!  CSI  attrs  underline   fg truecolor     ul color          final
//! ```
//!
//! ```rust
//! use uncurses::color::Color;
//! use uncurses::style::Style;
//!
//! // `{style}` writes the opener; `{style:#}` writes the matching closer.
//! let heading = Style::default().bold().fg(Color::Green);
//! println!("{heading}Hello{heading:#}");
//!
//! let emphasis = Style::default().underline();
//! println!("{emphasis}docs{emphasis:#}");
//! ```

pub(crate) mod diff;
mod parse;
pub(crate) mod sgr;

pub use diff::StyleDiff;
pub(crate) use parse::{read_style, read_style_groups};
#[cfg(test)]
pub(crate) use sgr::RESET;

use std::borrow::Borrow;
use std::io::{self, Write};

use bitflags::bitflags;

use crate::color::Color;

#[cfg(test)]
pub(crate) fn test_link(url: &str, params: &str) -> std::sync::Arc<Link> {
    std::sync::Arc::new(Link {
        url: url.into(),
        params: params.into(),
    })
}

/// A shared OSC 8 hyperlink target for a [`Cell`](crate::cell::Cell).
///
/// A link is used when styled text should also open a terminal hyperlink.
/// Cells store links behind an [`Arc`](std::sync::Arc) so many cells in
/// the same hyperlink span can share one allocation. The URL and parameter
/// string are emitted verbatim as `OSC 8 ; params ; url ST`; callers are
/// responsible for passing values that are appropriate for the target
/// terminal.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Link {
    /// Target URI written into the OSC 8 sequence.
    ///
    /// An empty URL clears the link through [`Cell::set_link`](crate::cell::Cell::set_link).
    pub url: String,
    /// OSC 8 parameter string written between the two semicolons.
    ///
    /// Use an empty string for no parameters, or terminal-supported
    /// `key=value` pairs such as `id=section`.
    pub params: String,
}

/// Render this link as OSC 8 escape sequences.
///
/// The default form (`{link}`) writes the parameters and URL verbatim.
/// An empty URL closes the current hyperlink.
/// The alternate form (`{link:#}`) closes the current hyperlink with empty
/// parameters and URL. It preserves the visual style and clears the link
/// rather than restoring a previous one.
///
/// ```
/// use uncurses::style::Link;
///
/// let link = Link {
///     url: "https://example.com".into(),
///     params: String::new(),
/// };
/// println!("{link}Example{link:#}");
/// ```
impl std::fmt::Display for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if f.alternate() {
            f.write_str("\x1b]8;;\x1b\\")
        } else {
            write!(f, "\x1b]8;{};{}\x1b\\", self.params, self.url)
        }
    }
}

bitflags! {
    /// Bitflags for SGR text attributes.
    ///
    /// These are the boolean attributes that can be combined freely on a
    /// [`Style`]. Underline shape is tracked separately by
    /// [`UnderlineStyle`], and colors are stored as [`Color`](crate::color::Color).
    /// Use [`Style::attrs`] when replacing the whole set, or the convenience
    /// builders such as [`Style::bold`] and [`Style::italic`] when adding one
    /// flag at a time.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct AttrFlags: u16 {
        /// Bold/intense text (`SGR 1`).
        ///
        /// Cleared together with [`FAINT`](Self::FAINT) by `SGR 22`.
        const BOLD          = 0b0000_0000_0001;
        /// Faint/decreased-intensity text (`SGR 2`).
        ///
        /// Cleared together with [`BOLD`](Self::BOLD) by `SGR 22`.
        const FAINT         = 0b0000_0000_0010;
        /// Italic text (`SGR 3`, cleared by `SGR 23`).
        const ITALIC        = 0b0000_0000_0100;
        /// Slow blinking text (`SGR 5`).
        ///
        /// Cleared together with [`RAPID_BLINK`](Self::RAPID_BLINK) by
        /// `SGR 25`.
        const SLOW_BLINK    = 0b0000_0000_1000;
        /// Rapid blinking text (`SGR 6`).
        ///
        /// Cleared together with [`SLOW_BLINK`](Self::SLOW_BLINK) by
        /// `SGR 25`.
        const RAPID_BLINK   = 0b0000_0001_0000;
        /// Reverse foreground and background (`SGR 7`, cleared by `SGR 27`).
        const REVERSE       = 0b0000_0010_0000;
        /// Concealed text (`SGR 8`, cleared by `SGR 28`).
        const CONCEAL       = 0b0000_0100_0000;
        /// Struck-through text (`SGR 9`, cleared by `SGR 29`).
        const STRIKETHROUGH = 0b0000_1000_0000;
    }
}

/// Underline shape encoded in SGR underline parameters.
///
/// Use [`Style::underline`] for the common single underline or
/// [`Style::underline_style`] to select an explicit shape. [`None`](Self::None)
/// means no underline; it emits no parameter when writing a full [`Style`] and
/// emits `SGR 24` when a diff needs to clear an existing underline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum UnderlineStyle {
    #[default]
    /// No underline.
    None = 0,
    /// Single underline (`SGR 4` or `4:1` when parsed).
    Single = 1,
    /// Double underline (`SGR 4:2`; `SGR 21` is parsed as this variant).
    Double = 2,
    /// Curly underline (`SGR 4:3`).
    Curly = 3,
    /// Dotted underline (`SGR 4:4`).
    Dotted = 4,
    /// Dashed underline (`SGR 4:5`).
    Dashed = 5,
}

/// A copyable visual terminal text style.
///
/// `Style` is the central value used by cells, text painters, and renderers.
/// It stores SGR state (foreground/background/underline colors, underline
/// shape, and attributes). Build styles with
/// the provided value-taking builders, then render with the
/// [`std::fmt::Display`] implementation: `{style}` writes the opener and
/// `{style:#}` writes the matching closer.
///
/// Cells store OSC 8 hyperlinks separately from their visual styles.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Style {
    /// Foreground/text color.
    ///
    /// `None` leaves the terminal's current/default foreground unchanged when
    /// writing a full style; diffs use `SGR 39` to clear a previous foreground.
    pub fg: Option<Color>,
    /// Background color.
    ///
    /// `None` leaves the terminal's current/default background unchanged when
    /// writing a full style; diffs use `SGR 49` to clear a previous background.
    pub bg: Option<Color>,
    /// Underline color.
    ///
    /// Encoded with SGR `58` when present. `None` means use the terminal's
    /// default underline color; diffs use `SGR 59` to clear a previous value.
    pub underline_color: Option<Color>,
    /// Underline shape.
    pub underline: UnderlineStyle,
    /// Boolean SGR text attributes.
    pub attrs: AttrFlags,
}

impl From<&Style> for Style {
    /// Copy a borrowed style into an owned one.
    ///
    /// This lets APIs that accept `impl Into<Style>` take a `&Style` without
    /// the caller writing `.clone()`. Owned styles convert for free via the
    /// blanket `From<Style> for Style`.
    fn from(style: &Style) -> Self {
        *style
    }
}

impl From<Option<Style>> for Style {
    /// Convert an optional style, mapping `None` to [`Style::EMPTY`].
    ///
    /// This lets APIs that accept `impl Into<Style>` take a bare `None` to mean
    /// "no styling", e.g. `surface.set_str(pos, text, None)`. `Some(style)`
    /// unwraps to the contained style.
    fn from(style: Option<Style>) -> Self {
        style.unwrap_or(Style::EMPTY)
    }
}

impl Style {
    /// Create an empty style.
    ///
    /// Equivalent to [`Style::default`] and [`Style::EMPTY`]: no colors,
    /// attributes, or underline. Chain the builder methods such as
    /// [`bold`](Self::bold) or [`fg`](Self::fg) to add settings.
    pub const fn new() -> Self {
        Self::EMPTY
    }

    /// Style with no colors, attributes, or underline.
    ///
    /// This is equivalent to [`Style::default()`]. Writing it as a style opener
    /// emits nothing, since the opener is additive; format any style with the
    /// alternate flag (`{style:#}`) to emit an explicit return to the terminal
    /// default.
    pub const EMPTY: Style = Style {
        fg: None,
        bg: None,
        underline_color: None,
        underline: UnderlineStyle::None,
        attrs: AttrFlags::empty(),
    };

    /// Return whether this style is entirely empty.
    ///
    /// Empty means no visual attributes or colors. This is
    /// equivalent to `*self == Style::EMPTY`.
    pub fn is_empty(&self) -> bool {
        self.is_sgr_empty()
    }

    /// Return whether this style has no SGR-relevant settings.
    ///
    /// Colors, attributes, underline shape, and underline color are checked.
    pub(crate) fn is_sgr_empty(&self) -> bool {
        // Bits no SGR names write nothing.
        self.fg.is_none()
            && self.bg.is_none()
            && self.underline_color.is_none()
            && self.underline == UnderlineStyle::None
            && self.attrs.bits() & sgr::KNOWN == 0
    }

    /// Inherit from `base`, returning `self` with its unset fields filled in.
    ///
    /// `self` takes precedence, like a child overriding inherited values: its
    /// foreground, background, underline color, and underline shape
    /// win wherever `self` sets them, and `base` only supplies a fallback for
    /// each field `self` leaves at its default. Attributes from both are
    /// combined. Inheriting from any `base` therefore never clears a field
    /// `self` already set, and inheriting from an empty `base` returns `self`
    /// unchanged.
    ///
    /// `base` is borrowed, so either an owned [`Style`] or a `&Style` may be
    /// passed without cloning.
    pub fn inherit(&self, base: impl Borrow<Style>) -> Style {
        let base = base.borrow();
        Style {
            fg: self.fg.or(base.fg),
            bg: self.bg.or(base.bg),
            underline_color: self.underline_color.or(base.underline_color),
            underline: if self.underline == UnderlineStyle::None {
                base.underline
            } else {
                self.underline
            },
            attrs: self.attrs | base.attrs,
        }
    }

    /// Add bold intensity and return the updated style.
    ///
    /// This sets [`AttrFlags::BOLD`] and leaves all other fields unchanged.
    pub fn bold(mut self) -> Self {
        self.attrs |= AttrFlags::BOLD;
        self
    }

    /// Add faint intensity and return the updated style.
    ///
    /// This sets [`AttrFlags::FAINT`] and leaves all other fields unchanged.
    pub fn faint(mut self) -> Self {
        self.attrs |= AttrFlags::FAINT;
        self
    }

    /// Add italic text and return the updated style.
    ///
    /// This sets [`AttrFlags::ITALIC`] and leaves all other fields unchanged.
    pub fn italic(mut self) -> Self {
        self.attrs |= AttrFlags::ITALIC;
        self
    }

    /// Use a single underline and return the updated style.
    ///
    /// Equivalent to [`Style::underline_style`] with
    /// [`UnderlineStyle::Single`].
    pub fn underline(mut self) -> Self {
        self.underline = UnderlineStyle::Single;
        self
    }

    /// Add strikethrough text and return the updated style.
    ///
    /// This sets [`AttrFlags::STRIKETHROUGH`] and leaves all other fields
    /// unchanged.
    pub fn strikethrough(mut self) -> Self {
        self.attrs |= AttrFlags::STRIKETHROUGH;
        self
    }

    /// Add slow blinking text and return the updated style.
    ///
    /// This sets [`AttrFlags::SLOW_BLINK`] and leaves all other fields
    /// unchanged.
    pub fn blink(mut self) -> Self {
        self.attrs |= AttrFlags::SLOW_BLINK;
        self
    }

    /// Add rapid blinking text and return the updated style.
    ///
    /// This sets [`AttrFlags::RAPID_BLINK`] and leaves all other fields
    /// unchanged.
    pub fn rapid_blink(mut self) -> Self {
        self.attrs |= AttrFlags::RAPID_BLINK;
        self
    }

    /// Reverse foreground and background and return the updated style.
    ///
    /// This sets [`AttrFlags::REVERSE`]; it does not swap the stored `fg` and
    /// `bg` values.
    pub fn reverse(mut self) -> Self {
        self.attrs |= AttrFlags::REVERSE;
        self
    }

    /// Add concealed text and return the updated style.
    ///
    /// This sets [`AttrFlags::CONCEAL`] and leaves all other fields unchanged.
    pub fn conceal(mut self) -> Self {
        self.attrs |= AttrFlags::CONCEAL;
        self
    }

    /// Set or clear the foreground color and return the updated style.
    ///
    /// Accepts any value convertible into `Option<Color>`, including a
    /// [`Color`] or `None`.
    /// Passing `None` clears any foreground color carried by the base style.
    pub fn fg(mut self, color: impl Into<Option<Color>>) -> Self {
        self.fg = color.into();
        self
    }

    /// Set or clear the background color and return the updated style.
    ///
    /// Accepts any value convertible into `Option<Color>`, including a
    /// [`Color`] or `None`.
    /// Passing `None` clears any background color carried by the base style.
    pub fn bg(mut self, color: impl Into<Option<Color>>) -> Self {
        self.bg = color.into();
        self
    }

    /// Set or clear the underline color and return the updated style.
    ///
    /// Accepts any value convertible into `Option<Color>`, including a
    /// [`Color`] or `None`.
    /// Passing `None` clears any underline color carried by the base style.
    pub fn underline_color(mut self, color: impl Into<Option<Color>>) -> Self {
        self.underline_color = color.into();
        self
    }

    /// Set the underline shape and return the updated style.
    ///
    /// Use [`UnderlineStyle::None`] to clear underlining.
    pub fn underline_style(mut self, style: UnderlineStyle) -> Self {
        self.underline = style;
        self
    }

    /// Replace the entire attribute flag set and return the updated style.
    ///
    /// This is useful when applying a previously computed [`AttrFlags`] value.
    /// Use the convenience builders when adding a single flag.
    pub fn attrs(mut self, attrs: AttrFlags) -> Self {
        self.attrs = attrs;
        self
    }

    /// Write this style's SGR opener bytes.
    ///
    /// Additive: an [empty](Self::is_empty) style writes nothing.
    fn write_opener<W: Write>(&self, w: &mut W) -> io::Result<()> {
        sgr::write_style(w, self)
    }

    /// Write the SGR reset (`CSI m`) when this style carries SGR state.
    ///
    /// The SGR reset clears all attributes to their defaults, so the closer
    /// returns the terminal to a clean state rather than restoring whatever
    /// style was active before the opener. An [empty](Self::is_empty) style
    /// writes nothing.
    fn write_closer<W: Write>(&self, w: &mut W) -> io::Result<()> {
        if !self.is_sgr_empty() {
            w.write_all(sgr::RESET)?;
        }
        Ok(())
    }
}

/// Render this style as ANSI escape sequences.
///
/// The default form (`{style}`) renders the **opener**: the SGR sequence
/// (`CSI ... m`). The opener is additive, so an empty style renders
/// nothing.
///
/// The alternate form (`{style:#}`) renders the **closer**: the SGR
/// reset (`CSI m`, when it carries SGR state). The SGR reset clears all
/// attributes to their defaults rather than restoring a previously active
/// style.
///
/// Use the two together to wrap a span with a single style value:
///
/// ```
/// use uncurses::color::Color;
/// use uncurses::style::Style;
///
/// let style = Style::default().bold().fg(Color::Green);
/// assert_eq!(format!("{style}hi{style:#}"), "\x1b[1;32mhi\x1b[m");
/// ```
impl std::fmt::Display for Style {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // SGR sequences and OSC 8 framing are pure ASCII, so the bytes are
        // valid UTF-8.
        let mut buf = Vec::new();
        if f.alternate() {
            self.write_closer(&mut buf).map_err(|_| std::fmt::Error)?;
        } else {
            self.write_opener(&mut buf).map_err(|_| std::fmt::Error)?;
        }
        let s = std::str::from_utf8(&buf).map_err(|_| std::fmt::Error)?;
        f.write_str(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::Color;

    #[test]
    fn link_display_wraps_text_with_verbatim_parameters() {
        let link = Link {
            url: "https://example.test/?a=1;b=2".into(),
            params: "id=docs:foo=bar".into(),
        };
        assert_eq!(
            format!("{link}docs{link:#}"),
            "\x1b]8;id=docs:foo=bar;https://example.test/?a=1;b=2\x1b\\docs\x1b]8;;\x1b\\"
        );
    }

    #[test]
    fn link_display_with_empty_url_closes_the_link() {
        let link = Link {
            url: String::new(),
            params: String::new(),
        };
        assert_eq!(format!("{link}"), "\x1b]8;;\x1b\\");
        assert_eq!(format!("{link:#}"), "\x1b]8;;\x1b\\");
    }

    #[test]
    fn test_style_empty() {
        assert!(Style::EMPTY.is_empty());
        assert!(Style::default().is_empty());
    }

    #[test]
    fn test_style_builder() {
        let s = Style::EMPTY.bold().italic().fg(Color::Red);
        assert!(s.attrs.contains(AttrFlags::BOLD));
        assert!(s.attrs.contains(AttrFlags::ITALIC));
        assert_eq!(s.fg, Some(Color::Red));
        assert!(!s.is_empty());
    }

    #[test]
    fn display_emits_sgr_opener_without_reset() {
        let s = Style::EMPTY.bold().fg(Color::Red);
        assert_eq!(format!("{s}"), "\x1b[1;31m");
    }

    #[test]
    fn display_empty_style_emits_nothing() {
        assert_eq!(format!("{}", Style::EMPTY), "");
    }

    #[test]
    fn span_wraps_text_in_style_and_reset() {
        let s = Style::EMPTY.bold();
        // SGR-only style: opener, text, then just the SGR reset (no link close).
        assert_eq!(format!("{s}hi{s:#}"), "\x1b[1mhi\x1b[m");
    }

    #[test]
    fn alternate_display_closes_only_what_is_set() {
        let s = Style::EMPTY.bold();
        assert_eq!(format!("{s:#}"), "\x1b[m");

        // An empty style resets nothing.
        assert_eq!(format!("{:#}", Style::EMPTY), "");
    }

    #[test]
    fn inherit_self_wins_and_fills_unset_from_base() {
        let style = Style::EMPTY.italic().fg(Color::Blue);
        let base = Style::EMPTY.bold().fg(Color::Red).bg(Color::Black);
        let merged = style.inherit(base);
        // self's fg wins; bg is inherited from base; attributes combine.
        assert_eq!(merged.fg, Some(crate::color::Color::Blue));
        assert_eq!(merged.bg, Some(crate::color::Color::Black));
        assert!(merged.attrs.contains(AttrFlags::BOLD));
        assert!(merged.attrs.contains(AttrFlags::ITALIC));
    }

    #[test]
    fn inherit_empty_self_returns_base() {
        let base = Style::EMPTY.bold().fg(Color::Red);
        // An empty child inherits everything from the base.
        assert_eq!(Style::EMPTY.inherit(base), base);
    }

    #[test]
    fn inherit_empty_base_keeps_self() {
        let style = Style::EMPTY.bold().fg(Color::Red);
        let merged = style.inherit(Style::EMPTY);
        assert_eq!(merged, style);
    }
}
