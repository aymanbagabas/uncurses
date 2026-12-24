//! [`TextSurface`] — text drawing as an extension of any mutable surface.
//!
//! [`SurfaceMut`](crate::buffer::SurfaceMut) reads and writes cells; it does
//! not decide how many cells a string occupies. `TextSurface` adds that policy
//! layer. Implementors provide a [width mode](TextSurface::width_mode) and
//! [East-Asian Ambiguous policy](TextSurface::eaw_wide); the default `set_str`
//! family segments the input into grapheme clusters and paints each with a
//! [`Pen`] value. A [`Style`](crate::style::Style) converts directly to
//! `Pen` when text has no link.
//!
//! The default methods paint text **literally**: inline SGR (`CSI … m`) and
//! OSC 8 hyperlink sequences are not interpreted, so they are segmented and
//! drawn like any other text. Reach for [`Painter`](super::Painter) — itself a
//! `TextSurface` — when a string should be parsed for inline style and
//! hyperlink escapes. Newline and carriage return still move the paint cursor
//! within the active clip rectangle.
//!
//! Use this trait when writing widgets, layout helpers, or tests that should
//! accept any text-capable destination:
//!
//! ```rust,ignore
//! fn label(surface: &mut impl TextSurface, at: Position, text: &str, pen: Pen) {
//!     surface.set_str(at, text, pen);
//! }
//! ```

use super::{Pen, WidthMode, WidthPolicy, WrapMode, grapheme_cells};
use crate::ansi::ascii::printable_prefix;
use crate::buffer::SurfaceMut;
use crate::cell::Cell;
use crate::layout::{Position, Rect, overruns};

/// A [`SurfaceMut`] with a text-measurement policy and string-painting helpers.
///
/// Implement this for surface types that can accept styled text. The only
/// required decisions are [`width_mode`](Self::width_mode), which controls how
/// grapheme clusters are measured, and [`eaw_wide`](Self::eaw_wide), which
/// controls East-Asian Ambiguous code points.
///
/// The default `set_str` family paints text literally: each grapheme cluster is
/// drawn with the given [`Pen`] value and inline SGR / OSC 8 escapes are not
/// interpreted. Use [`Painter`](super::Painter), which is itself a
/// `TextSurface`, to parse inline style and hyperlink escapes. Newline and
/// carriage return move the paint cursor within the active clip rectangle.
pub trait TextSurface: SurfaceMut {
    /// Return the width-measurement mode used when shaping strings.
    ///
    /// [`WidthMode::Wc`] sums the code points of each grapheme cluster;
    /// [`WidthMode::Grapheme`] measures the whole cluster. The selected mode is
    /// used by the `set_str` family and [`str_width`](Self::str_width).
    ///
    /// This method is pure policy lookup. It should not inspect or mutate the
    /// surface contents.
    fn width_mode(&self) -> WidthMode;

    /// Return the East-Asian Ambiguous width policy for this surface.
    ///
    /// When `true`, code points whose East-Asian-Width property is
    /// `Ambiguous` are measured as two cells. When `false`, they are measured
    /// as one. The flag is passed to [`char_width`](super::char_width) and
    /// [`grapheme_width`](super::grapheme_width) by all text operations.
    fn eaw_wide(&self) -> bool;

    /// Return the complete text-width policy for this surface.
    ///
    /// The policy combines [`width_mode`](Self::width_mode) and
    /// [`eaw_wide`](Self::eaw_wide).
    fn width_policy(&self) -> WidthPolicy {
        WidthPolicy::new(self.width_mode(), self.eaw_wide())
    }

