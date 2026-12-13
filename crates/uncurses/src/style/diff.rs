//! Style diffing for compact visual transitions.
//!
//! [`write_style_diff`] compares visual [`Style`] values and emits their SGR delta.
//! [`push_link_diff`] compares borrowed links and appends their OSC 8 delta.
//! Each function writes only when its own state changes.
//!
//! The SGR core uses targeted reset parameters when
//! possible (`22`, `23`, `24`, `25`, `27`, `28`, `29`, `39`, `49`, `59`) and
//! falls back to a full reset only when transitioning to an SGR-empty style.

use std::io::{self, Write};
use std::sync::Arc;

use super::sgr::{KNOWN, Params, RESET, SGR_LEN};
use super::{AttrFlags, Style, UnderlineStyle};
use crate::ansi::emit::{self, Emit, SLACK, Sink, Writer};
use crate::ansi::seq::SmallSeq;

/// Append an OSC 8 transition from borrowed hyperlink values.
///
/// Returns `true` if the links differ and bytes were appended.
pub(crate) fn push_link_diff(
    buf: &mut Vec<u8>,
    from: Option<&Arc<super::Link>>,
    to: Option<&Arc<super::Link>>,
) -> bool {
    let changed = from != to;
    if changed {
        match to {
            Some(link) => crate::ansi::hyperlink::push_hyperlink(buf, &link.url, &link.params),
            None => buf.extend_from_slice(crate::ansi::hyperlink::HYPERLINK_RESET),
        }
    }
    changed
}

/// Write an OSC 8 state after the caller detects a link change.
pub(crate) fn write_link<W: Write>(w: &mut W, link: Option<&Arc<super::Link>>) -> io::Result<()> {
    match link {
        Some(link) => crate::ansi::hyperlink::write_hyperlink(w, &link.url, &link.params),
        None => w.write_all(crate::ansi::hyperlink::HYPERLINK_RESET),
    }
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
/// assert_eq!(to_vec(&StyleDiff { from, to }), b"\x1b[0;3m");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StyleDiff {
    /// The style the terminal has.
    pub from: Style,
    /// The style it should have.
    pub to: Style,
}

// SAFETY: one `Params` sequence; see `SGR_LEN` for the widest transition.
unsafe impl Emit for StyleDiff {
    #[inline(always)]
    fn max_len(&self) -> usize {
        SGR_LEN
    }

    #[inline]
    fn emit(&self, w: &mut Writer<'_>) {
        let Self { from, to } = self;
        if from == to {
            return;
        }
        if to.is_sgr_empty() {
            w.bytes(RESET);
            return;
        }
        if from.is_sgr_empty() {
            to.emit(w);
            return;
        }

        const INTENSITY: u16 = AttrFlags::BOLD.bits() | AttrFlags::FAINT.bits();
        const BLINK: u16 = AttrFlags::SLOW_BLINK.bits() | AttrFlags::RAPID_BLINK.bits();
        let (from_attrs, to_attrs) = (from.attrs.bits() & KNOWN, to.attrs.bits() & KNOWN);
        let removed = from_attrs & !to_attrs;
        let mut added = to_attrs & !from_attrs;

        let start = w.written();
        let mut p = Params::open(w);
        // `22` and `25` each clear a pair, so whatever half the target keeps
        // is set again right after.
        for (pair, clear) in [(INTENSITY, 22), (BLINK, 25)] {
            if removed & pair != 0 {
                p.code(clear);
                p.set_attrs(to_attrs & pair);
                added &= !pair;
            }
        }
        p.clear_attrs(removed & !(INTENSITY | BLINK));
        p.set_attrs(added);

        if from.underline != to.underline {
            match to.underline {
                UnderlineStyle::None => p.code(24),
                shape => p.underline(shape),
            }
        }
        for (from, to, base) in [(from.fg, to.fg, 30), (from.bg, to.bg, 40)] {
            if from != to {
                match to {
                    Some(color) => p.color(color, base),
                    None => p.code(base + 9),
                }
            }
        }
        if from.underline_color != to.underline_color {
            match to.underline_color {
                Some(color) => p.underline_color(color),
                None => p.code(59),
            }
        }
        p.close();

        // When most of the source goes away, resetting and setting the whole
        // target can be shorter. A delta that clears nothing sets a subset of
        // the target's parameters, so only a clearing delta can lose, and
        // the shortest reset, `CSI 0 ; 1 m`, takes six bytes.
        let clears = removed != 0
            || (from.underline != UnderlineStyle::None && to.underline == UnderlineStyle::None)
            || (from.fg.is_some() && to.fg.is_none())
            || (from.bg.is_some() && to.bg.is_none())
            || (from.underline_color.is_some() && to.underline_color.is_none());
        let delta = w.written() - start;
        if clears && delta > 6 {
            let mut opener = SmallSeq::<{ SGR_LEN + SLACK }>::new();
            opener.emit(*to);
            if opener.len() + 2 < delta {
                w.rewind(start);
                w.array(*b"\x1b[0;");
                w.bytes(&opener.as_bytes()[2..]);
            }
        }
    }
}

