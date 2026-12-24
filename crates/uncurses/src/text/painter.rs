//! [`Painter`] — styled string painting into a mutable surface.
//!
//! A painter owns no cells and no style. It temporarily binds a
//! [`SurfaceMut`](crate::buffer::SurfaceMut), a [`WidthMode`], and an
//! East-Asian Ambiguous policy. Calls to
//! [`set_str`](Painter::set_str) or [`set_str_rect`](Painter::set_str_rect)
//! tokenize the input into text clusters, inline escapes, and control bytes,
//! then write terminal cells into the target.
//!
//! Construct a painter over any [`TextSurface`]:
//!
//! ```rust,ignore
//! use uncurses::text::Painter;
//! use uncurses::style::Style;
//!
//! Painter::new(&mut surface)
//!     .set_str((0, 0), "hello \x1b[1mworld\x1b[m", Style::default());
//! ```
//!
//! ## Style and hyperlink state
//!
//! Each paint call takes a base [`Pen`]. Inline SGR sequences build a visual
//! style as the string is scanned, and each cell inherits it onto the base
//! style. Inline fields win, and the base fills any unset fields. An inline
//! reset (`\x1b[0m`) clears the inline style, so later cells use the base.
//! The base link applies until an inline OSC 8 sequence changes it. SGR resets
//! preserve the active link, and an OSC 8 close clears it.
//! The painter keeps no style of its own between calls: every call starts with
//! an empty inline style over the base pen, so calls are independent.
//!
//! ## Cells, clipping, and wrapping
//!
//! Each non-zero-width grapheme cluster becomes one
//! [`Cell`](crate::cell::Cell) holding the whole cluster, with its measured
//! width. A cluster wider than one column occupies a primary cell plus the
//! `width - 1` continuation cells maintained by the buffer layer.
//! Zero-width clusters are appended to the previous pending cluster before it
//! is flushed.
//!
//! ```text
//! input clusters      pending cell       surface cells
//! ┌────┬──────┐       ┌────────────┐         ┌────┬────┬────┬────┐
//! │ e  │ ◌́    │ ───▶  │ "e\u{301}" │ ─────▶  │ é  │    │    │    │
//! └────┴──────┘       └────────────┘         └────┴────┴────┴────┘
//!
//! ┌────┐              ┌─────────┐        ┌────┬────┬────┬────┐
//! │ 中 │ ─────────▶   │ width 2 │ ────▶  │ 中 │ ▶  │    │    │
//! └────┘              └─────────┘        └────┴────┴────┴────┘
//!
//! ┌────┐              ┌─────────┐        ┌────┬────┬────┬────┐
//! │ 👍🏽 │ ─────────▶   │ width 4 │ ────▶  │ 👍🏽 │ ▶  │ ▶  │ ▶  │
//! └────┘              └─────────┘        └────┴────┴────┴────┘
//! ```
//!
//! The last row measures under [`WidthMode::Wc`], which sums the code points
//! of a cluster: the thumbs-up and the skin tone own two columns each. The
//! same cluster measures two under [`WidthMode::Grapheme`], and the painter
//! lays out whatever width the mode reports.
//!
//! Painting is clipped to either the target bounds or the intersection of a
//! supplied rectangle with those bounds. [`WrapMode`] applies only when a
//! non-zero-width cluster would cross the right edge.

use crate::ansi::hyperlink::parse_hyperlink;
use crate::ansi::params::Params;
use crate::ansi::text::{TokenKind, string_width, tokenize};
use crate::buffer::{Bounded, Surface, SurfaceMut};
use crate::cell::Cell;
use crate::layout::{Position, Rect, overruns};
use crate::style::{Style, read_style};

use super::{Pen, TextSurface, WidthMode, WrapMode};

/// Paint styled strings into a [`TextSurface`].
///
/// The painter snapshots its target's [`WidthMode`] and `eaw_wide` policy at
/// construction, both fixed for the painter's lifetime. It holds no style of
/// its own: each paint call starts with an empty SGR pen and the base link from
/// its [`Pen`] value. It parses inline SGR and OSC 8 sequences, then writes
/// each cell with the inherited visual style and active link. Text is written
/// into the borrowed target surface; dropping a painter has no side effects.
pub struct Painter<'s, S: TextSurface + ?Sized> {
    target: &'s mut S,
    /// Width measurement policy, snapshotted from the target at construction.
    mode: WidthMode,
    /// Whether East Asian Ambiguous characters are treated as wide,
    /// snapshotted from the target at construction.
    eaw_wide: bool,
}

impl<'s, S: TextSurface + ?Sized> Painter<'s, S> {
    /// Create a new painter over `target`.
    ///
    /// # Parameters
    ///
    /// * `target` — mutable surface receiving painted cells.
    ///
    /// # Returns
    ///
    /// A painter bound to `target`.
    ///
    /// # Errors and panics
    ///
    /// This constructor does not fail or intentionally panic.
    pub fn new(target: &'s mut S) -> Self {
        let mode = target.width_mode();
        let eaw_wide = target.eaw_wide();
        Self {
            target,
            mode,
            eaw_wide,
        }
    }

    /// Paint `s` with [`WrapMode::Truncate`], stamping `tail` on overflow.
    ///
    /// Falls back to a plain hard truncate when the tail is empty or cannot
    /// fit within `clip`.
    fn paint_truncate(
        &mut self,
        start: Position,
        clip: Rect,
        s: &str,
        s_pen: Pen,
        tail_text: &str,
        tail_pen: Pen,
    ) -> Position {
        if clip.is_empty() {
            return start;
        }
        let tail_w = string_width(tail_text.as_bytes(), self.mode, self.eaw_wide) as u16;
        let tail = if tail_w == 0 || tail_w > clip.width {
            None
        } else {
            Some(Tail {
                text: tail_text,
                pen: &tail_pen,
                width: tail_w,
            })
        };
        self.paint_inner(start, clip, s, WrapMode::Truncate, tail, &s_pen)
    }

    /// Stamp `tail` over the trailing `tail.width` columns of row `y`, ending
    /// at `clip`'s right edge, painted with the tail's pen.
    fn paint_tail(&mut self, tail: Tail<'_>, clip: Rect, y: u16) {
        let tail_x = clip.right().saturating_sub(tail.width);
        let sub = Rect::new(tail_x, y, tail.width, 1).intersection(clip);
        self.paint_inner(
            Position::new(tail_x, y),
            sub,
            tail.text,
            WrapMode::Truncate,
            None,
            tail.pen,
        );
    }

