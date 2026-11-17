//! Serialize a [`Surface`] back into escape sequences and text.
//!
//! This is the inverse of [`Painter`](super::Painter). Where a painter parses
//! a string of text and escape sequences *onto* a surface, [`Encode`] walks a
//! surface row by row and emits its styled cells *back out* as a stream of SGR
//! and OSC 8 sequences interleaved with grapheme-cluster content.
//!
//! Each terminal row becomes one output line, rows are separated by CRLF
//! (`\r\n`) so the result reproduces the surface when written to a terminal,
//! and every row begins and ends in the default style. Style transitions
//! between adjacent cells are minimized the same way the renderer minimizes
//! them, so a run of identically styled cells emits a single opener.
//!
//! ```
//! use uncurses::buffer::{Buffer, SurfaceMut};
//! use uncurses::cell::Cell;
//! use uncurses::style::Style;
//! use uncurses::text::Encode;
//!
//! let mut buf = Buffer::new(2, 1);
//! let mut h = Cell::new("h", 1);
//! h.set_style(Style::new().bold());
//! let mut i = Cell::new("i", 1);
//! i.set_style(h.style());
//! buf.set_cell((0, 0).into(), &h);
//! buf.set_cell((1, 0).into(), &i);
//!
//! // Render into a String via the Display adapter.
//! let s = buf.display().to_string();
//! assert!(s.contains("hi"));
//! ```

use std::fmt;
use std::io::{self, Write};

use crate::buffer::Surface;
use crate::cell::Cell;
use crate::color::Profile;
use crate::layout::Position;
use crate::style::diff::{convert_style, write_link, write_style_diff};
use crate::style::{Style, UnderlineStyle};

/// Serialize a [`Surface`] into escape sequences and text.
///
/// This extension trait is implemented for every [`Surface`], so any cell
/// grid (a [`Buffer`](crate::buffer::Buffer),
/// [`Window`](crate::buffer::Window), [`TextBuffer`](crate::buffer::TextBuffer), or
/// [`Screen`](crate::screen::Screen)) can be rendered back to its escape-code
/// form.
///
/// Use [`encode`](Self::encode) to stream straight into an [`io::Write`], or
/// [`display`](Self::display) to borrow the surface as a
/// [`Display`](fmt::Display) for `format!`, `to_string`, and the `write!`
/// macros. The [`encode_with`](Self::encode_with) and
/// [`display_with`](Self::display_with) variants downsample every cell's
/// colors to a [`Profile`] first, the same way the renderer adapts output to a
/// terminal's color capability.
pub trait Encode: Surface {
    /// Write the surface to `w` as escape sequences and text.
    ///
    /// One terminal row is written per line, separated by CRLF (`\r\n`) with
    /// no trailing newline after the final row. Each row starts and ends in
    /// the default style: any open SGR state or hyperlink is reset at the end
    /// of the row.
    ///
    /// Trailing unstyled blank cells are trimmed from each row, so a row with
    /// nothing but default spaces emits an empty line. A blank cell still
    /// counts as visible when it carries a style (for example a space with a
    /// background color), so styled trailing space is preserved.
    ///
    /// Wide-cell continuation placeholders are skipped because the wide
    /// primary already carries the full grapheme cluster. Colors are written
    /// as stored; use [`encode_with`](Self::encode_with) to downsample them to
    /// a color [`Profile`].
    /// Placement cells become blanks with their stored styles.
    ///
    /// # Errors
    ///
    /// Propagates any [`io::Error`] from `w`.
    fn encode<W: Write>(&self, w: &mut W) -> io::Result<()> {
        encode_surface(self, w, Profile::TrueColor)
    }

    /// Write the surface to `w`, downsampling colors to `profile`.
    ///
    /// Each cell's style is converted for `profile` before it is emitted, so
    /// the output matches what the renderer would produce for a terminal with
    /// that color capability: [`Profile::Ansi`] and [`Profile::Ansi256`]
    /// quantize to the nearest palette color, [`Profile::Ascii`] drops colors
    /// but keeps attributes, and [`Profile::Disabled`] drops all styling
    /// (including hyperlinks). [`Profile::TrueColor`] is identical to
    /// [`encode`](Self::encode).
    ///
    /// # Errors
    ///
    /// Propagates any [`io::Error`] from `w`.
    fn encode_with<W: Write>(&self, w: &mut W, profile: Profile) -> io::Result<()> {
        encode_surface(self, w, profile)
    }

