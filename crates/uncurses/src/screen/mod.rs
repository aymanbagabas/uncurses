//! [`Screen`] puts a [`Canvas`] on a terminal: it renders the canvas with a
//! [`Renderer`] into a queue and delivers the queue to a writer, keeping
//! whatever a short write leaves for the next flush.
//!
//! A screen dereferences to its canvas, so painting is direct:
//!
//! ```
//! use uncurses::{renderer::Pen, screen::Screen};
//! # fn main() -> std::io::Result<()> {
//! let mut screen = Screen::new(Vec::new(), (24, 1));
//! for text in ["ready", "ready", "saved"] {
//!     screen.put_str(0, 0, text, Pen::DEFAULT);
//!     screen.render()?;
//! }
//! # Ok(()) }
//! ```
//!
//! `Screen` reads no input, tracks no capabilities,
//! and manages no session — [`Program`](crate::program::Program) does all of
//! that and owns a `Screen` to render with. A `Screen` on its own is enough
//! for output-only programs, tests, and offscreen rendering, since `W` is any
//! [`Write`]: a terminal handle, a `Vec<u8>`, a file.
//!
//! ```
//! use uncurses::screen::Screen;
//! use uncurses::style::Style;
//! use uncurses::text::TextSurface;
//!
//! # fn main() -> std::io::Result<()> {
//! let mut screen = Screen::new(Vec::new(), (20, 3));
//! screen.set_str((0, 0), "hello", Style::default());
//! screen.render()?;
//! assert!(!screen.writer().is_empty());
//! # Ok(())
//! # }
//! ```
//!
//! # Render properties
//!
//! A `Screen` holds only the state that changes how a frame is drawn:
//!
//! * [`fullscreen`](Renderer::placement) — whether the managed area is the
//!   whole viewport (the alternate screen buffer, addressed with absolute
//!   moves) or a band in the normal buffer (the default, addressed
//!   relatively so scrollback above and the shell prompt below survive).
//! * Cursor visibility and the declarative resting
//!   [position](Renderer::set_cursor_position).
//! * [Synchronized output](Renderer::set_synchronized_output), grapheme-cluster
//!   [width mode](Canvas::set_grapheme_clusters), the
//!   [color profile](Renderer::set_color_profile), and the renderer
//!   [optimizations](Renderer::set_optimizations).
//!
//! Every one of these is a plain setter: it cannot fail and it writes nothing.
//! A `Screen` never *persists* a terminal mode: the only modes it emits are
//! the synchronized-output and cursor-visibility markers it wraps a single
//! frame in, and it closes both before [`render`](Screen::render) returns.
//! Leaving a mode on is
//! [`Program`](crate::program::Program)'s job, and it pushes the render
//! consequence down here with the matching setter — so
//! [`Program::enter_alt_screen`](crate::program::Program::enter_alt_screen)
//! emits DECSET 1049 and calls [`set_fullscreen`](Screen::set_fullscreen), and
//! [`Program::hide_cursor`](crate::program::Program::hide_cursor) emits DECTCEM
//! and calls [`set_cursor_visible`](Renderer::set_cursor_visible). Drive a
//! `Screen` yourself and you own both halves.
//!
//! ```text
//!  Inline (default): the surface lives in the normal buffer, only as
//!  many rows as you draw; scrollback and the shell prompt stay intact.
//!
//!    $ earlier shell output
//!    $ ... scrollback ...
//!    ┌─────────────────────────┐
//!    │ managed surface         │  <- only the rows you draw, full width
//!    └─────────────────────────┘
//!    $ shell prompt resumes
//!
//!  Fullscreen: the whole viewport is the surface, addressed with
//!  absolute moves, and restored on exit.
//!
//!    ┌─────────────────────────────┐
//!    │                             │
//!    │  the whole terminal         │
//!    │  viewport is the surface    │
//!    │                             │
//!    └─────────────────────────────┘
//! ```

mod commit;
#[cfg(test)]
mod tests;

