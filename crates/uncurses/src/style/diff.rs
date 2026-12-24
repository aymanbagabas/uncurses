//! Style diffing for compact visual transitions.
//!
//! [`write_style_diff`] compares visual [`Style`] values and emits their SGR delta.
//! [`write_link`] writes the OSC 8 state of a borrowed link.
//! Each function writes only when its own state changes.
//!
//! The SGR core uses targeted reset parameters when
//! possible (`22`, `23`, `24`, `25`, `27`, `28`, `29`, `39`, `49`, `59`) and
//! falls back to a full reset only when transitioning to an SGR-empty style.

use std::io::{self, Write};
use std::sync::Arc;

use super::rendition::{Change, Rendition};
use super::{Link, Style};
use crate::ansi::emit;
use crate::ansi::hyperlink::LinkTo;
use crate::ansi::sequence::encodes_as;

/// Write an OSC 8 state after the caller detects a link change.
pub(crate) fn write_link<W: Write>(w: &mut W, link: Option<&Arc<Link>>) -> io::Result<()> {
    emit::write_to(w, &LinkTo(link.map(Arc::as_ref)))
}

/// The shortest SGR sequence this crate knows that changes the terminal from
/// one style to another.
///
/// Attributes that SGR clears in pairs are handled together: clearing bold
/// with `22` also clears faint, so a faint that survives is set again, and
/// `25` does the same for the two blinks. When resetting with `0` and setting
/// the whole target is shorter than the change, that is written instead.
/// Transitions to a style with no SGR state write the reset `CSI m`;
/// transitions from one write the target's opener. Equal styles write
/// nothing.
///
/// ```rust
/// use uncurses::ansi::emit::to_vec;
/// use uncurses::color::Color;
/// use uncurses::style::{Style, StyleDiff};
///
/// // Clearing bold also clears faint, which is set again.
/// let from = Style::default().bold().faint().fg(Color::Red);
/// let to = Style::default().faint().fg(Color::Red);
/// assert_eq!(to_vec(&StyleDiff { from, to }), b"\x1b[22;2m");
///
/// // Starting over is shorter than clearing three colors.
/// let from = Style::default().italic().fg(Color::Red).bg(Color::Blue).underline_color(Color::Green);
/// let to = Style::default().italic();
/// assert_eq!(to_vec(&StyleDiff { from, to }), b"\x1b[;3m");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StyleDiff {
    /// The style the terminal has.
    pub from: Style,
    /// The style it should have.
    pub to: Style,
}

encodes_as!(StyleDiff, diff => {
    Change::between(Rendition::of(&diff.from), Rendition::of(&diff.to))
});

/// Write a compact SGR sequence that transitions from `from` to `to`.
///
/// Returns `Ok(true)` if any bytes were written and `Ok(false)` if the two
/// styles have identical SGR state. The emitted bytes, when present, are one
/// `CSI ... m` sequence. [`write_link`] handles the separate OSC 8 state.
pub(crate) fn write_style_diff<W: Write>(w: &mut W, from: &Style, to: &Style) -> io::Result<bool> {
    let (from, to) = (Rendition::of(from), Rendition::of(to));
    emit::write_to(w, &Change::between(from, to))?;
    Ok(from != to)
}