    /// Paint `s` at `pos`, clipped to the surface bounds.
    ///
    /// Every cell painted gets `pen`. This default implementation paints
    /// *literally*: escape sequences in `s` are drawn as visible characters,
    /// not interpreted. For SGR/OSC 8-aware painting that turns inline escapes
    /// into styling, wrap the surface in a [`Painter`](super::Painter). Newline
    /// moves to the next row at the surface's left edge; carriage return moves
    /// to that left edge on the current row. If a non-zero-width grapheme
    /// cluster would cross the right edge, the rest of that row is dropped and
    /// painting resumes on the next row.
    ///
    /// # Parameters
    ///
    /// * `pos` — starting cell position.
    /// * `s` — UTF-8 string to paint. Escape sequences are drawn literally.
    /// * `pen` — visual style and optional hyperlink for painted cells.
    ///
    /// # Returns
    ///
    /// The cursor position immediately after the last written cell, or the
    /// position where painting stopped. The returned position may be outside
    /// the surface when input reaches the bottom edge.
    ///
    /// # Errors and panics
    ///
    /// This method does not return errors and does not intentionally panic.
    ///
    /// # Usage note
    ///
    /// Use [`set_str_wrap`](Self::set_str_wrap) when text should continue on
    /// following rows instead of truncating at the right edge.
    fn set_str(&mut self, pos: impl Into<Position>, s: &str, pen: impl Into<Pen>) -> Position {
        let (mode, eaw) = (self.width_mode(), self.eaw_wide());
        let clip = self.bounds();
        let pen = pen.into();
        paint_literal(
            self,
            pos.into(),
            clip,
            s,
            WrapMode::Truncate,
            mode,
            eaw,
            &pen,
        )
    }

    /// Paint `s` at `pos` with an explicit right-edge behavior.
    ///
    /// This is the same operation as [`set_str`](Self::set_str), except
    /// `wrap` decides what happens when a non-zero-width grapheme cluster would
    /// cross the surface's right edge: [`WrapMode::Truncate`] stops, and
    /// [`WrapMode::Wrap`] continues at the left edge of the next row until the
    /// bottom edge is reached.
    ///
    /// # Parameters
    ///
    /// * `pos` — starting cell position.
    /// * `s` — UTF-8 string to paint.
    /// * `wrap` — wrapping policy at the right edge.
    /// * `pen` — visual style and optional hyperlink for painted cells.
    ///
    /// # Returns
    ///
    /// The cursor position immediately after the last written cell, or where
    /// painting stopped.
    ///
    /// # Errors and panics
    ///
    /// This method does not return errors and does not intentionally panic.
    fn set_str_wrap(
        &mut self,
        pos: impl Into<Position>,
        s: &str,
        wrap: WrapMode,
        pen: impl Into<Pen>,
    ) -> Position {
        let (mode, eaw) = (self.width_mode(), self.eaw_wide());
        let clip = self.bounds();
        let pen = pen.into();
        paint_literal(self, pos.into(), clip, s, wrap, mode, eaw, &pen)
    }

    /// Paint `s` inside `rect`, clipped to the surface bounds.
    ///
    /// Painting starts at `rect`'s top-left corner and is clipped to
    /// `rect ∩ self.bounds()`. Newline and carriage return use `rect`'s left
    /// edge as the return column. If a non-zero-width grapheme cluster would
    /// cross `rect`'s right edge, the rest of that row is dropped and painting
    /// resumes on the next row.
    ///
    /// # Parameters
    ///
    /// * `rect` — clipping rectangle and starting origin.
    /// * `s` — UTF-8 string to paint.
    /// * `pen` — visual style and optional hyperlink for painted cells.
    ///
    /// # Returns
    ///
    /// The cursor position immediately after the last written cell, or where
    /// painting stopped.
    ///
    /// # Errors and panics
    ///
    /// This method does not return errors and does not intentionally panic.
    fn set_str_rect(&mut self, rect: impl Into<Rect>, s: &str, pen: impl Into<Pen>) -> Position {
        let (mode, eaw) = (self.width_mode(), self.eaw_wide());
        let rect = rect.into();
        let clip = rect.intersection(self.bounds());
        let pen = pen.into();
        paint_literal(
            self,
            rect.position(),
            clip,
            s,
            WrapMode::Truncate,
            mode,
            eaw,
            &pen,
        )
    }