/// Cell-diff capability flags controlling which optimized escape
/// sequences the screen's renderer may emit. Re-exported from the
/// renderer so applications can configure rendering with
/// [`Renderer::set_optimizations`] without depending on renderer internals.
pub use crate::renderer::Optimizations;

use std::borrow::Cow;
use std::io::{self, Write};

use crate::buffer::{Bounded, Surface, SurfaceMut};
use crate::cell::Cell;
use crate::color::Profile;
use crate::layout::{Position, Rect, Size};
pub use crate::renderer::{Canvas, Drift, History, Placement, Renderer};
use crate::renderer::{Glyph, Pen, Plane, RowDamage};
use crate::text::{TextSurface, WidthMode, WidthPolicy};

/// A canvas rendered to a writer. See the [module documentation](self).
///
/// `Screen` is [`Send`] and [`Sync`] whenever its parts are, so it can be
/// moved onto another thread or held across an `.await` point.
pub struct Screen<W, G = Vec<Glyph>, P = Vec<Pen>, D = Vec<RowDamage>> {
    writer: W,
    canvas: Canvas<G, P, D>,
    renderer: Renderer,
    queue: Vec<u8>,
}

impl<W: Write> Screen<W> {
    /// A screen writing to `writer`, with an inline canvas of `size`.
    ///
    /// Nothing is written and no terminal state is touched. Frames start
    /// inline below a shell prompt, with a visible cursor and the default
    /// pen, reduced to [`Profile::Ansi`] with [`Optimizations::default`];
    /// [`Program`](crate::program::Program) detects both instead.
    pub fn new(writer: W, size: impl Into<Size>) -> Self {
        let size = size.into();
        let mut renderer = Renderer::new();
        renderer.set_placement(Placement::Inline);
        // A shell leaves the default pen behind.
        renderer.assume_default_pen();
        renderer.set_cursor_visible(true);
        renderer.set_reset_style(true);
        renderer.set_color_profile(Profile::Ansi);
        renderer.set_optimizations(Optimizations::default());
        Self::from_parts(
            writer,
            Canvas::new(size.width, size.height),
            renderer,
            Vec::new(),
        )
    }
}

impl<W, G, P, D> Screen<W, G, P, D> {
    /// A screen from its parts, as [`into_parts`](Self::into_parts) returns
    /// them. `queue` holds bytes still to be written, which go out first.
    pub fn from_parts(
        writer: W,
        canvas: Canvas<G, P, D>,
        renderer: Renderer,
        queue: Vec<u8>,
    ) -> Self {
        Self {
            writer,
            canvas,
            renderer,
            queue,
        }
    }

    /// The writer, canvas, renderer, and the bytes not yet written, which a
    /// short write leaves mid-sequence: write them before anything else.
    pub fn into_parts(self) -> (W, Canvas<G, P, D>, Renderer, Vec<u8>) {
        (self.writer, self.canvas, self.renderer, self.queue)
    }

    /// The writer frames are rendered into.
    pub fn writer(&self) -> &W {
        &self.writer
    }

    /// The writer, mutably. Bytes written to it directly bypass the queue,
    /// so they can arrive before queued ones; prefer writing through the
    /// screen, which implements [`Write`].
    pub fn writer_mut(&mut self) -> &mut W {
        &mut self.writer
    }

    /// The writer, dropping anything still queued.
    pub fn into_writer(self) -> W {
        self.writer
    }

    /// The canvas.
    pub fn canvas(&self) -> &Canvas<G, P, D> {
        &self.canvas
    }

    /// The canvas, mutably.
    pub fn canvas_mut(&mut self) -> &mut Canvas<G, P, D> {
        &mut self.canvas
    }

    /// The renderer.
    pub fn renderer(&self) -> &Renderer {
        &self.renderer
    }

    /// The renderer, mutably.
    pub fn renderer_mut(&mut self) -> &mut Renderer {
        &mut self.renderer
    }
}

