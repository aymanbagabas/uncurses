//! SGR (Select Graphic Rendition) parameter parsing.
//!
//! Decodes a sequence of SGR parameters (the numbers in `CSI ... m`)
//! into a [`Style`], handling all of:
//!
//! * Reset / individual attribute set+clear (0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 21–29)
//! * Underline styles via `4:n` colon subparameters
//! * 8-color fg/bg (30–37, 40–47) and bright variants (90–97, 100–107)
//! * Default fg/bg/underline (39, 49, 59)
//! * Extended color (`38`, `48`, `58`) with both semicolon and colon syntaxes:
//!   * `38;5;n` / `38:5:n` indexed
//!   * `38;2;r;g;b` / `38:2:r:g:b` / `38:2::r:g:b` (with optional colorspace id) truecolor
//!
//! Input is a lazy [`Params`] walker over the raw `CSI ... m` body. The
//! `Option<u32>` slot convention applies: `None` marks an omitted slot
//! (e.g. `CSI ;5 m` or `38:2::r:g:b`), which SGR treats as the default
//! value `0`.

use super::{AttrFlags, Style, UnderlineStyle};
use crate::ansi::params::Params;
use crate::color::Color;

/// Read SGR parameters into a mutable style.
///
/// Modifies `style` in place. A `0` parameter, an omitted parameter that
/// decodes as `0`, or an empty parameter list resets the style to
/// [`Style::default()`]. Unknown parameters are ignored.
pub(crate) fn read_style(params: Params<'_>, style: &mut Style) {
    read_style_groups(
        params
            .iter()
            .map(|group| group.iter().map(|v| v.unwrap_or(0))),
        style,
    );
}

/// Read numeric SGR groups, with omitted slots resolved to zero.
pub(crate) fn read_style_groups<G>(groups: impl Iterator<Item = G>, style: &mut Style)
where
    G: Iterator<Item = u32> + Clone,
{
    let mut groups = groups.peekable();
    if groups.peek().is_none() {
        *style = Style::default();
        return;
    }

    while let Some(g) = groups.next() {
        let main = g.clone().next().unwrap_or(0);
        match main {
            0 => *style = Style::default(),
            1 => style.attrs |= AttrFlags::BOLD,
            2 => style.attrs |= AttrFlags::FAINT,
            3 => style.attrs |= AttrFlags::ITALIC,
            4 => {
                // Either `4` (single underline) or `4:n` for styled underline.
                style.underline = if let Some(sub) = g.clone().nth(1) {
                    underline_from_value(sub)
                } else {
                    UnderlineStyle::Single
                };
            }
            5 => style.attrs |= AttrFlags::SLOW_BLINK,
            6 => style.attrs |= AttrFlags::RAPID_BLINK,
            7 => style.attrs |= AttrFlags::REVERSE,
            8 => style.attrs |= AttrFlags::CONCEAL,
            9 => style.attrs |= AttrFlags::STRIKETHROUGH,
            21 => style.underline = UnderlineStyle::Double,
            22 => style.attrs.remove(AttrFlags::BOLD | AttrFlags::FAINT),
            23 => style.attrs.remove(AttrFlags::ITALIC),
            24 => style.underline = UnderlineStyle::None,
            25 => style
                .attrs
                .remove(AttrFlags::SLOW_BLINK | AttrFlags::RAPID_BLINK),
            27 => style.attrs.remove(AttrFlags::REVERSE),
            28 => style.attrs.remove(AttrFlags::CONCEAL),
            29 => style.attrs.remove(AttrFlags::STRIKETHROUGH),
            30..=37 => {
                style.fg = Color::from_named((main - 30) as u8);
            }
            38 => style.fg = read_extended_color(g, &mut groups),
            39 => style.fg = None,
            40..=47 => {
                style.bg = Color::from_named((main - 40) as u8);
            }
            48 => style.bg = read_extended_color(g, &mut groups),
            49 => style.bg = None,
            58 => style.underline_color = read_extended_color(g, &mut groups),
            59 => style.underline_color = None,
            90..=97 => {
                style.fg = Color::from_named((main - 90 + 8) as u8);
            }
            100..=107 => {
                style.bg = Color::from_named((main - 100 + 8) as u8);
            }
            _ => {} // unknown — ignore
        }
    }
}

fn underline_from_value(v: u32) -> UnderlineStyle {
    match v {
        0 => UnderlineStyle::None,
        1 => UnderlineStyle::Single,
        2 => UnderlineStyle::Double,
        3 => UnderlineStyle::Curly,
        4 => UnderlineStyle::Dotted,
        5 => UnderlineStyle::Dashed,
        _ => UnderlineStyle::Single,
    }
}