    /// Paint `s` inside `rect` with an explicit right-edge behavior.
    ///
    /// This is the rectangular form of [`set_str_wrap`](Self::set_str_wrap).
    /// [`WrapMode::Wrap`] flows to the next row at `rect`'s left edge;
    /// [`WrapMode::Truncate`] stops at `rect`'s right edge.
    ///
    /// # Parameters
    ///
    /// * `rect` — clipping rectangle and starting origin.
    /// * `s` — UTF-8 string to paint.
    /// * `wrap` — wrapping policy at the rectangle's right edge.
    /// * `pen` — visual style and optional hyperlink for painted cells.
    ///
    /// # Returns
    ///
    /// The cursor position immediately after the last written cell, or where
    /// painting stopped.
    ///
    /// # Errors and panics
    ///
    /// This method does not return errors and does not intentionally panic.
    fn set_str_rect_wrap(
        &mut self,
        rect: impl Into<Rect>,
        s: &str,
        wrap: WrapMode,
        pen: impl Into<Pen>,
    ) -> Position {
        let (mode, eaw) = (self.width_mode(), self.eaw_wide());
        let rect = rect.into();
        let clip = rect.intersection(self.bounds());
        let pen = pen.into();
        paint_literal(self, rect.position(), clip, s, wrap, mode, eaw, &pen)
    }

    /// Paint `s` at `pos`, truncating with a `tail` indicator on overflow.
    ///
    /// When a cluster would cross the surface's right edge, the rest of that
    /// row is dropped and `tail` is stamped over its trailing columns, ending
    /// at the right edge. Painting resumes on the next row if `s` continues
    /// past a newline, so a multi-line `s` can stamp one tail per overflowing
    /// row. The tail appears only on rows that actually overflow. `tail` is
    /// painted literally with `tail_pen`; `s` uses `s_pen`. Use
    /// [`Painter`](super::Painter) to interpret inline escapes in either
    /// string. A tail wider than the surface is dropped in favor of a hard
    /// truncate.
    ///
    /// # Parameters
    ///
    /// * `pos` — starting cell position.
    /// * `s` — UTF-8 string to paint.
    /// * `s_pen` — visual style and optional hyperlink for the main text.
    /// * `tail` — truncation indicator, painted when `s` overflows.
    /// * `tail_pen` — visual style and optional hyperlink for the tail.
    ///
    /// # Returns
    ///
    /// The cursor position immediately after the last written cell, or where
    /// painting stopped.
    ///
    /// # Errors and panics
    ///
    /// This method does not return errors and does not intentionally panic.
    fn set_str_truncate(
        &mut self,
        pos: impl Into<Position>,
        s: &str,
        s_pen: impl Into<Pen>,
        tail: &str,
        tail_pen: impl Into<Pen>,
    ) -> Position {
        let (mode, eaw) = (self.width_mode(), self.eaw_wide());
        let clip = self.bounds();
        let s_pen = s_pen.into();
        let tail_pen = tail_pen.into();
        paint_literal_truncate(
            self,
            pos.into(),
            clip,
            s,
            &s_pen,
            tail,
            &tail_pen,
            mode,
            eaw,
        )
    }

    /// Paint `s` inside `rect`, truncating with a `tail` indicator on overflow.
    ///
    /// This is the rectangular form of [`set_str_truncate`](Self::set_str_truncate):
    /// the clip rectangle is `rect ∩ self.bounds()`, and a tail is stamped at
    /// `rect`'s right edge on each row that overflows it.
    ///
    /// # Parameters
    ///
    /// * `rect` — clipping rectangle and starting origin.
    /// * `s` — UTF-8 string to paint.
    /// * `s_pen` — visual style and optional hyperlink for the main text.
    /// * `tail` — truncation indicator, painted when `s` overflows.
    /// * `tail_pen` — visual style and optional hyperlink for the tail.
    ///
    /// # Returns
    ///
    /// The cursor position immediately after the last written cell, or where
    /// painting stopped.
    ///
    /// # Errors and panics
    ///
    /// This method does not return errors and does not intentionally panic.
    fn set_str_rect_truncate(
        &mut self,
        rect: impl Into<Rect>,
        s: &str,
        s_pen: impl Into<Pen>,
        tail: &str,
        tail_pen: impl Into<Pen>,
    ) -> Position {
        let (mode, eaw) = (self.width_mode(), self.eaw_wide());
        let rect = rect.into();
        let clip = rect.intersection(self.bounds());
        let s_pen = s_pen.into();
        let tail_pen = tail_pen.into();
        paint_literal_truncate(
            self,
            rect.position(),
            clip,
            s,
            &s_pen,
            tail,
            &tail_pen,
            mode,
            eaw,
        )
    }