/// Write a compact SGR sequence that transitions from `from` to `to`.
///
/// Returns `Ok(true)` if any bytes were written and `Ok(false)` if the two
/// styles have identical SGR state. The emitted bytes, when present, are one
/// `CSI ... m` sequence. [`push_link_diff`] handles the separate OSC 8 delta.
pub(crate) fn write_style_diff<W: Write>(w: &mut W, from: &Style, to: &Style) -> io::Result<bool> {
    let diff = StyleDiff {
        from: *from,
        to: *to,
    };
    let bytes = emit::to_vec(&diff);
    if bytes.is_empty() {
        return Ok(false);
    }
    w.write_all(&bytes)?;
    Ok(true)
}

/// Append the compact SGR sequence that transitions from `from` to `to`.
///
/// Appends the same bytes as [`write_style_diff`] and returns `true` if any
/// bytes were appended.
#[inline]
pub(crate) fn push_style_diff(buf: &mut Vec<u8>, from: &Style, to: &Style) -> bool {
    let start = buf.len();
    buf.emit(StyleDiff {
        from: *from,
        to: *to,
    });
    buf.len() > start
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
    use crate::color::Color;

    #[test]
    fn test_diff_no_change() {
        let mut buf = Vec::new();
        let s = Style::default().bold();
        let wrote = write_style_diff(&mut buf, &s, &s).unwrap();
        assert!(!wrote);
        assert!(buf.is_empty());
    }

    #[test]
    fn test_diff_to_empty() {
        let mut buf = Vec::new();
        let from = Style::default().bold();
        let wrote = write_style_diff(&mut buf, &from, &Style::default()).unwrap();
        assert!(wrote);
        assert_eq!(buf, b"\x1b[m");
    }

    #[test]
    fn test_diff_add_italic() {
        let mut buf = Vec::new();
        let from = Style::default().bold();
        let to = Style::default().bold().italic();
        let wrote = write_style_diff(&mut buf, &from, &to).unwrap();
        assert!(wrote);
        assert_eq!(buf, b"\x1b[3m");
    }

    #[test]
    fn test_diff_add_italic_and_fg_single_csi() {
        let mut buf = Vec::new();
        let from = Style::default().bold();
        let to = Style::default().bold().italic().fg(Color::Red);
        let wrote = write_style_diff(&mut buf, &from, &to).unwrap();
        assert!(wrote);
        // Combined into a single CSI ... m
        assert_eq!(buf, b"\x1b[3;31m");
    }

    #[test]
    fn test_diff_remove_bold_uses_sgr22() {
        let mut buf = Vec::new();
        let from = Style::default().bold().italic();
        let to = Style::default().italic();
        let wrote = write_style_diff(&mut buf, &from, &to).unwrap();
        assert!(wrote);
        // SGR 22 turns off bold; italic is preserved (no diff needed for it).
        assert_eq!(buf, b"\x1b[22m");
    }

    #[test]
    fn push_style_diff_appends_written_bytes() {
        let plain = Style::default();
        let bold_red = Style::default().bold().fg(Color::Red);
        let faint_rgb = Style::default().faint().bg(Color::Rgb(1, 2, 3));
        for (from, to) in [
            (bold_red, bold_red),
            (bold_red, plain),
            (plain, bold_red),
            (bold_red, faint_rgb),
        ] {
            let mut written = Vec::new();
            let wrote = write_style_diff(&mut written, &from, &to).unwrap();
            let mut pushed = b"x".to_vec();
            assert_eq!(push_style_diff(&mut pushed, &from, &to), wrote);
            assert_eq!(pushed[1..], written[..]);
        }
    }

    #[test]
    fn test_diff_remove_bold_keep_faint_uses_sgr22_then_2() {
        // The color makes a reset longer, so the delta shows.
        let mut buf = Vec::new();
        let from = Style::default().bold().faint().fg(Color::Red);
        let to = Style::default().faint().fg(Color::Red);
        let wrote = write_style_diff(&mut buf, &from, &to).unwrap();
        assert!(wrote);
        assert_eq!(buf, b"\x1b[22;2m");
    }

    #[test]
    fn a_reset_replaces_a_longer_delta() {
        // `22;2` against `0;2`: clearing both halves and setting one again
        // is longer than starting over.
        let from = Style::default().bold().faint();
        let to = Style::default().faint();
        assert_eq!(emit::to_vec(&StyleDiff { from, to }), b"\x1b[0;2m");
        // Clearing three colors to keep two attributes.
        let from = Style::default()
            .italic()
            .underline()
            .fg(Color::Red)
            .bg(Color::Blue)
            .underline_color(Color::Green);
        let to = Style::default().italic().underline();
        assert_eq!(emit::to_vec(&StyleDiff { from, to }), b"\x1b[0;3;4m");
    }

    #[test]
    fn test_diff_add_faint_only() {
        // Going from a plain selection (bg+fg, no bold/faint) to a faint
        // divider must emit SGR 2. Previously the "add" loop skipped
        // bold/faint unconditionally, so the faint never reached the wire.
        let mut buf = Vec::new();
        let from = Style::default().fg(Color::BrightWhite).bg(Color::Blue);
        let to = Style::default().faint().bg(Color::Blue);
        let wrote = write_style_diff(&mut buf, &from, &to).unwrap();
        assert!(wrote);
        assert_eq!(buf, b"\x1b[2;39m");
    }

    #[test]
    fn test_diff_add_bold_only() {
        let mut buf = Vec::new();
        let from = Style::default().italic();
        let to = Style::default().italic().bold();
        let wrote = write_style_diff(&mut buf, &from, &to).unwrap();
        assert!(wrote);
        assert_eq!(buf, b"\x1b[1m");
    }

    #[test]
    fn test_diff_add_slow_blink_only() {
        let mut buf = Vec::new();
        let from = Style::default().italic();
        let mut to = Style::default();
        to.attrs |= AttrFlags::ITALIC | AttrFlags::SLOW_BLINK;
        let wrote = write_style_diff(&mut buf, &from, &to).unwrap();
        assert!(wrote);
        assert_eq!(buf, b"\x1b[5m");
    }

    #[test]
    fn test_diff_remove_blink_uses_sgr25() {
        let mut buf = Vec::new();
        let mut from = Style::default();
        from.attrs |= AttrFlags::SLOW_BLINK;
        from.attrs |= AttrFlags::ITALIC;
        let mut to = Style::default();
        to.attrs |= AttrFlags::ITALIC;
        let wrote = write_style_diff(&mut buf, &from, &to).unwrap();
        assert!(wrote);
        assert_eq!(buf, b"\x1b[25m");
    }

    #[test]
    fn test_diff_fg_change() {
        let mut buf = Vec::new();
        let from = Style::default().fg(Color::Red);
        let to = Style::default().fg(Color::Blue);
        let wrote = write_style_diff(&mut buf, &from, &to).unwrap();
        assert!(wrote);
        assert_eq!(buf, b"\x1b[34m");
    }

    #[test]
    fn test_diff_fg_and_bg_change_single_csi() {
        let mut buf = Vec::new();
        let from = Style::default().fg(Color::Red).bg(Color::Black);
        let to = Style::default().fg(Color::Blue).bg(Color::Indexed(7));
        let wrote = write_style_diff(&mut buf, &from, &to).unwrap();
        assert!(wrote);
        assert_eq!(buf, b"\x1b[34;48;5;7m");
    }

    #[test]
    fn test_diff_adds_hyperlink_after_sgr() {
        let mut buf = Vec::new();
        let from = Style::default();
        let to = Style::default().bold();
        let wrote = write_style_diff(&mut buf, &from, &to).unwrap();
        let link = super::super::test_link("https://example.com", "");
        assert!(push_link_diff(&mut buf, None, Some(&link)));
        assert!(wrote);
        // SGR opener first, then OSC 8 hyperlink start.
        assert_eq!(buf, b"\x1b[1m\x1b]8;;https://example.com\x1b\\");
    }

    #[test]
    fn test_diff_link_change_without_sgr_change() {
        // Same SGR state, only the link differs: the old SGR-only diff would
        // have emitted nothing. The combined diff must still toggle OSC 8.
        let mut buf = Vec::new();
        let link = super::super::test_link("https://example.com", "");
        let wrote = push_link_diff(&mut buf, None, Some(&link));
        assert!(wrote);
        assert_eq!(buf, b"\x1b]8;;https://example.com\x1b\\");
    }

    #[test]
    fn test_diff_removes_hyperlink() {
        let mut buf = Vec::new();
        let link = super::super::test_link("https://example.com", "");
        let wrote = push_link_diff(&mut buf, Some(&link), None);
        assert!(wrote);
        // No SGR change, only the OSC 8 terminator.
        assert_eq!(buf, b"\x1b]8;;\x1b\\");
    }

    #[test]
    fn test_diff_identical_link_writes_nothing() {
        let mut buf = Vec::new();
        let a = super::super::test_link("https://example.com", "");
        let b = Arc::new((*a).clone());
        let wrote = push_link_diff(&mut buf, Some(&a), Some(&b));
        assert!(!wrote);
        assert!(buf.is_empty());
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
    /// from its source, lands on its target. Random pairs cover every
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
            style.attrs = AttrFlags::from_bits_retain(style.attrs.bits() & KNOWN);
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
            let bytes = emit::to_vec(&StyleDiff { from, to });
            assert!(bytes.len() <= SGR_LEN, "{from:?} -> {to:?}");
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