/// Settings of the screen's renderer, forwarded so they read as the
/// screen's own.
macro_rules! forward {
    ($($name:ident(&mut self $(, $arg:ident: $ty:ty)*) $(-> $ret:ty)?;)*) => {$(
        #[doc = concat!("See [`Renderer::", stringify!($name), "`].")]
        pub fn $name(&mut self $(, $arg: $ty)*) $(-> $ret)? {
            self.renderer.$name($($arg),*)
        }
    )*};
    ($($name:ident(&self) -> $ret:ty;)*) => {$(
        #[doc = concat!("See [`Renderer::", stringify!($name), "`].")]
        pub fn $name(&self) -> $ret {
            self.renderer.$name()
        }
    )*};
}

impl<W, G, P, D> Screen<W, G, P, D> {
    forward! {
        set_placement(&mut self, placement: Placement);
        set_history(&mut self, history: History);
        set_drift(&mut self, drift: Drift);
        set_color_profile(&mut self, profile: Profile);
        set_optimizations(&mut self, optimizations: Optimizations);
        set_autowrap(&mut self, autowrap: bool);
        set_synchronized_output(&mut self, enabled: bool);
        set_external_sync(&mut self, enabled: bool);
        set_scroll_optimize(&mut self, enabled: bool);
        set_reset_style(&mut self, enabled: bool);
        set_cursor_visible(&mut self, visible: bool);
        clear_cursor_position(&mut self);
        invalidate_tracked_cursor(&mut self);
        assume_default_pen(&mut self);
        forget_pen(&mut self);
        invalidate(&mut self);
    }
    forward! {
        placement(&self) -> Placement;
        history(&self) -> History;
        color_profile(&self) -> Profile;
        optimizations(&self) -> Optimizations;
        synchronized_output(&self) -> bool;
        cursor_visible(&self) -> bool;
        tracked_cursor(&self) -> Option<Position>;
        last_size(&self) -> Option<Size>;
    }

    /// Choose fullscreen or inline placement. See [`Renderer::set_placement`].
    pub fn set_fullscreen(&mut self, fullscreen: bool) {
        self.renderer.set_placement(if fullscreen {
            Placement::Fullscreen
        } else {
            Placement::Inline
        });
    }

    /// Whether frames fill the screen rather than an inline band.
    pub fn fullscreen(&self) -> bool {
        self.renderer.placement() != Placement::Inline
    }

    /// See [`Renderer::set_cursor_position`].
    pub fn set_cursor_position(&mut self, pos: impl Into<Position>) {
        self.renderer.set_cursor_position(pos);
    }

    /// See [`Renderer::set_tracked_cursor`].
    pub fn set_tracked_cursor(&mut self, pos: impl Into<Position>) {
        self.renderer.set_tracked_cursor(pos);
    }

    /// See [`Renderer::configure_terminal`].
    pub fn configure_terminal(&mut self, env: &dyn crate::terminal::Env, is_tty: bool) {
        self.renderer.configure_terminal(env, is_tty);
    }
}

impl<W, G: Plane<Glyph>, P: Plane<Pen>, D: Plane<RowDamage>> Screen<W, G, P, D> {
    /// Forget what `len` cells from `(x, y)` show, as after something else
    /// drew there; the next render draws them again.
    pub fn invalidate_cells(&mut self, x: u16, y: u16, len: u16) {
        self.renderer.forget_cells(x, y, len);
        self.canvas.touch_columns(x, y, len);
    }
}

impl<W: Write, G: Plane<Glyph>, P: Plane<Pen>, D: Plane<RowDamage>> Screen<W, G, P, D> {
    /// Render the canvas and deliver the bytes. On a short write,
    /// [`Write::flush`] retries only what is left.
    pub fn render(&mut self) -> io::Result<()> {
        self.renderer.render(&mut self.canvas, &mut self.queue);
        self.flush()
    }