    /// Measure the display width of `s` in terminal columns.
    ///
    /// The measurement segments `s` into grapheme clusters under this
    /// surface's [`width_mode`](Self::width_mode) and
    /// [`eaw_wide`](Self::eaw_wide) policy and sums their widths. Like the
    /// default `set_str` family, this does **not** interpret inline escape
    /// sequences: an SGR or OSC 8 sequence in `s` is measured as the width of
    /// its visible bytes. Use [`Painter`](super::Painter), whose `str_width`
    /// skips recognized escapes, to measure escape-bearing text.
    ///
    /// # Parameters
    ///
    /// * `s` — string to measure.
    ///
    /// # Returns
    ///
    /// The display width in cells, saturated at `u16::MAX`.
    ///
    /// # Errors and panics
    ///
    /// This method does not fail or intentionally panic.
    fn str_width(&self, s: &str) -> u16 {
        self.grapheme_cells(s)
            .fold(0u16, |acc, (_, w)| acc.saturating_add(u16::from(w)))
    }

    /// Measure one extended grapheme cluster in cells under this surface's
    /// width mode and East-Asian Ambiguous policy.
    ///
    /// # Parameters
    ///
    /// * `g` — a single grapheme cluster.
    ///
    /// # Returns
    ///
    /// The cluster width in cells, normally `0`, `1`, or `2`.
    ///
    /// # Errors and panics
    ///
    /// This method does not fail or intentionally panic.
    fn grapheme_width(&self, g: &str) -> u8 {
        self.width_mode().grapheme_width(g, self.eaw_wide())
    }

    /// Iterate `s` as `(cluster, width)` pairs under this surface's width mode
    /// and East-Asian Ambiguous policy.
    ///
    /// # Parameters
    ///
    /// * `s` — UTF-8 string to segment and measure.
    ///
    /// # Returns
    ///
    /// An iterator yielding borrowed cluster slices and their cell widths.
    ///
    /// # Errors and panics
    ///
    /// This method does not fail or intentionally panic.
    fn grapheme_cells<'a>(&self, s: &'a str) -> impl Iterator<Item = (&'a str, u8)> {
        grapheme_cells(s, self.width_mode(), self.eaw_wide())
    }
}

pub(crate) fn literal_width(s: &str, mode: WidthMode, eaw_wide: bool) -> u16 {
    let printable = printable_prefix(s.as_bytes());
    if printable == s.len() {
        return s.len().min(usize::from(u16::MAX)) as u16;
    }
    // Each printable ASCII byte is a one-cell cluster, except that the last
    // one can join the marks that follow it.
    let ascii = printable.saturating_sub(1);
    grapheme_cells(&s[ascii..], mode, eaw_wide)
        .fold(ascii.min(usize::from(u16::MAX)) as u16, |acc, (_, w)| {
            acc.saturating_add(u16::from(w))
        })
}

/// A literal truncation tail: indicator text, its starting style, and its
/// measured cell width.
struct LiteralTail<'a> {
    text: &'a str,
    pen: &'a Pen,
    width: u16,
}