    fn paint(
        &mut self,
        start: Position,
        clip: Rect,
        s: &str,
        wrap: WrapMode,
        pen: Pen,
    ) -> Position {
        self.paint_inner(start, clip, s, wrap, None, &pen)
    }

    fn paint_inner(
        &mut self,
        start: Position,
        clip: Rect,
        s: &str,
        wrap: WrapMode,
        tail: Option<Tail<'_>>,
        base: &Pen,
    ) -> Position {
        if clip.is_empty() {
            return start;
        }
        // `y` only ever advances, so a start below the clip can never paint.
        if start.y >= clip.bottom() {
            return start;
        }
        let mut x = start.x;
        let mut y = start.y;
        // `pen` accumulates inline SGR state, starting empty; an inline reset
        // clears it, so later cells fall back to `base.style`. `link` starts
        // from the base and changes only for inline OSC 8 sequences. `pending`
        // holds the cell being built, including its origin, text, and width.
        // Zero-width clusters join it before the next cell starts.
        let mut pen = Style::default();
        let mut link = base.link.clone();
        let mut pending: Option<(u16, u16, String, u8)> = None;
        // Truncation is per row: once a row overflows, clusters are dropped
        // until `\n` or `\r` puts the cursor back inside the clip. Escapes
        // still run, so the pen carries over to the next row.
        let mut truncated = false;

        for tok in tokenize(s.as_bytes(), self.mode, self.eaw_wide) {
            // A zero-width grapheme appends to the pending cell without
            // finalizing it. Everything else finalizes the pending cell first,
            // writing it with the current style: the pen inherited onto base.
            if !(tok.kind == TokenKind::Text && tok.width == 0)
                && let Some((px, py, content, w)) = pending.take()
                && clip.contains(Position::new(px, py))
            {
                let mut cell = Cell::new(&content, w).with_style(pen.inherit(base.style));
                cell.set_link(link.clone());
                self.target.set_cell(Position::new(px, py), &cell);
            }

            match tok.kind {
                // SAFETY (all `from_utf8_unchecked`): the tokenizer cuts on
                // grapheme-cluster boundaries of a valid `&str`, so each slice
                // is valid UTF-8. Checked under `debug_assert!` for the same
                // reason as `ansi::wrap::bs` - the invariant is the tokenizer's
                // to keep, and when it stopped keeping it this was UB.
                TokenKind::Text if tok.width == 0 => {
                    let text = tok.bytes;
                    if let Some((_, _, ref mut content, _)) = pending {
                        debug_assert!(std::str::from_utf8(text).is_ok());
                        content.push_str(unsafe { std::str::from_utf8_unchecked(text) });
                    }
                }
                TokenKind::Text => {
                    let text = tok.bytes;
                    let width = tok.width;
                    debug_assert!(std::str::from_utf8(text).is_ok());
                    if truncated {
                        continue;
                    }
                    let g = unsafe { std::str::from_utf8_unchecked(text) };
                    let cw = width as u8;
                    if overruns(x, u16::from(cw), clip.right()) {
                        match wrap {
                            WrapMode::Truncate => {
                                if let Some(tail) = tail {
                                    self.paint_tail(tail, clip, y);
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
                                if overruns(x, u16::from(cw), clip.right()) {
                                    return Position::new(x, y);
                                }
                            }
                        }
                    }
                    pending = Some((x, y, g.to_string(), cw));
                    x += cw as u16;
                }
                TokenKind::Escape => {
                    let seq = tok.bytes;
                    if seq.last() == Some(&b'm')
                        && let Some(body) = csi_body(seq)
                    {
                        read_style(Params::from_raw(body), &mut pen);
                    } else if let Some(body) = osc_body(seq)
                        && let Some((params, url)) = parse_hyperlink(body)
                    {
                        link = if url.is_empty() {
                            None
                        } else {
                            Some(std::sync::Arc::new(crate::style::Link {
                                url: url.into(),
                                params: params.into(),
                            }))
                        };
                    }
                }
                TokenKind::Control if tok.control == b'\n' => {
                    y = y.saturating_add(1);
                    x = clip.left();
                    truncated = false;
                    if y >= clip.bottom() {
                        return Position::new(x, y);
                    }
                }
                TokenKind::Control if tok.control == b'\r' => {
                    x = clip.left();
                    truncated = false;
                }
                TokenKind::Control => {}
            }
        }

        // Finalize the last cell.
        if let Some((px, py, content, w)) = pending.take()
            && clip.contains(Position::new(px, py))
        {
            let mut cell = Cell::new(&content, w).with_style(pen.inherit(base.style));
            cell.set_link(link);
            self.target.set_cell(Position::new(px, py), &cell);
        }
        Position::new(x, y)
    }
}

impl<'s, S: TextSurface + ?Sized> Bounded for Painter<'s, S> {
    fn bounds(&self) -> Rect {
        self.target.bounds()
    }
}

impl<'s, S: TextSurface + ?Sized> Surface for Painter<'s, S> {
    type Read<'cell>
        = S::Read<'cell>
    where
        Self: 'cell;
    fn cell(&self, pos: Position) -> Option<Self::Read<'_>> {
        self.target.cell(pos)
    }
}

impl<'s, S: TextSurface + ?Sized> SurfaceMut for Painter<'s, S> {
    fn set_cell(&mut self, pos: Position, cell: &Cell) {
        self.target.set_cell(pos, cell);
    }

    type Edit<'cell>
        = S::Edit<'cell>
    where
        Self: 'cell;
    fn cell_mut(&mut self, pos: Position) -> Option<Self::Edit<'_>> {
        self.target.cell_mut(pos)
    }

    fn insert_lines(&mut self, y: u16, count: u16, bounds_bottom: u16, fill: &Cell) {
        self.target.insert_lines(y, count, bounds_bottom, fill);
    }

    fn delete_lines(&mut self, y: u16, count: u16, bounds_bottom: u16, fill: &Cell) {
        self.target.delete_lines(y, count, bounds_bottom, fill);
    }

    fn insert_cells(&mut self, pos: Position, count: u16, bounds_right: u16, fill: &Cell) {
        self.target.insert_cells(pos, count, bounds_right, fill);
    }

    fn delete_cells(&mut self, pos: Position, count: u16, bounds_right: u16, fill: &Cell) {
        self.target.delete_cells(pos, count, bounds_right, fill);
    }
}

/// A [`Painter`] is itself a [`TextSurface`] whose `set_str` family recognizes
/// inline SGR and OSC 8 hyperlink sequences, updating the running
/// the running style as the input is parsed. This is the escape-aware
/// counterpart to the literal painting of the default [`TextSurface`] methods.
impl<'s, S: TextSurface + ?Sized> TextSurface for Painter<'s, S> {
    fn width_mode(&self) -> WidthMode {
        self.mode
    }