    /// Insert `content` into the scrollback above the managed area and flush
    /// it to the writer. Inline this pushes the lines into the terminal's
    /// scrollback; in fullscreen they go into the alternate screen's hidden
    /// scrollback. Styled text preserves the managed area in place, so no
    /// redraw is needed and a following [`render`](Screen::render) sees no change.
    /// An empty string is a no-op.
    ///
    /// # Input
    ///
    /// Content must contain only text, newlines, tabs, complete SGR style
    /// sequences, and OSC 8 hyperlinks. Cursor movement, erasure, scrolling,
    /// and mode changes fall outside this contract and can overwrite the
    /// managed area or preceding output. This includes standalone NEL, IND,
    /// and RI controls and their equivalent escape sequences.
    ///
    /// Wrapped rows follow the canvas's width policy. ANSI escapes contribute
    /// no width. A full final row skips erasure to preserve its last column.
    /// Tabs use stops every eight columns and clamp at the right edge, which
    /// [`Program`](crate::program::Program) establishes; a caller that drives
    /// `Screen` directly must establish the same stops. Insertion uses the
    /// last rendered height and leaves pending cell edits staged.
    ///
    /// Supported UTF-8 C1 style and hyperlink sequences use their 7-bit
    /// terminal forms for both measurement and output. Hyperlink payloads
    /// retain their original UTF-8 bytes.
    ///
    /// # Errors
    ///
    /// Returns any error from flushing the inserted lines to the writer.
    pub fn insert_above(&mut self, content: &str) -> io::Result<()> {
        if content.is_empty() {
            return Ok(());
        }
        let (width, policy) = (self.canvas.width(), self.canvas.width_policy());
        let content = normalize_insert_above(content, policy.mode, policy.eaw_wide);
        let escaped = content.contains('\x1b');
        // The lines are measured with a stop every eight columns; where the
        // renderer set stops of its own, the tabs go out as those spaces.
        let content = if self.renderer.sets_tab_stops() && content.contains('\t') {
            Cow::Owned(
                content
                    .split('\n')
                    .map(|line| expand_tabs(line, width, policy))
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        } else {
            content
        };
        let height = self
            .renderer
            .last_size()
            .map_or(self.canvas.height(), |size| size.height);
        let y = self.renderer.tracked_cursor().unwrap_or_default().y;
        // The feeds below scroll with the pen's background.
        self.renderer.reset_pen(&mut self.queue);
        let out = &mut self.queue;

        out.push(b'\r');
        let bottom = height.saturating_sub(1);
        if y < bottom {
            crate::ansi::cursor::push_cud(out, bottom - y);
        } else if y > bottom {
            // An immediate cursor move can enter rows of a pending growth.
            crate::ansi::cursor::push_cuu(out, y - bottom);
        }

        let lines: Vec<&str> = content.split('\n').collect();
        let sizes: Vec<_> = lines
            .iter()
            .map(|line| rows_taken(line, width, policy))
            .collect();
        let offset = sizes
            .iter()
            .fold(0u16, |sum, &(rows, _)| sum.saturating_add(rows));
        out.extend(std::iter::repeat_n(b'\n', usize::from(offset)));
        let up = offset.saturating_add(height).saturating_sub(1);
        if up > 0 {
            crate::ansi::cursor::push_cuu(out, up);
        }
        crate::ansi::screen::push_insert_lines(out, offset);
        for (line, &(_, column)) in lines.iter().zip(&sizes) {
            out.extend_from_slice(line.as_bytes());
            if width == 0 || column != usize::from(width) {
                out.extend_from_slice(crate::ansi::screen::ERASE_LINE_RIGHT);
            }
            out.extend_from_slice(b"\r\n");
        }
        self.renderer.set_tracked_cursor(Position::ORIGIN);
        // Content with sequences of its own may leave its pen, or a link,
        // behind; plain text leaves the reset one.
        if escaped {
            self.renderer.forget_pen();
        }
        self.flush()
    }

    /// Move the terminal cursor now to a canvas position and flush.
    ///
    /// A column at or past the width wraps into the following row, and the
    /// row is clamped to the last. Past a cluster the terminal may draw at
    /// another width, the move writes that cluster again so the terminal
    /// places the cursor, which only it can then name. A target inside the
    /// cluster stops on it.
    ///
    /// This is imperative and separate from the
    /// [resting position](Renderer::set_cursor_position), which the next
    /// render restores.
    pub fn move_cursor_to(&mut self, pos: impl Into<Position>) -> io::Result<()> {
        self.stage_move_cursor_to(pos.into());
        self.flush()
    }

    /// Move the cursor now by `(dx, dy)` from the
    /// [tracked cursor](Renderer::tracked_cursor), or from the origin when
    /// that is unknown, and flush. See [`move_cursor_to`](Self::move_cursor_to).
    pub fn move_cursor_by(&mut self, dx: i16, dy: i16) -> io::Result<()> {
        let cur = self.renderer.tracked_cursor().unwrap_or(Position::ORIGIN);
        self.move_cursor_to((
            cur.x.saturating_add_signed(dx),
            cur.y.saturating_add_signed(dy),
        ))
    }

    pub(crate) fn stage_move_cursor_to(&mut self, target: Position) {
        let size = self.canvas.size();
        self.renderer
            .move_cursor(&self.canvas, &mut self.queue, size, target);
    }

    /// Queue a move to the bottom row of the last rendered frame, so a shell
    /// handed the terminal starts below it. The last frame's height is used,
    /// so a terminal that grew since does not push the cursor further down.
    pub(crate) fn park_cursor(&mut self) -> io::Result<()> {
        if let Some(last) = self.renderer.last_size()
            && last.height > 0
        {
            self.renderer.move_cursor(
                &self.canvas,
                &mut self.queue,
                last,
                Position::new(0, last.height - 1),
            );
        }
        // What is written next is unstyled and links nowhere.
        self.renderer.reset_pen(&mut self.queue);
        Ok(())
    }

    /// Stage a reset of the pen and the close of any link, so what is
    /// written next is unstyled.
    pub(crate) fn reset_pen(&mut self) {
        self.renderer.reset_pen(&mut self.queue);
    }

    /// Forget where the cursor is, as when the terminal comes back from the
    /// shell, so the next frame starts from the cursor's row instead of
    /// stepping from a stale one.
    pub(crate) fn invalidate_cursor(&mut self) {
        self.renderer.invalidate_tracked_cursor();
    }
}

impl<W: Write> Screen<W> {
    /// Resize the canvas and repaint everything. In fullscreen pass the
    /// terminal's size; inline, its width and the band's height.
    ///
    /// The repaint happens even when the size is the same: a resize report
    /// can follow a font change that moves where cells land, which no diff
    /// can see. [`Program::autoresize`](crate::program::Program::autoresize)
    /// skips the call when the size already matches.
    pub fn resize(&mut self, size: impl Into<Size>) {
        let size = size.into();
        self.canvas.resize(size.width, size.height);
        self.renderer.repaint();
    }