/// Paint `s` literally, clipped to `clip`, with `wrap` behavior at the right
/// edge. Each grapheme cluster is drawn with `pen`; inline escapes are not
/// interpreted (they are segmented and drawn like any other text). Newline and
/// carriage return reposition within `clip`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_literal<S: SurfaceMut + ?Sized>(
    target: &mut S,
    start: Position,
    clip: Rect,
    s: &str,
    wrap: WrapMode,
    mode: WidthMode,
    eaw_wide: bool,
    pen: &Pen,
) -> Position {
    let width = if matches!(s.as_bytes(), [b' '..=b'~']) {
        1
    } else {
        let mut chars = s.chars();
        match (chars.next(), chars.next()) {
            (Some(ch), None) if !ch.is_control() => mode.grapheme_width(s, eaw_wide),
            _ => 0,
        }
    };
    if width > 0 && clip.contains(start) && !overruns(start.x, u16::from(width), clip.right()) {
        let mut cell = Cell::new(s, width).with_style(pen.style);
        cell.set_link(pen.link.clone());
        target.set_cell(start, &cell);
        return Position::new(start.x + u16::from(width), start.y);
    }
    paint_literal_inner(target, start, clip, s, wrap, mode, eaw_wide, pen, None)
}

/// Paint `s` literally with [`WrapMode::Truncate`], stamping `tail` on overflow.
///
/// The main text is drawn with `s_pen`; the tail is drawn with
/// `tail_pen`. The tail is dropped (hard truncate) when it is empty or wider
/// than the clip.
#[allow(clippy::too_many_arguments)]
fn paint_literal_truncate<S: SurfaceMut + ?Sized>(
    target: &mut S,
    start: Position,
    clip: Rect,
    s: &str,
    s_pen: &Pen,
    tail_text: &str,
    tail_pen: &Pen,
    mode: WidthMode,
    eaw_wide: bool,
) -> Position {
    if clip.is_empty() {
        return start;
    }
    let tail_w = literal_width(tail_text, mode, eaw_wide);
    let tail = if tail_w == 0 || tail_w > clip.width {
        None
    } else {
        Some(LiteralTail {
            text: tail_text,
            pen: tail_pen,
            width: tail_w,
        })
    };
    paint_literal_inner(
        target,
        start,
        clip,
        s,
        WrapMode::Truncate,
        mode,
        eaw_wide,
        s_pen,
        tail,
    )
}

#[allow(clippy::too_many_arguments)]
fn paint_literal_inner<S: SurfaceMut + ?Sized>(
    target: &mut S,
    start: Position,
    clip: Rect,
    s: &str,
    wrap: WrapMode,
    mode: WidthMode,
    eaw_wide: bool,
    pen: &Pen,
    tail: Option<LiteralTail<'_>>,
) -> Position {
    let available = usize::from(clip.right().saturating_sub(start.x));
    if (s.len() <= available || wrap == WrapMode::Truncate)
        && clip.contains(start)
        && printable_prefix(s.as_bytes()) == s.len()
    {
        let len = s.len().min(available);
        let mut cell = Cell::new("", 1).with_style(pen.style);
        cell.set_link(pen.link.clone());
        let mut x = start.x;
        for i in 0..len {
            cell.content = s[i..i + 1].into();
            target.set_cell(Position::new(x, start.y), &cell);
            x += 1;
        }
        if s.len() > len
            && let Some(tail) = &tail
        {
            stamp_literal_tail(target, tail, clip, start.y, mode, eaw_wide);
        }
        return Position::new(x, start.y);
    }
    paint_literal_clusters(target, start, clip, s, wrap, mode, eaw_wide, pen, tail)
}