    fn eaw_wide(&self) -> bool {
        self.eaw_wide
    }

    /// Measure `s`, skipping recognized inline SGR and OSC 8 escape
    /// sequences so they contribute no width. This is the escape-aware
    /// counterpart to the literal default
    /// [`str_width`](crate::text::TextSurface::str_width).
    fn str_width(&self, s: &str) -> u16 {
        string_width(s.as_bytes(), self.mode, self.eaw_wide).min(u16::MAX as usize) as u16
    }

    /// Paint `s` starting at `pos`, clipped to the target bounds.
    ///
    /// Inline SGR state inherits unset fields from `pen.style`, and the
    /// optional link applies until an inline OSC 8 sequence changes it. Each
    /// call starts from its own pen. Newline advances
    /// to the next row at the bounds' left edge; carriage return returns to that
    /// left edge on the current row. Right-edge behavior is
    /// [`WrapMode::Truncate`].
    ///
    /// # Parameters
    ///
    /// * `pos` — starting cell position.
    /// * `s` — UTF-8 input string.
    /// * `pen` — base visual style and optional link for painted cells.
    ///
    /// # Returns
    ///
    /// The cursor position immediately after the last written cell, or where
    /// painting stopped.
    ///
    /// # Errors and panics
    ///
    /// This method does not return errors and does not intentionally panic.
    fn set_str(&mut self, pos: impl Into<Position>, s: &str, pen: impl Into<Pen>) -> Position {
        let clip = self.target.bounds();
        self.paint(pos.into(), clip, s, WrapMode::default(), pen.into())
    }

    /// Paint `s` starting at `pos` with explicit wrapping behavior.
    ///
    /// The target bounds are the clipping rectangle. [`WrapMode::Truncate`]
    /// drops the rest of the row at the right edge and resumes on the next
    /// row; [`WrapMode::Wrap`] continues on the next row
    /// at the bounds' left edge until the bottom edge is reached.
    ///
    /// # Parameters
    ///
    /// * `pos` — starting cell position.
    /// * `s` — UTF-8 input string.
    /// * `wrap` — right-edge behavior for non-zero-width clusters.
    /// * `pen` — base visual style and optional link for this call.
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
        let clip = self.target.bounds();
        self.paint(pos.into(), clip, s, wrap, pen.into())
    }

    /// Paint `s` into `rect`, clipped to `rect ∩ target.bounds()`.
    ///
    /// Painting starts at `rect`'s top-left. Newline and carriage return use
    /// `rect`'s left edge as the return column. Right-edge behavior is
    /// [`WrapMode::Truncate`].
    ///
    /// # Parameters
    ///
    /// * `rect` — origin and clipping rectangle.
    /// * `s` — UTF-8 input string.
    /// * `pen` — base visual style and optional link for this call.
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
        let rect = rect.into();
        let clip = rect.intersection(self.target.bounds());
        self.paint(rect.position(), clip, s, WrapMode::default(), pen.into())
    }

    /// Paint `s` into `rect` with explicit wrapping behavior.
    ///
    /// The clipping rectangle is `rect ∩ target.bounds()`. [`WrapMode::Wrap`]
    /// flows down inside `rect`; [`WrapMode::Truncate`] stops at `rect`'s
    /// right edge.
    ///
    /// # Parameters
    ///
    /// * `rect` — origin and clipping rectangle.
    /// * `s` — UTF-8 input string.
    /// * `wrap` — right-edge behavior for non-zero-width clusters.
    /// * `pen` — base visual style and optional link for this call.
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
        let rect = rect.into();
        let clip = rect.intersection(self.target.bounds());
        self.paint(rect.position(), clip, s, wrap, pen.into())
    }

    /// Paint `s` starting at `pos`, truncating with a `tail` indicator.
    ///
    /// Text is painted across the target bounds. When a non-zero-width cluster
    /// would cross the right edge, the rest of that row is dropped and `tail`
    /// is stamped over its trailing columns so it ends exactly at the right
    /// edge. Painting resumes on the next row if the text continues past a
    /// newline, so a multi-line `s` can stamp one tail per overflowing row.
    /// The tail appears only on rows that actually overflow; a row that fits
    /// is left untouched.
    ///
    /// `tail` is painted with `tail_pen` and may carry
    /// its own inline escape sequences, so it can be a single glyph (`"…"`), a
    /// word (`" more"`), or a multi-style span. If the tail is wider than the
    /// available space, it is dropped and the text is hard-truncated instead.
    ///
    /// # Parameters
    ///
    /// * `pos` — starting cell position.
    /// * `s` — UTF-8 string to paint.
    /// * `s_pen` — base pen for the main text; inline escapes can change it.
    /// * `tail` — truncation indicator, painted when `s` overflows.
    /// * `tail_pen` — base pen for the tail.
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
        let clip = self.target.bounds();
        self.paint_truncate(pos.into(), clip, s, s_pen.into(), tail, tail_pen.into())
    }

    /// Paint `s` inside `rect`, truncating with a `tail` indicator.
    ///
    /// This is the rectangular form of
    /// [`set_str_truncate`](Self::set_str_truncate): the clip rectangle is
    /// `rect ∩ target.bounds()`, and a tail is stamped at `rect`'s right
    /// edge on each row that overflows it.
    ///
    /// # Parameters
    ///
    /// * `rect` — clipping rectangle and starting origin.
    /// * `s` — UTF-8 string to paint.
    /// * `s_pen` — base pen for the main text; inline escapes can change it.
    /// * `tail` — truncation indicator, painted when `s` overflows.
    /// * `tail_pen` — base pen for the tail.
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
        let rect = rect.into();
        let clip = rect.intersection(self.target.bounds());
        self.paint_truncate(
            rect.position(),
            clip,
            s,
            s_pen.into(),
            tail,
            tail_pen.into(),
        )
    }
}

/// A truncation tail: borrowed indicator text, its starting pen, and its
/// measured cell width. `Copy` so the overflow branch can hand it to
/// [`Painter::paint_tail`] without moving out of the `Option`.
#[derive(Clone, Copy)]
struct Tail<'a> {
    text: &'a str,
    pen: &'a Pen,
    width: u16,
}