    /// Borrow the surface as a [`Display`](fmt::Display) adapter.
    ///
    /// The returned value renders the same bytes as [`encode`](Self::encode)
    /// when formatted, so `surface.display().to_string()` produces the encoded
    /// string and `write!(w, "{}", surface.display())` writes it to any
    /// [`io::Write`] or [`fmt::Write`] sink.
    ///
    /// Placement cells become blanks with their stored styles.
    fn display(&self) -> SurfaceDisplay<'_, Self> {
        SurfaceDisplay {
            surface: self,
            profile: Profile::TrueColor,
        }
    }

    /// Borrow the surface as a [`Display`](fmt::Display) adapter that
    /// downsamples colors to `profile`.
    ///
    /// Formatting it renders the same bytes as
    /// [`encode_with`](Self::encode_with) with the same profile.
    fn display_with(&self, profile: Profile) -> SurfaceDisplay<'_, Self> {
        SurfaceDisplay {
            surface: self,
            profile,
        }
    }
}

impl<S: Surface + ?Sized> Encode for S {}

/// A [`Display`](fmt::Display) adapter over a [`Surface`], returned by
/// [`Encode::display`] and [`Encode::display_with`].
///
/// Formatting it emits the same bytes as [`Encode::encode_with`] with the
/// adapter's profile.
pub struct SurfaceDisplay<'a, S: Surface + ?Sized> {
    surface: &'a S,
    profile: Profile,
}

impl<S: Surface + ?Sized> fmt::Display for SurfaceDisplay<'_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // SGR/OSC sequences are ASCII and cell content is UTF-8, so the
        // encoded bytes are always valid UTF-8.
        let mut buf = Vec::new();
        encode_surface(self.surface, &mut buf, self.profile).map_err(|_| fmt::Error)?;
        let s = std::str::from_utf8(&buf).map_err(|_| fmt::Error)?;
        f.write_str(s)
    }
}

/// Encode `surface` into `w`, row by row, downsampling colors to `profile`.
fn encode_surface<S: Surface + ?Sized, W: Write>(
    surface: &S,
    w: &mut W,
    profile: Profile,
) -> io::Result<()> {
    match profile {
        Profile::Disabled => encode_impl::<false, false, _, _>(surface, w, std::convert::identity),
        Profile::Ascii => encode_impl::<true, false, _, _>(surface, w, std::convert::identity),
        Profile::TrueColor => encode_impl::<true, true, _, _>(surface, w, std::convert::identity),
        Profile::Ansi => {
            encode_impl::<true, true, _, _>(surface, w, |style| convert_style(style, Profile::Ansi))
        }
        Profile::Ansi256 => encode_impl::<true, true, _, _>(surface, w, |style| {
            convert_style(style, Profile::Ansi256)
        }),
    }
}