#[allow(clippy::too_many_arguments)]
fn paint_literal_clusters<S: SurfaceMut + ?Sized>(
    target: &mut S,
    start: Position,
    clip: Rect,
    s: &str,
    wrap: WrapMode,
    mode: WidthMode,
    eaw_wide: bool,
    pen: &Pen,
    tail: Option<LiteralTail<'_>>,
) -> Position {
    if clip.is_empty() || start.y >= clip.bottom() {
        return start;
    }
    let mut x = start.x;
    let mut y = start.y;
    // Truncation is per row: once a row overflows, clusters are dropped until
    // `\n` or `\r` puts the cursor back inside the clip.
    let mut truncated = false;

    for (cluster, w) in grapheme_cells(s, mode, eaw_wide) {
        // Extended grapheme segmentation joins CR LF into a single cluster, so
        // it has to be matched alongside a lone `\n` or it reads as zero-width
        // filler and never breaks the line.
        if cluster == "\n" || cluster == "\r\n" {
            y = y.saturating_add(1);
            x = clip.left();
            truncated = false;
            if y >= clip.bottom() {
                return Position::new(x, y);
            }
            continue;
        }
        if cluster == "\r" {
            x = clip.left();
            truncated = false;
            continue;
        }
        if truncated || w == 0 {
            continue;
        }
        let cw = w;
        let w = u16::from(w);
        if overruns(x, w, clip.right()) {
            match wrap {
                WrapMode::Truncate => {
                    if let Some(t) = &tail {
                        stamp_literal_tail(target, t, clip, y, mode, eaw_wide);
                        x = clip.right();
                    }
                    truncated = true;
                    continue;
                }
                WrapMode::Wrap => {
                    y = y.saturating_add(1);
                    x = clip.left();
                    if y >= clip.bottom() {
                        return Position::new(x, y);
                    }
                    if overruns(x, w, clip.right()) {
                        return Position::new(x, y);
                    }
                }
            }
        }
        if clip.contains(Position::new(x, y)) {
            let mut cell = Cell::new(cluster, cw).with_style(pen.style);
            cell.set_link(pen.link.clone());
            target.set_cell(Position::new(x, y), &cell);
        }
        x += w;
    }
    Position::new(x, y)
}

