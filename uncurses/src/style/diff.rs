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

use super::sgr::{
    RESET, SgrBuf, SgrSeq, push_bg_params, push_fg_params, push_sep, push_underline_color_params,
};
use super::{AttrFlags, Style, UnderlineStyle};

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

/// Write a compact SGR sequence that transitions from `from` to `to`.
///
/// Returns `Ok(true)` if any bytes were written and `Ok(false)` if the two
/// styles have identical SGR state. The emitted bytes, when present, are one
/// `CSI ... m` sequence. [`push_link_diff`] handles the separate OSC 8 delta.
///
/// The function returns I/O errors from `w` and does not panic.
pub(crate) fn write_style_diff<W: Write>(w: &mut W, from: &Style, to: &Style) -> io::Result<bool> {
    let mut seq = SgrSeq::new();
    fill_style_diff(&mut seq, from, to);
    if seq.is_empty() {
        return Ok(false);
    }
    seq.write_to(w)?;
    Ok(true)
}

/// Append the compact SGR sequence that transitions from `from` to `to`.
///
/// Appends the same bytes as [`write_style_diff`] and returns `true` if any
/// bytes were appended.
pub(crate) fn push_style_diff(buf: &mut Vec<u8>, from: &Style, to: &Style) -> bool {
    let start = buf.len();
    fill_style_diff(buf, from, to);
    buf.len() > start
}

/// Append the SGR transition from `from` to `to` to `buf`.
///
/// Appends nothing when the two styles have identical SGR state.
#[inline]
fn fill_style_diff<B: SgrBuf>(buf: &mut B, from: &Style, to: &Style) {
    let start = buf.len();
    if from == to {
        return;
    }

    if to.is_sgr_empty() {
        buf.extend_from_slice(RESET);
        return;
    }

    if from.is_sgr_empty() {
        super::sgr::fill_style(buf, to);
        return;
    }

    // Compute which attrs need to be cleared. SGR 22 clears both bold and
    // faint together; SGR 25 clears both blink kinds together. We coordinate
    // those by re-emitting any attrs in `to` that 22/25 would also wipe.
    let removed_attrs = from.attrs & !to.attrs;

    buf.extend_from_slice(b"\x1b[");
    let body_start = buf.len();

    // If bold or faint is being removed, SGR 22 (normal intensity) turns off
    // *both*. Re-emit whichever of bold/faint survives in `to`.
    if removed_attrs.intersects(AttrFlags::BOLD | AttrFlags::FAINT) {
        push_sep(buf, body_start);
        buf.extend_from_slice(b"22");
        if to.attrs.contains(AttrFlags::BOLD) {
            push_sep(buf, body_start);
            buf.extend_from_slice(b"1");
        }
        if to.attrs.contains(AttrFlags::FAINT) {
            push_sep(buf, body_start);
            buf.extend_from_slice(b"2");
        }
    }

    // If slow or rapid blink is being removed, SGR 25 turns off both kinds.
    if removed_attrs.intersects(AttrFlags::SLOW_BLINK | AttrFlags::RAPID_BLINK) {
        push_sep(buf, body_start);
        buf.extend_from_slice(b"25");
        if to.attrs.contains(AttrFlags::SLOW_BLINK) {
            push_sep(buf, body_start);
            buf.extend_from_slice(b"5");
        }
        if to.attrs.contains(AttrFlags::RAPID_BLINK) {
            push_sep(buf, body_start);
            buf.extend_from_slice(b"6");
        }
    }

    // Remove individually-removable attrs.
    for (flag, code) in [
        (AttrFlags::ITALIC, b"23" as &[u8]),
        (AttrFlags::REVERSE, b"27"),
        (AttrFlags::CONCEAL, b"28"),
        (AttrFlags::STRIKETHROUGH, b"29"),
    ] {
        if removed_attrs.contains(flag) {
            push_sep(buf, body_start);
            buf.extend_from_slice(code);
        }
    }

    // Add new attrs.
    let added_attrs = to.attrs & !from.attrs;
    let bold_faint_handled = removed_attrs.intersects(AttrFlags::BOLD | AttrFlags::FAINT);
    let blink_handled = removed_attrs.intersects(AttrFlags::SLOW_BLINK | AttrFlags::RAPID_BLINK);
    for (flag, code) in [
        (AttrFlags::BOLD, b"1" as &[u8]),
        (AttrFlags::FAINT, b"2"),
        (AttrFlags::ITALIC, b"3"),
        (AttrFlags::SLOW_BLINK, b"5"),
        (AttrFlags::RAPID_BLINK, b"6"),
        (AttrFlags::REVERSE, b"7"),
        (AttrFlags::CONCEAL, b"8"),
        (AttrFlags::STRIKETHROUGH, b"9"),
    ] {
        // bold/faint and blink-kind additions are only emitted by the
        // SGR 22 / SGR 25 coordination block above when something was
        // being removed. If nothing was removed, we still need to emit
        // the additions explicitly.
        if bold_faint_handled && matches!(flag, AttrFlags::BOLD | AttrFlags::FAINT) {
            continue;
        }
        if blink_handled && matches!(flag, AttrFlags::SLOW_BLINK | AttrFlags::RAPID_BLINK) {
            continue;
        }
        if added_attrs.contains(flag) {
            push_sep(buf, body_start);
            buf.extend_from_slice(code);
        }
    }

    if from.underline != to.underline {
        let token: &[u8] = match to.underline {
            UnderlineStyle::None => b"24",
            UnderlineStyle::Single => b"4",
            UnderlineStyle::Double => b"4:2",
            UnderlineStyle::Curly => b"4:3",
            UnderlineStyle::Dotted => b"4:4",
            UnderlineStyle::Dashed => b"4:5",
        };
        push_sep(buf, body_start);
        buf.extend_from_slice(token);
    }

    if from.fg != to.fg {
        push_sep(buf, body_start);
        match to.fg {
            Some(c) => push_fg_params(buf, c),
            None => buf.extend_from_slice(b"39"),
        }
    }
    if from.bg != to.bg {
        push_sep(buf, body_start);
        match to.bg {
            Some(c) => push_bg_params(buf, c),
            None => buf.extend_from_slice(b"49"),
        }
    }
    if from.underline_color != to.underline_color {
        push_sep(buf, body_start);
        match to.underline_color {
            Some(c) => push_underline_color_params(buf, c),
            None => buf.extend_from_slice(b"59"),
        }
    }

    if buf.len() == body_start {
        buf.truncate(start);
        return;
    }

    buf.push(b'm');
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
        let mut buf = Vec::new();
        let mut from = Style::default();
        from.attrs |= AttrFlags::BOLD;
        from.attrs |= AttrFlags::FAINT;
        let mut to = Style::default();
        to.attrs |= AttrFlags::FAINT;
        let wrote = write_style_diff(&mut buf, &from, &to).unwrap();
        assert!(wrote);
        assert_eq!(buf, b"\x1b[22;2m");
    }

    #[test]
    fn test_diff_add_faint_only() {
        // Going from a plain selection (bg+fg, no bold/faint) to a faint
        // divider must emit SGR 2. Previously the "add" loop skipped
        // bold/faint unconditionally, so the faint never reached the wire.
        let mut buf = Vec::new();
        let from = Style::default().fg(Color::BrightWhite).bg(Color::Blue);
        let to = Style::default().faint();
        let wrote = write_style_diff(&mut buf, &from, &to).unwrap();
        assert!(wrote);
        assert_eq!(buf, b"\x1b[2;39;49m");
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
}