    /// Change the band's height, keeping what it shows. The next render
    /// draws new rows and erases removed ones.
    pub fn resize_height(&mut self, height: u16) {
        self.canvas.resize(self.canvas.width(), height);
    }
}

impl<W: Write, G, P, D> Write for Screen<W, G, P, D> {
    /// Queue raw bytes after anything queued before them. They reach the
    /// writer on the next [`flush`](Self::flush).
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.queue.extend_from_slice(buf);
        Ok(buf.len())
    }

    /// Deliver the queue to the writer and flush it. A write error keeps
    /// only what was not written; a flush error leaves the queue empty.
    fn flush(&mut self) -> io::Result<()> {
        if !self.queue.is_empty() {
            #[cfg(debug_assertions)]
            crate::trace::tee_output(&self.queue);
            let mut written = 0;
            let result = loop {
                if written == self.queue.len() {
                    break Ok(());
                }
                match self.writer.write(&self.queue[written..]) {
                    Ok(0) => {
                        break Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "writer returned 0 with non-empty buffer",
                        ));
                    }
                    Ok(count) => written += count,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => break Err(error),
                }
            };
            self.queue.drain(..written);
            result?;
        }
        self.writer.flush()
    }
}

impl<W, G, P, D> std::ops::Deref for Screen<W, G, P, D> {
    type Target = Canvas<G, P, D>;
    fn deref(&self) -> &Self::Target {
        &self.canvas
    }
}