// Keep profile specializations separate instead of merging their stack frames.
#[inline(never)]
fn encode_impl<const STYLED: bool, const COLORS: bool, S: Surface + ?Sized, W: Write>(
    surface: &S,
    w: &mut W,
    convert: impl Fn(Style) -> Style,
) -> io::Result<()> {
    let bounds = surface.bounds();
    let default = Style::default();
    let x_end = bounds.x.saturating_add(bounds.width);
    let y_end = bounds.y.saturating_add(bounds.height);

    for (row, y) in (bounds.y..y_end).enumerate() {
        if row > 0 {
            w.write_all(b"\r\n")?;
        }

        // Trim trailing unstyled blank space: find the last column that is
        // visible, i.e. has real content or a non-empty style after
        // downsampling. A blank cell whose style is empty (a styled space with
        // a background still counts as visible) contributes nothing once the
        // row resets to default, so everything past `last_visible` is dropped.
        let last_visible = (bounds.x..x_end).rev().find(|&x| {
            surface.cell(Position::new(x, y)).is_some_and(|cell| {
                (!cell.is_blank() && !cell.is_placement())
                    || (STYLED
                        && ((if COLORS {
                            !cell.style().is_empty()
                        } else {
                            !cell.attrs.is_empty() || cell.underline != UnderlineStyle::None
                        }) || cell.link().is_some()))
            })
        });
        let Some(last_visible) = last_visible else {
            // Entirely blank row: emit nothing between the separators.
            continue;
        };

        // The pen starts each row in the default style with no open link.
        let mut raw = &Cell::BLANK;
        let mut pen = default;
        let mut link = None;
        for x in bounds.x..=last_visible {
            let Some(cell) = surface.cell(Position::new(x, y)) else {
                continue;
            };
            // Wide continuations carry no content of their own; the primary
            // cell already emitted the whole grapheme cluster.
            if cell.is_continuation() {
                continue;
            }

            // Convert only changed visual state. Links form an independent run.
            if STYLED {
                let changed = if COLORS {
                    cell.fg != raw.fg
                        || cell.bg != raw.bg
                        || cell.underline_color != raw.underline_color
                        || cell.attrs != raw.attrs
                        || cell.underline != raw.underline
                } else {
                    cell.attrs != pen.attrs || cell.underline != pen.underline
                };
                if changed {
                    let to = if COLORS {
                        convert(cell.style())
                    } else {
                        Style {
                            attrs: cell.attrs,
                            underline: cell.underline,
                            ..default
                        }
                    };
                    write_style_diff(w, &pen, &to)?;
                    raw = cell;
                    pen = to;
                }
                let to_link = cell.link();
                if link != to_link {
                    write_link(w, to_link)?;
                    link = to_link;
                }
            }
            w.write_all(if cell.is_placement() {
                b" "
            } else {
                cell.draw_bytes()
            })?;
        }

        // Return the row to the default style, closing any open SGR state and
        // hyperlink so the next row starts clean.
        if STYLED {
            write_style_diff(w, &pen, &default)?;
            if link.is_some() {
                write_link(w, None)?;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::{Buffer, SurfaceMut};
    use crate::cell::Cell;
    use crate::style::{RESET, Style};

    fn reset() -> &'static str {
        std::str::from_utf8(RESET).unwrap()
    }

    #[test]
    fn visual_and_link_runs_transition_independently() {
        use crate::color::Color;

        let open = "\x1b]8;id=run;https://x\x1b\\";
        let close = "\x1b]8;;\x1b\\";
        for (profile, red, blue) in [
            (Profile::TrueColor, "\x1b[31m", "\x1b[34m"),
            (Profile::Ascii, "", ""),
        ] {
            let mut buf = Buffer::new(5, 1);
            let link = crate::style::test_link("https://x", "id=run");
            let equal = crate::style::test_link("https://x", "id=run");
            for (x, text, style, target) in [
                (0, "a", Style::new().fg(Color::Red), Some(&link)),
                (1, "b", Style::new().fg(Color::Red), Some(&equal)),
                (2, "c", Style::new().fg(Color::Blue), Some(&link)),
                (3, "d", Style::new().fg(Color::Blue).bold(), None),
                (4, " ", Style::new().fg(Color::Blue).bold(), Some(&link)),
            ] {
                let mut cell = Cell::new(text, 1).with_style(style);
                cell.set_link(target.cloned());
                buf.set_cell((x, 0).into(), &cell);
            }
            assert_eq!(
                buf.display_with(profile).to_string(),
                format!("{red}{open}ab{blue}c\x1b[1m{close}d{open} \x1b[m{close}"),
                "{profile:?}"
            );
        }
    }

    #[test]
    fn placement_cells_encode_like_styled_blanks_for_each_profile() {
        use crate::color::Color;
        for (style, link) in [
            (Style::EMPTY, None),
            (
                Style::new().bold().bg(Color::Red),
                Some(crate::style::test_link("https://e.x", "")),
            ),
            (
                Style::EMPTY,
                Some(crate::style::test_link("https://e.x", "")),
            ),
        ] {
            let mut placements = Buffer::new(6, 2);
            let mut blanks = Buffer::new(6, 2);
            for buffer in [&mut placements, &mut blanks] {
                buffer.set((1, 0), &Cell::new("界", 2));
                buffer.set((4, 0), &Cell::new("Z", 1));
            }
            for pos in [(0, 0), (3, 0), (5, 0), (0, 1), (1, 1)] {
                let mut placement = Cell::placement(1).with_style(style);
                placement.set_link(link.clone());
                placements.set(pos, &placement);
                let mut blank = Cell::BLANK.with_style(style);
                blank.set_link(link.clone());
                blanks.set(pos, &blank);
            }
            for profile in [
                Profile::TrueColor,
                Profile::Ansi256,
                Profile::Ansi,
                Profile::Ascii,
                Profile::Disabled,
            ] {
                let expected = blanks.display_with(profile).to_string();
                assert_eq!(placements.display_with(profile).to_string(), expected);
                let mut bytes = Vec::new();
                placements.encode_with(&mut bytes, profile).unwrap();
                assert_eq!(bytes, expected.as_bytes());
            }
        }
    }

    #[test]
    fn styled_run_emits_one_opener_and_a_trailing_reset() {
        let mut buf = Buffer::new(2, 1);
        let bold = Style::new().bold();
        buf.set_cell((0, 0).into(), &Cell::new("h", 1).with_style(bold));
        buf.set_cell((1, 0).into(), &Cell::new("i", 1).with_style(bold));

        let out = buf.display().to_string();
        // The run shares a style, so the opener appears once before the text
        // and a single reset closes the row.
        assert!(out.contains("hi"), "content present: {out:?}");
        assert!(out.ends_with(reset()), "row reset: {out:?}");
        assert_eq!(out.matches(reset()).count(), 1, "single reset: {out:?}");
        assert_eq!(
            out.matches("\x1b[").count(),
            2,
            "one opener + reset: {out:?}"
        );
    }

    #[test]
    fn a_cell_that_stores_nothing_is_blanked_across_its_whole_width() {
        let mut buf = Buffer::new(5, 1);
        buf.set_cell((0, 0).into(), &Cell::new("A", 1));
        buf.set_cell(
            (1, 0).into(),
            &Cell::new("", 3).with_style(Style::new().bold()),
        );
        buf.set_cell((4, 0).into(), &Cell::new("B", 1));

        // The empty cell owns three columns, so it draws three blanks. Were
        // its content written as it stands, the row would lose them and `B`
        // would sit right beside `A`.
        let out = buf.display().to_string();
        assert!(out.contains("   "), "three blanks between: {out:?}");
        assert!(out.starts_with('A'), "row starts at A: {out:?}");
        assert!(out.ends_with(&format!("{}B", reset())), "B last: {out:?}");
    }

    #[test]
    fn wide_continuation_is_skipped() {
        let mut buf = Buffer::new(2, 1);
        buf.set_cell((0, 0).into(), &Cell::new("世", 2));
        // (1,0) is the continuation placeholder written by set_cell.
        let out = buf.display().to_string();
        // No stray empty content or extra cell after the wide grapheme.
        assert_eq!(out, "世");
    }

    #[test]
    fn encode_matches_display() {
        let mut buf = Buffer::new(2, 1);
        buf.set_cell(
            (0, 0).into(),
            &Cell::new("A", 1).with_style(Style::new().bold()),
        );
        let mut bytes = Vec::new();
        buf.encode(&mut bytes).unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), buf.display().to_string());
    }

    #[test]
    fn rows_are_crlf_separated_without_trailing_newline() {
        let buf = Buffer::new(1, 3);
        // Blank rows trim to empty, leaving just the CRLF separators.
        let out = buf.display().to_string();
        assert_eq!(out, "\r\n\r\n");
    }

    #[test]
    fn trailing_unstyled_spaces_are_trimmed() {
        let mut buf = Buffer::new(5, 1);
        buf.set_cell((0, 0).into(), &Cell::new("h", 1));
        buf.set_cell((1, 0).into(), &Cell::new("i", 1));
        // Columns 2..5 stay blank and unstyled, so they are trimmed.
        assert_eq!(buf.display().to_string(), "hi");
    }

    #[test]
    fn a_trailing_column_holding_nothing_trims_like_one_holding_a_space() {
        // Three cells that each put one space on the screen. `draw_bytes`
        // gives `b" "` for all three, so the trim has to drop all three.
        for tail in [Cell::BLANK, Cell::new(" ", 1), Cell::new("", 1)] {
            let mut buf = Buffer::new(5, 1);
            buf.set_cell((0, 0).into(), &Cell::new("h", 1));
            buf.set_cell((1, 0).into(), &tail);
            assert_eq!(buf.display().to_string(), "h", "tail {tail:?}");
        }
    }

    #[test]
    fn interior_blanks_are_kept_only_trailing_trimmed() {
        let mut buf = Buffer::new(5, 1);
        buf.set_cell((0, 0).into(), &Cell::new("a", 1));
        buf.set_cell((2, 0).into(), &Cell::new("b", 1));
        // The blank at column 1 is positional and kept; columns 3..5 trim.
        assert_eq!(buf.display().to_string(), "a b");
    }

    #[test]
    fn linked_trailing_spaces_close_at_each_row() {
        let mut buf = Buffer::new(4, 2);
        let mut space = Cell::BLANK;
        space.set_link(Some(crate::style::test_link("https://x", "")));
        for y in 0..2 {
            buf.set_cell((1, y).into(), &space);
        }
        assert_eq!(
            buf.display().to_string(),
            " \x1b]8;;https://x\x1b\\ \x1b]8;;\x1b\\\r\n \x1b]8;;https://x\x1b\\ \x1b]8;;\x1b\\"
        );
        assert_eq!(buf.display_with(Profile::Disabled).to_string(), "\r\n");
    }

    #[test]
    fn styled_trailing_space_is_not_trimmed() {
        use crate::color::Color;
        let mut buf = Buffer::new(3, 1);
        buf.set_cell((0, 0).into(), &Cell::new("a", 1));
        // A trailing space with a background is visible, so it survives.
        let bg = Style::new().bg(Color::Red);
        buf.set_cell((2, 0).into(), &Cell::new(" ", 1).with_style(bg));
        // "a", a positional blank, then the bg-styled space, then reset.
        assert_eq!(buf.display().to_string(), "a \x1b[41m \x1b[m");
    }

    #[test]
    fn disabled_profile_trims_styled_trailing_space() {
        use crate::color::{Color, Profile};
        let mut buf = Buffer::new(3, 1);
        buf.set_cell((0, 0).into(), &Cell::new("a", 1));
        let mut tail = Cell::new(" ", 1).with_style(Style::new().bg(Color::Red));
        tail.set_link(Some(crate::style::test_link(
            "https://example.test/tail",
            "",
        )));
        buf.set_cell((2, 0).into(), &tail);
        // Under Disabled the background is dropped, so the trailing space is
        // unstyled and gets trimmed along with the interior blank.
        assert_eq!(buf.display_with(Profile::Disabled).to_string(), "a");
    }

    #[test]
    fn profile_disabled_drops_all_styling() {
        use crate::color::{Color, Profile};
        let mut buf = Buffer::new(2, 1);
        let styled = Style::new().bold().fg(Color::Red);
        for (x, text) in ["h", "i"].into_iter().enumerate() {
            let mut cell = Cell::new(text, 1).with_style(styled);
            cell.set_link(Some(crate::style::test_link(
                "https://example.test/text",
                "",
            )));
            buf.set_cell((x as u16, 0).into(), &cell);
        }
        // Disabled strips every escape: only the text remains.
        assert_eq!(buf.display_with(Profile::Disabled).to_string(), "hi");
    }

    #[test]
    fn color_profiles_preserve_raw_transitions_and_merge_equal_palette_colors() {
        use crate::color::{Color, Profile};
        let mut buf = Buffer::new(6, 1);
        let colors = Style::new()
            .italic()
            .underline()
            .fg(Color::Rgb(255, 0, 0))
            .bg(Color::Rgb(0, 255, 0))
            .underline_color(Color::Rgb(0, 0, 255));
        let fg = colors.fg(Color::Rgb(254, 0, 0));
        let bg = fg.bg(Color::Rgb(0, 254, 0));
        let underline_color = bg.underline_color(Color::Rgb(0, 0, 254));
        let link = crate::style::test_link("https://x", "id=colors");
        let equal = crate::style::test_link("https://x", "id=colors");
        for (x, text, style, target) in [
            (0, "a", colors, Some(&link)),
            (1, "b", fg, Some(&equal)),
            (2, "c", bg, Some(&link)),
            (3, "d", underline_color, Some(&link)),
            (4, "e", Style::new().italic().underline(), None),
            (5, "f", Style::EMPTY, None),
        ] {
            let mut cell = Cell::new(text, 1).with_style(style);
            cell.set_link(target.cloned());
            buf.set_cell((x, 0).into(), &cell);
        }
        let open = "\x1b]8;id=colors;https://x\x1b\\";
        let close = "\x1b]8;;\x1b\\";
        for (profile, start, run) in [
            (
                Profile::TrueColor,
                "\x1b[3;4;38;2;255;0;0;48;2;0;255;0;58:2::0:0:255m",
                "a\x1b[38;2;254;0;0mb\x1b[48;2;0;254;0mc\x1b[58:2::0:0:254md",
            ),
            (
                Profile::Ansi256,
                "\x1b[3;4;38;5;196;48;5;46;58:5:21m",
                "abcd",
            ),
            (Profile::Ansi, "\x1b[3;4;91;102;58:5:12m", "abcd"),
        ] {
            assert_eq!(
                buf.display_with(profile).to_string(),
                format!("{start}{open}{run}\x1b[39;49;59m{close}e\x1b[mf"),
                "{profile:?}"
            );
        }
    }

    #[test]
    fn profile_ascii_keeps_visual_and_link_transitions_but_drops_colors() {
        use crate::color::{Color, Profile};
        let mut buf = Buffer::new(10, 1);
        let colors = Style::new()
            .fg(Color::Rgb(10, 20, 30))
            .bg(Color::Red)
            .underline_color(Color::Blue);
        let decorated = colors.bold().underline_style(UnderlineStyle::Curly);
        let fg = decorated.fg(Color::Green);
        let bg = fg.bg(Color::Yellow);
        let underline_color = bg.underline_color(Color::Cyan);
        let link = crate::style::test_link("https://x", "id=ascii");
        let equal = crate::style::test_link("https://x", "id=ascii");
        for (x, text, style, target) in [
            (0, "a", colors, None),
            (1, "b", decorated, Some(&link)),
            (2, "c", fg, Some(&equal)),
            (3, "d", bg, Some(&link)),
            (4, "e", underline_color, Some(&link)),
            (5, "f", underline_color, None),
            (
                6,
                "g",
                underline_color.underline_style(UnderlineStyle::Dotted),
                None,
            ),
            (7, "h", colors, Some(&link)),
            (8, " ", colors, Some(&link)),
            (9, " ", colors, None),
        ] {
            let mut cell = Cell::new(text, 1).with_style(style);
            cell.set_link(target.cloned());
            buf.set_cell((x, 0).into(), &cell);
        }
        let open = "\x1b]8;id=ascii;https://x\x1b\\";
        let close = "\x1b]8;;\x1b\\";
        assert_eq!(
            buf.display_with(Profile::Ascii).to_string(),
            format!("a\x1b[1;4:3m{open}bcde{close}f\x1b[4:4mg\x1b[m{open}h {close}")
        );
    }

    #[test]
    fn truecolor_profile_matches_default() {
        use crate::color::{Color, Profile};
        let mut buf = Buffer::new(2, 1);
        let styled = Style::new().fg(Color::Rgb(1, 2, 3));
        for (x, text) in ["h", "i"].into_iter().enumerate() {
            let mut cell = Cell::new(text, 1).with_style(styled);
            cell.set_link(Some(crate::style::test_link("https://e.x", "")));
            buf.set_cell((x as u16, 0).into(), &cell);
        }
        assert_eq!(
            buf.display_with(Profile::TrueColor).to_string(),
            buf.display().to_string(),
        );
    }
}