/// Return the body of a CSI sequence (between introducer and final byte).
///
/// Recognizes 7-bit, raw C1, and UTF-8 C1 forms, with a final byte
/// in `0x40..=0x7e`. Returns `None` for any
/// other escape or for an incomplete sequence missing its final byte.
fn csi_body(seq: &[u8]) -> Option<&[u8]> {
    let body_start = if seq.starts_with(b"\x1b[") || seq.starts_with(b"\xc2\x9b") {
        2
    } else if !seq.is_empty() && seq[0] == 0x9b {
        1
    } else {
        return None;
    };
    let last = *seq.last()?;
    if !(0x40..=0x7e).contains(&last) || seq.len() <= body_start {
        return None;
    }
    Some(&seq[body_start..seq.len() - 1])
}

/// Return the body of an OSC sequence (between introducer and string
/// terminator). Recognizes 7-bit, raw C1, and UTF-8 C1 forms.
/// A terminator is BEL or ST in any supported encoding. An incomplete sequence
/// missing its terminator still returns its content; a non-OSC sequence
/// returns `None`.
fn osc_body(seq: &[u8]) -> Option<&[u8]> {
    let body_start = if seq.starts_with(b"\x1b]") || seq.starts_with(b"\xc2\x9d") {
        2
    } else if !seq.is_empty() && seq[0] == 0x9d {
        1
    } else {
        return None;
    };
    if seq.len() <= body_start {
        return Some(&[]);
    }
    let end = if seq.ends_with(b"\x1b\\") || seq.ends_with(b"\xc2\x9c") {
        seq.len() - 2
    } else if matches!(seq.last(), Some(0x07 | 0x9c)) {
        seq.len() - 1
    } else {
        seq.len()
    };
    if end < body_start {
        return Some(&[]);
    }
    Some(&seq[body_start..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::{Surface, TextBuffer};
    use crate::color::Color;
    use crate::style::AttrFlags;

    fn buf(width: u16, height: u16) -> TextBuffer {
        TextBuffer::new(width, height)
    }

    fn cell_at(b: &TextBuffer, x: u16, y: u16) -> Cell {
        b.cell(Position::new(x, y)).cloned().unwrap()
    }

    fn link_of(cell: &Cell) -> Option<(&str, &str)> {
        cell.link
            .as_deref()
            .map(|l| (l.url.as_str(), l.params.as_str()))
    }

    #[test]
    fn plain_text() {
        for mode in [WidthMode::Wc, WidthMode::Grapheme] {
            let mut b = buf(10, 1).with_width_mode(mode);
            let end = Painter::new(&mut b).set_str_wrap(
                (0, 0),
                "abc",
                WrapMode::Truncate,
                Style::default(),
            );
            assert_eq!(end, Position::new(3, 0));
            assert_eq!(cell_at(&b, 0, 0).content(), "a");
            assert_eq!(cell_at(&b, 2, 0).content(), "c");
        }
    }

    #[test]
    fn sgr_updates_style_mid_stream() {
        for csi in ["\x1b[", "\u{9b}"] {
            let mut b = buf(10, 1);
            let end = Painter::new(&mut b).set_str_wrap(
                (0, 0),
                &format!("a{csi}1mb{csi}mc"),
                WrapMode::Truncate,
                Style::default(),
            );
            assert_eq!(end, Position::new(3, 0));
            assert!(!cell_at(&b, 0, 0).attrs.contains(AttrFlags::BOLD));
            assert!(cell_at(&b, 1, 0).attrs.contains(AttrFlags::BOLD));
            assert!(!cell_at(&b, 2, 0).attrs.contains(AttrFlags::BOLD));
        }
    }

    #[test]
    fn sgr_color() {
        let mut b = buf(5, 1);
        Painter::new(&mut b).set_str_wrap(
            (0, 0),
            "\x1b[31mr",
            WrapMode::Truncate,
            Style::default(),
        );
        assert_eq!(cell_at(&b, 0, 0).fg, Some(Color::Red));
    }

    /// The painter's `from_utf8_unchecked` on a text token, driven by the
    /// sequences that used to break the tokenizer's promise.
    ///
    /// Every other painter test uses ASCII-only escape payloads, so reverting
    /// the scanner fix left them all green while the painter took ill-formed
    /// bytes on trust. `\u{2705}` is `E2 9C 85` and carries an 8-bit ST byte;
    /// `\u{dc}` carries a continuation byte equal to ST.
    #[test]
    fn utf8_payloads_in_sequences_paint_the_text_after_them() {
        for input in [
            "\x1b]0;\u{2705}\x07ab",
            "\x1b]0;x\u{dc}y\x07ab",
            "\x1b]0;x\u{9d}y\x07ab",
            "\x1bP1$r\u{2705}\x1b\\ab",
            "\x1b_G\u{2705}\x1b\\ab",
            "\x1b#\u{2705}ab",
        ] {
            let mut b = buf(10, 1);
            let end = Painter::new(&mut b).set_str_wrap(
                (0, 0),
                input,
                WrapMode::Truncate,
                Style::default(),
            );
            assert_eq!(
                end,
                Position::new(2, 0),
                "{input:?} painted the wrong width"
            );
            assert_eq!(cell_at(&b, 0, 0).content(), "a", "{input:?}");
            assert_eq!(cell_at(&b, 1, 0).content(), "b", "{input:?}");
        }
    }

    /// An OSC 8 whose URL carries a C1 continuation byte still yields a link
    /// with the whole URL, and the styled text after it.
    #[test]
    fn osc8_with_a_utf8_url() {
        for osc in ["\x1b]", "\u{9d}"] {
            for end in ["\x07", "\x1b\\", "\u{9c}"] {
                for close in ["\x07", "\x1b\\", "\u{9c}"] {
                    let mut b = buf(10, 1);
                    let input = format!("{osc}8;;https://x/\u{2705}{end}a{osc}8;;{close}b");
                    let position = Painter::new(&mut b).set_str_wrap(
                        (0, 0),
                        &input,
                        WrapMode::Truncate,
                        Style::default(),
                    );
                    assert_eq!(position, Position::new(2, 0), "{input:?}");
                    assert_eq!(
                        link_of(&cell_at(&b, 0, 0)),
                        Some(("https://x/\u{2705}", ""))
                    );
                    assert_eq!(cell_at(&b, 0, 0).content(), "a");
                    assert!(cell_at(&b, 1, 0).link.as_deref().is_none());
                    assert_eq!(cell_at(&b, 1, 0).content(), "b");
                }
            }
        }
    }

    #[test]
    fn osc8_malformed_ignored() {
        // Missing the second `;` -> not a valid OSC 8; should not affect
        // the currently active link.
        let mut b = buf(10, 1);
        let mut p = Painter::new(&mut b);
        p.set_str_wrap(
            (0, 0),
            "\x1b]8;;https://x\x1b\\a\x1b]8;garbage\x1b\\b",
            WrapMode::Truncate,
            Style::default(),
        );
        assert_eq!(link_of(&cell_at(&b, 0, 0)), Some(("https://x", "")));
        assert_eq!(link_of(&cell_at(&b, 1, 0)), Some(("https://x", "")));
    }

    #[test]
    fn newline_advances_row() {
        let mut b = buf(5, 3);
        let end = Painter::new(&mut b).set_str_wrap(
            (0, 0),
            "ab\ncd",
            WrapMode::Truncate,
            Style::default(),
        );
        assert_eq!(cell_at(&b, 0, 0).content(), "a");
        assert_eq!(cell_at(&b, 1, 0).content(), "b");
        assert_eq!(cell_at(&b, 0, 1).content(), "c");
        assert_eq!(cell_at(&b, 1, 1).content(), "d");
        assert_eq!(end, Position::new(2, 1));
    }

    #[test]
    fn cr_returns_to_left() {
        let mut b = buf(5, 1);
        Painter::new(&mut b).set_str_wrap((0, 0), "abc\rXY", WrapMode::Truncate, Style::default());
        // 'X' overwrites 'a', 'Y' overwrites 'b', 'c' remains.
        assert_eq!(cell_at(&b, 0, 0).content(), "X");
        assert_eq!(cell_at(&b, 1, 0).content(), "Y");
        assert_eq!(cell_at(&b, 2, 0).content(), "c");
    }

    #[test]
    fn newline_past_bottom_returns() {
        let mut b = buf(5, 2);
        let end = Painter::new(&mut b).set_str_wrap(
            (0, 0),
            "a\nb\nc",
            WrapMode::Truncate,
            Style::default(),
        );
        assert_eq!(end, Position::new(0, 2));
        assert_eq!(cell_at(&b, 0, 0).content(), "a");
        assert_eq!(cell_at(&b, 0, 1).content(), "b");
        // Row 2 is out of bounds; "c" never lands.
    }

    #[test]
    fn truncate_at_right_edge() {
        let mut b = buf(3, 1);
        let end = Painter::new(&mut b).set_str_wrap(
            (0, 0),
            "abcdef",
            WrapMode::Truncate,
            Style::default(),
        );
        assert_eq!(end, Position::new(3, 0));
        assert_eq!(cell_at(&b, 0, 0).content(), "a");
        assert_eq!(cell_at(&b, 2, 0).content(), "c");
    }

    #[test]
    fn truncate_resumes_on_next_row() {
        let mut b = buf(3, 2);
        let end = Painter::new(&mut b).set_str_wrap(
            (0, 0),
            "abcdef\nxy",
            WrapMode::Truncate,
            Style::default(),
        );
        assert_eq!(cell_at(&b, 2, 0).content(), "c");
        assert_eq!(cell_at(&b, 0, 1).content(), "x");
        assert_eq!(cell_at(&b, 1, 1).content(), "y");
        assert_eq!(end, Position::new(2, 1));
    }

    #[test]
    fn truncate_tail_stamped_per_row() {
        let mut b = buf(4, 2);
        Painter::new(&mut b).set_str_truncate(
            (0, 0),
            "abcdef\nghijkl",
            Style::default(),
            "…",
            Style::default(),
        );
        assert_eq!(cell_at(&b, 3, 0).content(), "…");
        assert_eq!(cell_at(&b, 0, 1).content(), "g");
        assert_eq!(cell_at(&b, 3, 1).content(), "…");
    }

    #[test]
    fn literal_truncate_resumes_on_next_row() {
        let mut b = buf(3, 2);
        b.set_str((0, 0), "abcdef\nxy", Style::default());
        assert_eq!(cell_at(&b, 2, 0).content(), "c");
        assert_eq!(cell_at(&b, 0, 1).content(), "x");
        assert_eq!(cell_at(&b, 1, 1).content(), "y");
    }

    #[test]
    fn cr_clears_truncation_for_the_row() {
        let mut b = buf(3, 1);
        Painter::new(&mut b).set_str_wrap(
            (0, 0),
            "abcdef\rXY",
            WrapMode::Truncate,
            Style::default(),
        );
        assert_eq!(cell_at(&b, 0, 0).content(), "X");
        assert_eq!(cell_at(&b, 1, 0).content(), "Y");
        assert_eq!(cell_at(&b, 2, 0).content(), "c");
    }

    #[test]
    fn overflow_drops_rest_of_row_without_backfill() {
        let mut b = buf(3, 1);
        let end = Painter::new(&mut b).set_str_wrap(
            (0, 0),
            "ab中c",
            WrapMode::Truncate,
            Style::default(),
        );
        assert_eq!(cell_at(&b, 0, 0).content(), "a");
        assert_eq!(cell_at(&b, 1, 0).content(), "b");
        // "中" needs two columns and only one is left; "c" must not slot into
        // the gap ahead of it.
        assert_eq!(cell_at(&b, 2, 0).content(), " ");
        assert_eq!(end, Position::new(2, 0));
    }

    #[test]
    fn literal_crlf_breaks_the_line() {
        // Extended grapheme segmentation joins CR LF into one zero-width
        // cluster, so it has to be matched explicitly to break the line.
        let mut b = buf(3, 2);
        b.set_str((0, 0), "abcdef\r\nxy", Style::default());
        assert_eq!(cell_at(&b, 2, 0).content(), "c");
        assert_eq!(cell_at(&b, 0, 1).content(), "x");
        assert_eq!(cell_at(&b, 1, 1).content(), "y");
    }

    #[test]
    fn crlf_breaks_the_line() {
        let mut b = buf(3, 2);
        Painter::new(&mut b).set_str_wrap(
            (0, 0),
            "abcdef\r\nxy",
            WrapMode::Truncate,
            Style::default(),
        );
        assert_eq!(cell_at(&b, 2, 0).content(), "c");
        assert_eq!(cell_at(&b, 0, 1).content(), "x");
        assert_eq!(cell_at(&b, 1, 1).content(), "y");
    }

    #[test]
    fn escapes_still_apply_across_a_truncated_row() {
        // The pen keeps advancing through the dropped part of the row, so a
        // style opened there lands on the next row.
        let mut b = buf(2, 2);
        Painter::new(&mut b).set_str_wrap(
            (0, 0),
            "ab\x1b[1mcd\x1b]8;;https://x\x1b\\\nz",
            WrapMode::Truncate,
            Style::default(),
        );
        assert!(!cell_at(&b, 0, 0).attrs.contains(AttrFlags::BOLD));
        let z = cell_at(&b, 0, 1);
        assert_eq!(z.content(), "z");
        assert!(z.attrs.contains(AttrFlags::BOLD));
        assert_eq!(link_of(&z), Some(("https://x", "")));
    }

    #[test]
    fn start_below_clip_paints_nothing() {
        let mut b = buf(3, 2);
        let end = Painter::new(&mut b).set_str_wrap(
            (0, 5),
            "abcdef\nghi",
            WrapMode::Truncate,
            Style::default(),
        );
        assert_eq!(end, Position::new(0, 5));
        for y in 0..2 {
            for x in 0..3 {
                assert_eq!(cell_at(&b, x, y).content(), " ");
            }
        }
    }

    #[test]
    fn literal_start_below_clip_paints_nothing() {
        let mut b = buf(3, 2);
        let end = b.set_str((0, 5), "abcdef\nghi", Style::default());
        assert_eq!(end, Position::new(0, 5));
        assert_eq!(cell_at(&b, 0, 0).content(), " ");
        assert_eq!(cell_at(&b, 0, 1).content(), " ");
    }

    #[test]
    fn wrap_breaks_on_crlf() {
        // The CRLF fix is shared with WrapMode::Wrap: a joined cluster has to
        // break the line there too, not read as zero-width filler.
        let mut b = buf(4, 3);
        Painter::new(&mut b).set_str_wrap((0, 0), "ab\r\ncd", WrapMode::Wrap, Style::default());
        assert_eq!(cell_at(&b, 0, 0).content(), "a");
        assert_eq!(cell_at(&b, 1, 0).content(), "b");
        assert_eq!(cell_at(&b, 0, 1).content(), "c");
        assert_eq!(cell_at(&b, 1, 1).content(), "d");
    }

    #[test]
    fn literal_wrap_breaks_on_crlf() {
        let mut b = buf(4, 3);
        b.set_str_wrap((0, 0), "ab\r\ncd", WrapMode::Wrap, Style::default());
        assert_eq!(cell_at(&b, 0, 0).content(), "a");
        assert_eq!(cell_at(&b, 1, 0).content(), "b");
        assert_eq!(cell_at(&b, 0, 1).content(), "c");
        assert_eq!(cell_at(&b, 1, 1).content(), "d");
    }

    #[test]
    fn wrap_at_right_edge() {
        let mut b = buf(3, 3);
        let end =
            Painter::new(&mut b).set_str_wrap((0, 0), "abcdef", WrapMode::Wrap, Style::default());
        assert_eq!(end, Position::new(3, 1));
        assert_eq!(cell_at(&b, 0, 0).content(), "a");
        assert_eq!(cell_at(&b, 2, 0).content(), "c");
        assert_eq!(cell_at(&b, 0, 1).content(), "d");
        assert_eq!(cell_at(&b, 2, 1).content(), "f");
    }

    #[test]
    fn rect_clip_and_origin() {
        let mut b = buf(10, 5);
        let end = Painter::new(&mut b).set_str_rect_wrap(
            Rect::new(2, 1, 3, 2),
            "abcdef",
            WrapMode::Wrap,
            Style::default(),
        );
        assert_eq!(end, Position::new(5, 2));
        assert_eq!(cell_at(&b, 2, 1).content(), "a");
        assert_eq!(cell_at(&b, 4, 1).content(), "c");
        assert_eq!(cell_at(&b, 2, 2).content(), "d");
        assert_eq!(cell_at(&b, 4, 2).content(), "f");
        // Outside the rect must remain blank.
        assert_eq!(cell_at(&b, 0, 0).content(), " ");
        assert_eq!(cell_at(&b, 5, 1).content(), " ");
    }

    #[test]
    fn rect_newline_uses_rect_left() {
        let mut b = buf(10, 5);
        Painter::new(&mut b).set_str_rect_wrap(
            Rect::new(2, 1, 4, 3),
            "ab\ncd",
            WrapMode::Truncate,
            Style::default(),
        );
        assert_eq!(cell_at(&b, 2, 1).content(), "a");
        assert_eq!(cell_at(&b, 3, 1).content(), "b");
        // Newline returns x to rect.left() = 2, not to 0.
        assert_eq!(cell_at(&b, 2, 2).content(), "c");
        assert_eq!(cell_at(&b, 3, 2).content(), "d");
        assert_eq!(cell_at(&b, 0, 2).content(), " ");
    }

    #[test]
    fn sgr_reset_preserves_active_hyperlink() {
        let mut b = buf(4, 1);
        Painter::new(&mut b).set_str(
            (0, 0),
            "\x1b]8;;https://x\x1b\\\x1b[1ma\x1b[0mb\x1b]8;;\x1b\\c",
            Style::EMPTY,
        );
        assert!(cell_at(&b, 0, 0).attrs.contains(AttrFlags::BOLD));
        assert_eq!(link_of(&cell_at(&b, 1, 0)), Some(("https://x", "")));
        assert!(cell_at(&b, 1, 0).style().attrs.is_empty());
        assert_eq!(link_of(&cell_at(&b, 2, 0)), None);
    }

    #[test]
    fn base_pen_link_yields_to_inline_links_and_close_clears_it() {
        let mut b = buf(6, 1);
        let base_link = std::sync::Arc::new(crate::style::Link {
            url: "https://example.test/base".into(),
            params: String::new(),
        });
        Painter::new(&mut b).set_str(
            (0, 0),
            "a\x1b[1mb\x1b[0mc\x1b]8;;https://example.test/inline\x1b\\d\x1b]8;;\x1b\\e",
            Pen::new()
                .with_style(Style::new().fg(Color::Green))
                .with_link(base_link),
        );

        assert_eq!(
            link_of(&cell_at(&b, 0, 0)),
            Some(("https://example.test/base", ""))
        );
        assert!(cell_at(&b, 1, 0).attrs.contains(AttrFlags::BOLD));
        assert_eq!(
            link_of(&cell_at(&b, 1, 0)),
            Some(("https://example.test/base", ""))
        );
        assert!(!cell_at(&b, 2, 0).attrs.contains(AttrFlags::BOLD));
        assert_eq!(
            link_of(&cell_at(&b, 2, 0)),
            Some(("https://example.test/base", ""))
        );
        assert_eq!(
            link_of(&cell_at(&b, 3, 0)),
            Some(("https://example.test/inline", ""))
        );
        assert_eq!(link_of(&cell_at(&b, 4, 0)), None);

        Painter::new(&mut b).set_str((5, 0), "f", Style::EMPTY);
        assert_eq!(link_of(&cell_at(&b, 5, 0)), None);
    }

    #[test]
    fn painter_truncation_uses_independent_base_links() {
        let mut b = buf(3, 1);
        let text_link = std::sync::Arc::new(crate::style::Link {
            url: "https://example.test/text".into(),
            params: String::new(),
        });
        let tail_link = std::sync::Arc::new(crate::style::Link {
            url: "https://example.test/tail".into(),
            params: String::new(),
        });
        Painter::new(&mut b).set_str_truncate(
            (0, 0),
            "abcdef",
            Pen::new().with_link(text_link.clone()),
            ".",
            Pen::new().with_link(tail_link.clone()),
        );

        assert_eq!(cell_at(&b, 0, 0).link(), Some(&text_link));
        assert_eq!(cell_at(&b, 1, 0).link(), Some(&text_link));
        assert_eq!(cell_at(&b, 2, 0).link(), Some(&tail_link));
    }

    #[test]
    fn links_follow_wrapped_wide_cells_and_tail_state_is_independent() {
        let mut b = buf(3, 2);
        let end = Painter::new(&mut b).set_str_wrap(
            (0, 0),
            "\x1b]8;id=wide;https://x\x1b\\ab\x1b[m界",
            WrapMode::Wrap,
            Style::new().fg(crate::color::Color::Green),
        );
        assert_eq!(end, Position::new(2, 1));
        let owner = cell_at(&b, 0, 1);
        let continuation = cell_at(&b, 1, 1);
        assert_eq!(owner.content(), "界");
        assert!(continuation.is_continuation());
        assert_eq!(link_of(&owner), Some(("https://x", "id=wide")));
        assert!(std::sync::Arc::ptr_eq(
            owner.link().unwrap(),
            continuation.link().unwrap()
        ));
        assert_eq!(owner.style().fg, Some(crate::color::Color::Green));

        Painter::new(&mut b).set_str_truncate(
            (0, 0),
            "\x1b]8;;https://main\x1b\\abcdef",
            Style::EMPTY,
            "\x1b]8;;https://tail\x1b\\\x1b[1m.\x1b[m.",
            Style::EMPTY,
        );
        assert_eq!(link_of(&cell_at(&b, 0, 0)), Some(("https://main", "")));
        for x in 1..3 {
            assert_eq!(link_of(&cell_at(&b, x, 0)), Some(("https://tail", "")));
        }
        assert!(!cell_at(&b, 2, 0).style().attrs.contains(AttrFlags::BOLD));
    }

    #[test]
    fn with_resets_style_and_link() {
        let mut b = buf(10, 1);
        let mut painter = Painter::new(&mut b);
        // First call: paint with bold + a link.
        painter.set_str_wrap(
            (0, 0),
            "\x1b]8;;https://x\x1b\\a",
            WrapMode::Truncate,
            Style::default().bold(),
        );
        // Second call with `_with` and an empty style must reset.
        painter.set_str_wrap((1, 0), "b", WrapMode::Truncate, Style::default());
        assert!(cell_at(&b, 0, 0).attrs.contains(AttrFlags::BOLD));
        assert_eq!(link_of(&cell_at(&b, 0, 0)), Some(("https://x", "")));
        assert!(!cell_at(&b, 1, 0).attrs.contains(AttrFlags::BOLD));
        assert!(cell_at(&b, 1, 0).link.as_deref().is_none());
    }

    #[test]
    fn calls_start_from_their_own_base() {
        let mut b = buf(10, 1);
        let mut p = Painter::new(&mut b);
        // Inline SGR bolds within the first call only.
        p.set_str_wrap((0, 0), "\x1b[1ma", WrapMode::Truncate, Style::default());
        // The next call starts fresh from its base: no bold carries over.
        p.set_str_wrap((1, 0), "b", WrapMode::Truncate, Style::default());
        assert!(cell_at(&b, 0, 0).attrs.contains(AttrFlags::BOLD));
        assert!(!cell_at(&b, 1, 0).attrs.contains(AttrFlags::BOLD));
    }

    #[test]
    fn base_applies_and_inline_reset_returns_to_base() {
        let mut b = buf(10, 1);
        let base = Style::default().fg(Color::Red);
        // "a" gets the base red; the inline bold adds to "b"; the inline reset
        // clears only the inline state, so "c" falls back to the base red
        // rather than to a fully default style.
        Painter::new(&mut b).set_str_wrap((0, 0), "a\x1b[1mb\x1b[0mc", WrapMode::Truncate, base);
        let red = Some(Color::Red);
        assert_eq!(cell_at(&b, 0, 0).fg, red);
        assert!(!cell_at(&b, 0, 0).attrs.contains(AttrFlags::BOLD));
        assert_eq!(cell_at(&b, 1, 0).fg, red);
        assert!(cell_at(&b, 1, 0).attrs.contains(AttrFlags::BOLD));
        assert_eq!(cell_at(&b, 2, 0).fg, red);
        assert!(!cell_at(&b, 2, 0).attrs.contains(AttrFlags::BOLD));
    }

    #[test]
    fn position_and_rect_match_when_rect_covers_bounds() {
        let mut a = buf(5, 2);
        let mut b = buf(5, 2);
        let e1 =
            Painter::new(&mut a).set_str_wrap((0, 0), "abc", WrapMode::Truncate, Style::default());
        let e2 = Painter::new(&mut b).set_str_rect_wrap(
            Rect::new(0, 0, 5, 2),
            "abc",
            WrapMode::Truncate,
            Style::default(),
        );
        assert_eq!(e1, e2);
        assert_eq!(cell_at(&a, 2, 0).content(), cell_at(&b, 2, 0).content());
    }

    fn row(b: &TextBuffer, y: u16) -> String {
        (0..b.width())
            .map(|x| cell_at(b, x, y).content().to_string())
            .collect()
    }

    #[test]
    fn truncate_tail_not_shown_when_text_fits() {
        let mut b = buf(5, 1);
        let end = Painter::new(&mut b).set_str_truncate(
            (0, 0),
            "abc",
            Style::default(),
            "…",
            Style::default(),
        );
        // "abc" fits in 5 columns, so no tail is stamped.
        assert_eq!(row(&b, 0), "abc  ");
        assert_eq!(end, Position::new(3, 0));
    }

    #[test]
    fn truncate_single_cell_tail_on_overflow() {
        let mut b = buf(5, 1);
        let end = Painter::new(&mut b).set_str_truncate(
            (0, 0),
            "abcdefgh",
            Style::default(),
            "…",
            Style::default(),
        );
        // 5 columns: 4 text columns + the 1-wide tail at the right edge.
        assert_eq!(row(&b, 0), "abcd…");
        assert_eq!(end, Position::new(5, 0));
    }

    #[test]
    fn truncate_multi_cell_tail_reserves_its_width() {
        let mut b = buf(8, 1);
        Painter::new(&mut b).set_str_truncate(
            (0, 0),
            "abcdefghij",
            Style::default(),
            " more",
            Style::default(),
        );
        // 8 columns: 3 text columns + the 5-wide " more" tail.
        assert_eq!(row(&b, 0), "abc more");
    }

    #[test]
    fn truncate_tail_carries_its_style() {
        let mut b = buf(5, 1);
        Painter::new(&mut b).set_str_truncate(
            (0, 0),
            "abcdefgh",
            Style::default(),
            "…",
            Style::default().fg(Color::Red),
        );
        // The tail cell gets the supplied base style.
        assert_eq!(cell_at(&b, 4, 0).fg, Some(Color::Red));
    }

    #[test]
    fn truncate_methods_keep_text_and_tail_styles_separate() {
        fn paint(
            target: &mut impl TextSurface,
            rect: bool,
            text: &str,
            style: &Style,
            tail: &str,
            tail_style: &Style,
        ) -> Position {
            if rect {
                target.set_str_rect_truncate(Rect::new(1, 1, 5, 2), text, style, tail, tail_style)
            } else {
                target.set_str_truncate((0, 0), text, style, tail, tail_style)
            }
        }

        let style = Style::new().fg(Color::Green).bold();
        let tail_style = Style::new().fg(Color::Red).italic();
        for painter in [false, true] {
            for rect in [false, true] {
                for (text, tail, expected) in [
                    ("abc", ".", "abc  "),
                    ("abcde", ".", "abcde"),
                    ("abcdefgh", ".", "abcd."),
                    ("abcdefgh", "", "abcde"),
                    ("abcdefgh", " more!", "abcde"),
                ] {
                    let mut b = if rect { buf(7, 4) } else { buf(5, 2) };
                    let text = format!("{text}\n{text}");
                    let end = if painter {
                        paint(
                            &mut Painter::new(&mut b),
                            rect,
                            &text,
                            &style,
                            tail,
                            &tail_style,
                        )
                    } else {
                        paint(&mut b, rect, &text, &style, tail, &tail_style)
                    };
                    let offset = u16::from(rect);
                    assert_eq!(
                        end,
                        Position::new(offset + expected.trim_end().len() as u16, offset + 1)
                    );
                    for y in 0..b.height() {
                        for x in 0..b.width() {
                            let expected_cell = if (offset..offset + 2).contains(&y)
                                && (offset..offset + 5).contains(&x)
                            {
                                let ch = expected.as_bytes()[usize::from(x - offset)] as char;
                                match ch {
                                    ' ' => Cell::BLANK,
                                    '.' => Cell::new(".", 1).with_style(tail_style),
                                    _ => Cell::new(ch.to_string(), 1).with_style(style),
                                }
                            } else {
                                Cell::BLANK
                            };
                            assert_eq!(cell_at(&b, x, y), expected_cell);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn truncate_inline_styles_start_from_independent_base_styles() {
        for rect in [false, true] {
            let mut b = buf(5, 1);
            let text_style = Style::new().fg(Color::Green);
            let tail_style = Style::new().fg(Color::Red);
            let mut painter = Painter::new(&mut b);
            if rect {
                painter.set_str_rect_truncate(
                    Rect::new(0, 0, 5, 1),
                    "\x1b[1mabcdefgh",
                    text_style,
                    "\x1b[3m.",
                    tail_style,
                );
            } else {
                painter.set_str_truncate(
                    (0, 0),
                    "\x1b[1mabcdefgh",
                    text_style,
                    "\x1b[3m.",
                    tail_style,
                );
            }
            for x in 0..4 {
                assert_eq!(cell_at(&b, x, 0).style(), text_style.bold());
            }
            assert_eq!(cell_at(&b, 4, 0).style(), tail_style.italic());
        }
    }

    #[test]
    fn truncate_tail_inline_escapes_apply() {
        let mut b = buf(5, 1);
        Painter::new(&mut b).set_str_truncate(
            (0, 0),
            "abcdefgh",
            Style::default(),
            "\x1b[1m…",
            Style::default(),
        );
        // The tail's inline SGR bolds it even though the base style is empty.
        assert!(cell_at(&b, 4, 0).attrs.contains(AttrFlags::BOLD));
    }

    #[test]
    fn truncate_wide_tail_too_big_hard_truncates() {
        let mut b = buf(3, 1);
        let end = Painter::new(&mut b).set_str_truncate(
            (0, 0),
            "abcdef",
            Style::default(),
            " more",
            Style::default(),
        );
        // " more" is 5 wide but the clip is only 3, so it is dropped and the
        // text is hard-truncated with no tail.
        assert_eq!(row(&b, 0), "abc");
        assert_eq!(end, Position::new(3, 0));
    }

    /// The module diagram shows a cluster laid across four columns. Measure
    /// the cluster it names so the picture stays answerable to the code.
    #[test]
    fn a_cluster_measuring_four_claims_four_columns() {
        let mut b = buf(6, 1).with_width_mode(WidthMode::Wc);
        // Thumbs-up plus a skin tone. `Wc` sums the code points, and each of
        // the two owns two columns.
        Painter::new(&mut b).set_str((0, 0), "\u{1f44d}\u{1f3fd}", Style::default());

        assert_eq!(cell_at(&b, 0, 0).content(), "\u{1f44d}\u{1f3fd}");
        assert_eq!(cell_at(&b, 0, 0).width(), 4);
        for x in 1..4 {
            assert!(
                cell_at(&b, x, 0).is_continuation(),
                "column {x} belongs to the cluster"
            );
        }
        assert!(cell_at(&b, 4, 0).is_blank(), "the cluster stops at four");
    }

    #[test]
    fn truncate_tail_overwrites_split_wide_cell() {
        // A wide cluster sits where the tail's left edge lands; stamping the
        // tail must blank the dangling wide primary.
        let mut b = buf(5, 1);
        Painter::new(&mut b).set_str_truncate(
            (0, 0),
            "abc中def",
            Style::default(),
            "…",
            Style::default(),
        );
        // "abc" + wide "中" fills columns 0..5; the tail overwrites column 4,
        // which is the continuation of "中", so the wide primary at 3 must be
        // blanked rather than left dangling.
        assert_eq!(cell_at(&b, 4, 0).content(), "…");
        assert!(!cell_at(&b, 3, 0).is_wide());
    }
}