impl<W, G, P, D> std::ops::DerefMut for Screen<W, G, P, D> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.canvas
    }
}

/// The rows `line` takes when printed from the first column of a row
/// `width` wide, and the column it ends on.
fn rows_taken(line: &str, width: u16, policy: WidthPolicy) -> (u16, usize) {
    let mut rows = 1u16;
    let mut column = 0usize;
    let width = usize::from(width);
    let mut advance = |mut column: usize, cells: usize| {
        if cells == 0 {
            return column;
        }
        if width > 0 && column > 0 && column + cells > width {
            rows = rows.saturating_add(1);
            column = 0;
        }
        column += cells;
        if width > 0 && column > width {
            rows = rows.saturating_add(((column - 1) / width) as u16);
            column = (column - 1) % width + 1;
        }
        column
    };
    for token in crate::ansi::text::tokenize(line.as_bytes(), policy.mode, policy.eaw_wide) {
        match token.kind {
            // A tab preserves pending wrap instead of starting a new row.
            crate::ansi::text::TokenKind::Control
                if token.control == b'\t' && width > 0 && column < width =>
            {
                let interval = usize::from(crate::renderer::term::moves::TAB_STOP);
                column = ((column / interval + 1) * interval).min(width - 1);
            }
            crate::ansi::text::TokenKind::Text => {
                if policy.mode == WidthMode::Grapheme {
                    column = advance(column, usize::from(token.width));
                } else {
                    // Code-point terminals can wrap within a joined cluster.
                    for ch in std::str::from_utf8(token.bytes).unwrap().chars() {
                        column = advance(
                            column,
                            usize::from(crate::text::char_width(ch, policy.eaw_wide)),
                        );
                    }
                }
            }
            _ => {}
        }
    }
    (rows, column)
}

/// `line` with each tab spelled as the spaces to the stop it reaches at one
/// every eight columns, as [`rows_taken`] measures it, for a terminal
/// holding other stops.
fn expand_tabs(line: &str, width: u16, policy: WidthPolicy) -> String {
    use crate::ansi::text::{TokenKind, tokenize};
    let mut out = String::with_capacity(line.len());
    for token in tokenize(line.as_bytes(), policy.mode, policy.eaw_wide) {
        let text = std::str::from_utf8(token.bytes).unwrap_or_default();
        if token.kind == TokenKind::Control && token.control == b'\t' {
            let (_, column) = rows_taken(&out, width, policy);
            let interval = usize::from(crate::renderer::term::moves::TAB_STOP);
            if width > 0 && column < usize::from(width) {
                let stop = ((column / interval + 1) * interval).min(usize::from(width) - 1);
                out.extend(std::iter::repeat_n(' ', stop - column));
            }
        } else {
            out.push_str(text);
        }
    }
    out
}

fn normalize_insert_above(content: &str, mode: WidthMode, eaw_wide: bool) -> Cow<'_, str> {
    use crate::ansi::text::{TokenKind, tokenize};

    if !content
        .chars()
        .any(|ch| ('\u{80}'..='\u{9f}').contains(&ch))
    {
        return Cow::Borrowed(content);
    }
    let mut output = Vec::with_capacity(content.len());
    for token in tokenize(content.as_bytes(), mode, eaw_wide) {
        match token.kind {
            TokenKind::Text => output.extend_from_slice(token.bytes),
            TokenKind::Control if token.bytes.len() == 2 => {
                output.extend_from_slice(&[0x1b, token.control - 0x40]);
            }
            TokenKind::Control => output.extend_from_slice(token.bytes),
            TokenKind::Escape => {
                let mut sequence = token.bytes;
                let string = matches!(
                    sequence,
                    [0xc2, 0x90 | 0x98 | 0x9d | 0x9e | 0x9f, ..]
                        | [0x1b, b'P' | b'X' | b']' | b'^' | b'_', ..]
                );
                if let [0xc2, control @ 0x80..=0x9f, rest @ ..] = sequence {
                    output.extend_from_slice(&[0x1b, control - 0x40]);
                    sequence = rest;
                }
                // Only string framing changes; encoded controls inside the payload stay opaque.
                if string && let Some(payload) = sequence.strip_suffix(&[0xc2, 0x9c]) {
                    output.extend_from_slice(payload);
                    output.extend_from_slice(b"\x1b\\");
                } else {
                    output.extend_from_slice(sequence);
                }
            }
        }
    }
    Cow::Owned(String::from_utf8(output).unwrap())
}