/// Read an extended-color sequence for the leading group `g`
/// (`38`/`48`/`58`). For the semicolon form, additional values are
/// consumed from `rest`.
///
/// Handles both forms:
/// * Colon form: a single group like `[38, 5, n]` or
///   `[38, 2, 0, r, g, b]` (with the empty colorspace slot).
/// * Semicolon form: subsequent groups are separate entries,
///   `38;5;n` or `38;2;r;g;b`.
fn read_extended_color<G, I>(g: G, rest: &mut I) -> Option<Color>
where
    G: Iterator<Item = u32> + Clone,
    I: Iterator<Item = G>,
{
    let len = g.clone().count();
    if len > 1 {
        // Colon-subparameter form.
        let kind = g.clone().nth(1).unwrap_or(0);
        return match kind {
            5 => Some(index_to_color(g.clone().nth(2).unwrap_or(0) as u8)),
            2 => {
                // Colon form may include an optional "colorspace id" slot at index 2.
                //   38:2:r:g:b           -> values = [38, 2, r, g, b]      (len 5)
                //   38:2::r:g:b          -> values = [38, 2, None, r, g, b] (len 6)
                let (r, g_, b) = if len >= 6 {
                    (
                        g.clone().nth(3).unwrap_or(0) as u8,
                        g.clone().nth(4).unwrap_or(0) as u8,
                        g.clone().nth(5).unwrap_or(0) as u8,
                    )
                } else {
                    (
                        g.clone().nth(2).unwrap_or(0) as u8,
                        g.clone().nth(3).unwrap_or(0) as u8,
                        g.clone().nth(4).unwrap_or(0) as u8,
                    )
                };
                Some(Color::Rgb(r, g_, b))
            }
            _ => None,
        };
    }

    // Semicolon form: consume following top-level groups. Omitted
    // slots (e.g. `38;;5;n`) decode as `0`.
    let kind = rest.next().and_then(|mut g| g.next()).unwrap_or(0);
    match kind {
        5 => {
            let n = rest.next().and_then(|mut g| g.next()).unwrap_or(0) as u8;
            Some(index_to_color(n))
        }
        2 => {
            let r = rest.next().and_then(|mut g| g.next()).unwrap_or(0) as u8;
            let gn = rest.next().and_then(|mut g| g.next()).unwrap_or(0) as u8;
            let b = rest.next().and_then(|mut g| g.next()).unwrap_or(0) as u8;
            Some(Color::Rgb(r, gn, b))
        }
        _ => None,
    }
}

fn index_to_color(n: u8) -> Color {
    Color::from_named(n).unwrap_or(Color::Indexed(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rs(body: &[u8]) -> Style {
        let mut s = Style::default();
        read_style(Params::from_raw(body), &mut s);
        s
    }

    #[test]
    fn reset() {
        let mut s = Style::default().bold();
        read_style(Params::from_raw(b"0"), &mut s);
        assert!(s.is_empty());
    }

    #[test]
    fn bold_italic() {
        let s = rs(b"1;3");
        assert!(s.attrs.contains(AttrFlags::BOLD));
        assert!(s.attrs.contains(AttrFlags::ITALIC));
    }

    #[test]
    fn underline_styles() {
        assert_eq!(rs(b"4:3").underline, UnderlineStyle::Curly);
        assert_eq!(rs(b"4").underline, UnderlineStyle::Single);

        let mut s = Style::default().underline();
        read_style(Params::from_raw(b"24"), &mut s);
        assert_eq!(s.underline, UnderlineStyle::None);
    }

    #[test]
    fn named_fg_bg() {
        let s = rs(b"31;42");
        assert_eq!(s.fg, Some(Color::Red));
        assert_eq!(s.bg, Some(Color::Green));
    }

    #[test]
    fn bright_fg_bg() {
        let s = rs(b"91;107");
        assert_eq!(s.fg, Some(Color::BrightRed));
        assert_eq!(s.bg, Some(Color::BrightWhite));
    }

    #[test]
    fn defaults_clear() {
        let mut s = Style::default()
            .fg(Color::Red)
            .bg(Color::Blue)
            .underline_color(Color::Green);
        read_style(Params::from_raw(b"39;49;59"), &mut s);
        assert_eq!(s.fg, None);
        assert_eq!(s.bg, None);
        assert_eq!(s.underline_color, None);
    }

    #[test]
    fn fg_256_semicolon() {
        assert_eq!(rs(b"38;5;200").fg, Some(Color::Indexed(200)));
    }

    #[test]
    fn fg_truecolor_semicolon() {
        assert_eq!(rs(b"38;2;255;100;50").fg, Some(Color::Rgb(255, 100, 50)));
    }

    #[test]
    fn fg_truecolor_colon() {
        assert_eq!(rs(b"38:2:255:100:50").fg, Some(Color::Rgb(255, 100, 50)));
    }

    #[test]
    fn fg_truecolor_colon_with_empty_colorspace() {
        // `38:2::r:g:b` — six values, omitted colorspace slot.
        assert_eq!(rs(b"38:2::255:100:50").fg, Some(Color::Rgb(255, 100, 50)));
    }

    #[test]
    fn fg_256_colon() {
        assert_eq!(rs(b"38:5:200").fg, Some(Color::Indexed(200)));
    }

    #[test]
    fn bg_256_semicolon() {
        // 0..=15 promotes to a named Color.
        assert_eq!(rs(b"48;5;7").bg, Some(Color::White));
    }

    #[test]
    fn underline_color_truecolor() {
        assert_eq!(
            rs(b"58:2:10:20:30").underline_color,
            Some(Color::Rgb(10, 20, 30))
        );
    }

    #[test]
    fn clear_bold_keeps_faint_off() {
        // `22` should clear both bold and faint.
        let mut s = Style::default().bold().faint();
        read_style(Params::from_raw(b"22"), &mut s);
        assert!(!s.attrs.contains(AttrFlags::BOLD));
        assert!(!s.attrs.contains(AttrFlags::FAINT));
    }

    #[test]
    fn empty_params_resets() {
        let mut s = Style::default().bold();
        read_style(Params::EMPTY, &mut s);
        assert!(s.is_empty());
    }

    #[test]
    fn omitted_top_level_param_acts_as_reset() {
        // `CSI ; m` — leading empty slot decodes as `0` ⇒ reset.
        let mut s = Style::default().bold();
        read_style(Params::from_raw(b";"), &mut s);
        assert!(s.is_empty());
    }
}