/// Stamp `tail` over the trailing `tail.width` columns of row `y`, ending at
/// `clip`'s right edge, painted literally with the tail's style.
fn stamp_literal_tail<S: SurfaceMut + ?Sized>(
    target: &mut S,
    tail: &LiteralTail<'_>,
    clip: Rect,
    y: u16,
    mode: WidthMode,
    eaw_wide: bool,
) {
    let tail_x = clip.right().saturating_sub(tail.width);
    let sub = Rect::new(tail_x, y, tail.width, 1).intersection(clip);
    paint_literal_inner(
        target,
        Position::new(tail_x, y),
        sub,
        tail.text,
        WrapMode::Truncate,
        mode,
        eaw_wide,
        tail.pen,
        None,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::{Buffer, Surface, TextBuffer};
    use crate::color::Color;
    use crate::style::{Link, Style};
    use std::sync::Arc;

    #[test]
    fn matching_text_creates_a_local_override_on_read_through_surfaces() {
        use crate::buffer::Bounded;

        struct ReadThrough {
            inherited: Cell,
            local: Option<Cell>,
        }

        impl Bounded for ReadThrough {
            fn bounds(&self) -> Rect {
                Rect::new(0, 0, 1, 1)
            }
        }

        impl Surface for ReadThrough {
            type Read<'cell>
                = &'cell Cell
            where
                Self: 'cell;
            fn cell(&self, pos: Position) -> Option<Self::Read<'_>> {
                self.contains(pos)
                    .then(|| self.local.as_ref().unwrap_or(&self.inherited))
            }
        }

        impl SurfaceMut for ReadThrough {
            fn set_cell(&mut self, pos: Position, cell: &Cell) {
                if self.contains(pos) {
                    self.local = Some(cell.clone());
                }
            }

            type Edit<'cell>
                = &'cell mut Cell
            where
                Self: 'cell;
            fn cell_mut(&mut self, pos: Position) -> Option<Self::Edit<'_>> {
                if self.contains(pos) {
                    self.local.as_mut()
                } else {
                    None
                }
            }
        }

        impl TextSurface for ReadThrough {
            fn width_mode(&self) -> WidthMode {
                WidthMode::Wc
            }

            fn eaw_wide(&self) -> bool {
                false
            }
        }

        for text in ["A", "A\u{301}"] {
            for stale_link in [false, true] {
                let expected = Cell::new(text, 1).with_style(Style::new().fg(Color::Green));
                let mut surface = ReadThrough {
                    inherited: expected.clone(),
                    local: None,
                };
                if stale_link {
                    surface
                        .inherited
                        .set_link(Some(crate::style::test_link("https://old", "")));
                }
                assert_eq!(surface.inherited == expected, !stale_link);
                assert_eq!(
                    surface.set_str((0, 0), text, expected.style()),
                    Position::new(1, 0)
                );
                surface.inherited = Cell::new("Z", 1);
                assert_eq!(
                    surface.cell((0, 0).into()),
                    Some(&expected),
                    "{text:?}, stale_link={stale_link}"
                );
            }
        }
    }

    #[test]
    fn literal_shortcuts_preserve_general_positions_and_cells() {
        let pen = Pen::new()
            .with_style(Style::new().fg(Color::Green))
            .with_link(crate::style::test_link("https://example.test/paint", ""));
        let mut initial = Buffer::new(8, 3);
        initial.set((2, 1), &Cell::new("界", 2));
        for mode in [WidthMode::Wc, WidthMode::Grapheme] {
            for eaw in [false, true] {
                for wrap in [WrapMode::Truncate, WrapMode::Wrap] {
                    for clip in [Rect::new(1, 1, 6, 2), Rect::new(1, 1, 0, 0)] {
                        for start in [(0, 0), (1, 1), (2, 1), (3, 1), (6, 1), (7, 1), (1, 3)] {
                            for text in [
                                "",
                                "A",
                                " ",
                                "é",
                                "¡",
                                "界",
                                "👩",
                                "\u{301}",
                                "\u{200d}",
                                "\n",
                                "\r",
                                "\r\n",
                                "\t",
                                "\u{7f}",
                                "A\u{301}",
                                "👩\u{200d}💻",
                                "AB",
                                "ABCDEF",
                                "ABCDEFGH",
                            ] {
                                let mut fast = initial.clone();
                                let mut general = initial.clone();
                                let fast_end = paint_literal(
                                    &mut fast,
                                    start.into(),
                                    clip,
                                    text,
                                    wrap,
                                    mode,
                                    eaw,
                                    &pen,
                                );
                                let general_end = paint_literal_clusters(
                                    &mut general,
                                    start.into(),
                                    clip,
                                    text,
                                    wrap,
                                    mode,
                                    eaw,
                                    &pen,
                                    None,
                                );
                                assert_eq!(fast_end, general_end, "{text:?}, {start:?}, {mode:?}");
                                for y in 0..3 {
                                    assert_eq!(
                                        fast.line(y),
                                        general.line(y),
                                        "{text:?}, {start:?}, {mode:?}, row {y}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn printable_ascii_truncates_to_the_clip_and_stamps_the_tail() {
        let mut buffer = TextBuffer::new(8, 1);
        let body = Pen::new().with_style(Style::new().fg(Color::Green));
        let tail = Pen::new().with_style(Style::new().fg(Color::Red));
        let end = buffer.set_str_rect_truncate(
            Rect::new(2, 0, 4, 1),
            "abcdefghijklmnopqrstuvwxyz",
            body.style,
            "..",
            tail.style,
        );
        assert_eq!(end, Position::new(6, 0));
        for (x, cell) in [
            (1, Cell::BLANK),
            (2, Cell::new("a", 1).with_style(body.style)),
            (3, Cell::new("b", 1).with_style(body.style)),
            (4, Cell::new(".", 1).with_style(tail.style)),
            (5, Cell::new(".", 1).with_style(tail.style)),
            (6, Cell::BLANK),
        ] {
            assert_eq!(buffer.cell((x, 0).into()), Some(&cell));
        }
    }

    #[test]
    fn narrow_updates_own_borrowed_clusters_and_replace_links() {
        let expected = format!("e{}", "\u{301}".repeat(40));
        let mut buffer = TextBuffer::new(4, 1);
        {
            let borrowed = expected.clone();
            let style = Style::new().fg(Color::Green);
            assert_eq!(buffer.set_str((0, 0), &borrowed, style), (1, 0).into());
            buffer
                .cell_mut((0, 0).into())
                .unwrap()
                .set_link(Some(crate::style::test_link(
                    "https://example.test",
                    "id=owned",
                )));
        }
        let cell = buffer.cell((0, 0).into()).unwrap();
        assert_eq!(cell.content(), expected);
        assert_eq!(cell.link.as_deref().unwrap().url, "https://example.test");

        buffer.set_str((0, 0), "x", Style::EMPTY);
        let cell = buffer.cell((0, 0).into()).unwrap();
        assert_eq!(cell.content(), "x");
        assert_eq!(cell.style(), Style::EMPTY);
        assert!(cell.link().is_none());
    }

    #[test]
    fn paint_links_wrapped_cells_and_keeps_tail_link_independent() {
        let text_link = Arc::new(Link {
            url: "https://example.test/text".into(),
            params: "id=text".into(),
        });
        let text_paint = Pen::new()
            .with_style(Style::new().fg(Color::Green).underline())
            .with_link(text_link.clone());
        let mut buffer = TextBuffer::new(3, 2);
        buffer.set_str_wrap((0, 0), "ab界c", WrapMode::Wrap, text_paint.clone());

        for pos in [(0, 0), (1, 0), (0, 1), (1, 1), (2, 1)] {
            assert_eq!(buffer.cell(pos.into()).unwrap().link(), Some(&text_link));
        }
        assert!(buffer.cell((1, 1).into()).unwrap().is_continuation());
        assert!(Arc::ptr_eq(
            buffer.cell((0, 1).into()).unwrap().link().unwrap(),
            buffer.cell((1, 1).into()).unwrap().link().unwrap()
        ));
        assert_eq!(
            buffer.cell((0, 1).into()).unwrap().style(),
            text_paint.style
        );

        let tail_link = Arc::new(Link {
            url: "https://example.test/tail".into(),
            params: String::new(),
        });
        let mut buffer = TextBuffer::new(3, 1);
        buffer.set_str_truncate(
            (0, 0),
            "abcdef",
            text_paint,
            ".",
            Pen::new()
                .with_style(Style::new().fg(Color::Red))
                .with_link(tail_link.clone()),
        );
        assert_eq!(buffer.cell((0, 0).into()).unwrap().link(), Some(&text_link));
        assert_eq!(buffer.cell((1, 0).into()).unwrap().link(), Some(&text_link));
        assert_eq!(buffer.cell((2, 0).into()).unwrap().link(), Some(&tail_link));
        assert_eq!(buffer.cell((2, 0).into()).unwrap().content(), ".");
    }

    #[test]
    fn link_values_convert_into_text_paints() {
        let mut buffer = TextBuffer::new(2, 1);
        buffer.set_str(
            (0, 0),
            "a",
            Link {
                url: "https://example.test/owned".into(),
                params: String::new(),
            },
        );
        let shared_link = Arc::new(Link {
            url: "https://example.test/shared".into(),
            params: String::new(),
        });
        buffer.set_str((1, 0), "b", shared_link.clone());

        assert_eq!(
            buffer.cell((0, 0).into()).unwrap().link().unwrap().url,
            "https://example.test/owned"
        );
        assert!(Arc::ptr_eq(
            buffer.cell((1, 0).into()).unwrap().link().unwrap(),
            &shared_link
        ));
    }

    /// `right()` is exclusive and saturates at `u16::MAX`, so a row that ends
    /// at the top of the address space can leave `x` equal to it. Adding the
    /// next cluster's width there overflowed and panicked.
    #[test]
    fn a_row_ending_at_the_last_addressable_column_truncates_instead_of_panicking() {
        let mut buf = TextBuffer::new(u16::MAX, 1);
        let s: String = "a".repeat(usize::from(u16::MAX) + 8);
        buf.set_str((0, 0), &s, Style::default());

        // A cluster that claims many columns has a wider window in which to
        // overflow, so check it lands on the same truncating path.
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}";
        let mut wide = TextBuffer::new(u16::MAX, 1);
        wide.set_str(
            (0, 0),
            &"a".repeat(usize::from(u16::MAX) - 2),
            Style::default(),
        );
        wide.set_str((u16::MAX - 2, 0), family, Style::default());
    }
}