impl<W, G, P, D> Bounded for Screen<W, G, P, D> {
    fn bounds(&self) -> Rect {
        self.canvas.bounds()
    }
}

impl<W, G: Plane<Glyph>, P: Plane<Pen>, D: Plane<RowDamage>> Surface for Screen<W, G, P, D> {
    type Read<'cell>
        = <Canvas<G, P, D> as Surface>::Read<'cell>
    where
        Self: 'cell;
    fn cell(&self, pos: Position) -> Option<Self::Read<'_>> {
        self.canvas.cell(pos)
    }
}

impl<W, G: Plane<Glyph>, P: Plane<Pen>, D: Plane<RowDamage>> SurfaceMut for Screen<W, G, P, D> {
    fn set_cell(&mut self, pos: Position, cell: &Cell) {
        self.canvas.set_cell(pos, cell);
    }
    type Edit<'cell>
        = <Canvas<G, P, D> as SurfaceMut>::Edit<'cell>
    where
        Self: 'cell;
    fn cell_mut(&mut self, pos: Position) -> Option<Self::Edit<'_>> {
        self.canvas.cell_mut(pos)
    }
    fn clear(&mut self) {
        SurfaceMut::clear(&mut self.canvas);
    }
    fn insert_lines(&mut self, y: u16, n: u16, bottom: u16, fill: &Cell) {
        self.canvas.insert_lines(y, n, bottom, fill);
    }
    fn delete_lines(&mut self, y: u16, n: u16, bottom: u16, fill: &Cell) {
        self.canvas.delete_lines(y, n, bottom, fill);
    }
    fn insert_cells(&mut self, pos: Position, n: u16, right: u16, fill: &Cell) {
        self.canvas.insert_cells(pos, n, right, fill);
    }
    fn delete_cells(&mut self, pos: Position, n: u16, right: u16, fill: &Cell) {
        self.canvas.delete_cells(pos, n, right, fill);
    }
}

impl<W, G: Plane<Glyph>, P: Plane<Pen>, D: Plane<RowDamage>> TextSurface for Screen<W, G, P, D> {
    fn set_str(
        &mut self,
        pos: impl Into<Position>,
        s: &str,
        pen: impl Into<crate::text::Pen>,
    ) -> Position {
        self.canvas.set_str(pos, s, pen)
    }
    fn width_mode(&self) -> WidthMode {
        self.canvas.width_mode()
    }
    fn eaw_wide(&self) -> bool {
        self.canvas.eaw_wide()
    }
    fn str_width(&self, s: &str) -> u16 {
        self.canvas.str_width(s)
    }
}

impl<W, G: Plane<Glyph>, P: Plane<Pen>, D: Plane<RowDamage>> Screen<W, G, P, D> {
    /// Paint one rich cell, accepting a position or a coordinate pair.
    pub fn set_cell(&mut self, pos: impl Into<Position>, cell: &Cell) {
        self.canvas.set_cell(pos.into(), cell);
    }

    /// Borrow a rich cell to edit in place.
    pub fn cell_mut(
        &mut self,
        pos: impl Into<Position>,
    ) -> Option<<Canvas<G, P, D> as SurfaceMut>::Edit<'_>> {
        self.canvas.cell_mut(pos.into())
    }
}