/// Convert a style to fit a color capability profile.
///
/// [`Profile::Disabled`](crate::color::Profile::Disabled) returns a fully
/// empty style. [`Profile::Ascii`](crate::color::Profile::Ascii) preserves
/// non-color state (attributes and underline style) while clearing all
/// colors. Color-capable profiles downsample foreground, background, and
/// underline colors through [`Profile::convert`](crate::color::Profile::convert)
/// and preserve the rest of the style.
///
/// Hyperlink state stays separate from this visual conversion.
#[inline]
pub(crate) fn convert_style(style: Style, profile: crate::color::Profile) -> Style {
    use crate::color::Profile;
    match profile {
        Profile::Disabled => Style::default(),
        Profile::Ascii => Style {
            fg: None,
            bg: None,
            underline_color: None,
            ..style
        },
        _ => Style {
            fg: style.fg.and_then(|c| profile.convert(c)),
            bg: style.bg.and_then(|c| profile.convert(c)),
            underline_color: style.underline_color.and_then(|c| profile.convert(c)),
            ..style
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ansi::emit::{Encoded, to_vec};
    use crate::color::Color;
    use crate::style::{AttrFlags, UnderlineStyle};

    /// Each transition takes the parameters it must and no more, and starts
    /// over with an empty one where that is shorter.
    #[test]
    fn a_transition_takes_the_fewest_parameters() {
        let new = Style::new;
        let lined = || new().italic().underline();
        for (from, to, params) in [
            (new().bold(), new(), ""),
            (new().bold(), new().bold().italic().fg(Color::Red), "3;31"),
            // Going to faint from a plain selection adds the attribute.
            (
                new().fg(Color::BrightWhite).bg(Color::Blue),
                new().faint().bg(Color::Blue),
                "2;39",
            ),
            (new().bold().italic(), new().italic(), "22"),
            (new().italic().blink(), new().italic(), "25"),
            // What clears bold clears faint, which is set again: longer than
            // a reset, but for the color that a reset would take along.
            (new().bold().faint(), new().faint(), ";2"),
            (
                new().bold().faint().fg(Color::Red),
                new().faint().fg(Color::Red),
                "22;2",
            ),
            (
                lined()
                    .fg(Color::Red)
                    .bg(Color::Blue)
                    .underline_color(Color::Green),
                lined(),
                ";3;4",
            ),
            (
                new().fg(Color::Red).bg(Color::Black),
                new().fg(Color::Blue).bg(Color::Indexed(7)),
                "34;48;5;7",
            ),
            // A bit no SGR names writes nothing, even as the whole target.
            (
                new().fg(Color::Red).bg(Color::Blue),
                new().attrs(AttrFlags::from_bits_retain(0x100)),
                "",
            ),
        ] {
            let sgr = StyleDiff { from, to };
            assert_eq!(sgr.to_string(), format!("\x1b[{params}m"), "{sgr:?}");
        }
        let same = StyleDiff {
            from: lined(),
            to: lined(),
        };
        assert_eq!(same.to_string(), "");
    }

    /// The renderer names the first sixteen colors of the palette, but for
    /// a foreground that bold would brighten.
    #[test]
    fn a_terse_rendition_names_the_first_colors_of_the_palette() {
        let terse = |style: Style| {
            let to = Rendition::of(&style).terse();
            emit::display(&Change::between(Rendition::DEFAULT, to)).to_string()
        };
        let colored = |n| {
            let color = Color::Indexed(n);
            Style::new().fg(color).bg(color)
        };
        assert_eq!(terse(colored(3)), "\x1b[33;43m");
        assert_eq!(terse(colored(12)), "\x1b[94;104m");
        assert_eq!(terse(colored(16)), "\x1b[38;5;16;48;5;16m");
        assert_eq!(terse(colored(3).bold()), "\x1b[1;38;5;3;43m");
        assert_eq!(terse(colored(12).bold()), "\x1b[1;94;104m");
    }

    #[test]
    fn test_convert_style_notty() {
        let s = Style::default().bold().fg(Color::Red);
        let converted = convert_style(s, crate::color::Profile::Disabled);
        assert!(converted.is_empty());
    }

    #[test]
    fn test_convert_style_ascii() {
        let s = Style::default().bold().fg(Color::Red);
        let converted = convert_style(s, crate::color::Profile::Ascii);
        assert!(converted.attrs.contains(AttrFlags::BOLD));
        assert_eq!(converted.fg, None);
    }

    /// Reading a transition back with this crate's own SGR reader, starting
    /// from its source, lands on its target, whatever view of the colors it
    /// takes, and in as many bytes as it was priced at. Random pairs cover every
    /// attribute (including bits SGR cannot express), every underline shape,
    /// every color kind, and the empty style at both ends.
    #[test]
    fn a_transition_read_back_from_its_source_yields_its_target() {
        use crate::ansi::params::Params;
        use crate::style::read_style;

        fn next(state: &mut u64) -> u64 {
            let mut x = *state;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *state = x;
            x
        }
        fn color(state: &mut u64) -> Option<Color> {
            match next(state) % 4 {
                0 => None,
                1 => Color::from_named((next(state) % 16) as u8),
                2 => Some(Color::Indexed(next(state) as u8)),
                _ => Some(Color::Rgb(
                    next(state) as u8,
                    next(state) as u8,
                    next(state) as u8,
                )),
            }
        }
        fn style(state: &mut u64) -> Style {
            if next(state).is_multiple_of(8) {
                return Style::default();
            }
            let mut style = Style::new()
                .attrs(AttrFlags::from_bits_retain((next(state) & 0x1FF) as u16))
                .underline_style(match next(state) % 6 {
                    0 => UnderlineStyle::None,
                    1 => UnderlineStyle::Single,
                    2 => UnderlineStyle::Double,
                    3 => UnderlineStyle::Curly,
                    4 => UnderlineStyle::Dotted,
                    _ => UnderlineStyle::Dashed,
                });
            style.fg = color(state);
            style.bg = color(state);
            style.underline_color = color(state);
            style
        }
        // SGR carries only the known attributes, and the reader takes the
        // first sixteen palette indices as the named colors they are.
        fn known(mut style: Style) -> Style {
            style.attrs &= AttrFlags::from_bits_retain(0xFF);
            for color in [&mut style.fg, &mut style.bg, &mut style.underline_color] {
                if let Some(Color::Indexed(n)) = *color {
                    *color = Color::from_named(n).or(*color);
                }
            }
            style
        }

        let mut state = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..100_000 {
            let (from, to) = (style(&mut state), style(&mut state));
            let looks = (Rendition::of(&from), Rendition::of(&to));
            let terse = (looks.0.terse(), looks.1.terse());
            for change in [
                Change::between(looks.0, looks.1),
                Change::between(terse.0, terse.1),
                Change::reset_to(terse.1),
            ] {
                let bytes = to_vec(&change);
                assert_eq!(change.encoded_len(), bytes.len(), "{change:?}");
                let mut read = from;
                if let Some(body) = bytes.strip_prefix(b"\x1b[") {
                    let body = body.strip_suffix(b"m").expect("one SGR sequence");
                    read_style(Params::from_raw(body), &mut read);
                } else {
                    assert!(bytes.is_empty());
                }
                assert_eq!(known(read), known(to), "{from:?} -> {to:?}: {bytes:?}");
            }
        }
    }
}
