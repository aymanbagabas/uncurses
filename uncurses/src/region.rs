//! Regions: terminal content that an external manager draws over cells.
//!
//! A [`Region`] is a rectangle of cells whose pixels or glyphs come from a
//! protocol the cell model does not describe, such as a Sixel, iTerm2, or
//! Kitty image, or a Kitty sized-text block (OSC 66). The manager that owns
//! the region encodes its payload. The renderer decides when to write that
//! payload, and writes it during [`Screen::render`](crate::screen::Screen::render).
//!
//! Each covered cell carries a [`Placement`]: the region and the offset of
//! the cell from the region's top-left corner. Put a region on a surface
//! with [`SurfaceMut::place`](crate::buffer::SurfaceMut::place).
//! [`Encode`](crate::text::Encode) and other text paths read covered cells
//! as blanks.
//!
//! # Renderer behavior
//!
//! - The renderer calls [`Region::draw`] when the region first appears, when
//!   it moves, when a cell changes between the region and other content,
//!   when a region or a clear that overlaps it redraws or erases, and after
//!   a screen erase. Text that changes over other text in the area writes no
//!   payload.
//! - Overlapping regions draw from the bottom up. A region draws before each
//!   region whose cells are in its area.
//! - The renderer calls [`Region::clear`] before each later draw, and when
//!   the region leaves the frame or falls outside the screen. A screen erase
//!   takes the place of `clear`.
//! - The renderer writes the cells around and over a region with ordinary
//!   text. It writes text that overlaps the region's area after the payload.
//!   [`DrawContext::complete`] tells the payload when text covers part of
//!   the area.
//! - An error from `draw` or `clear` drops that call's bytes. The region
//!   shows blanks, the frame completes, and
//!   [`Screen::render`](crate::screen::Screen::render) returns the error.
//!   After a `clear` error, the old payload can stay on the screen. The
//!   next `render` calls `clear` again, and the region draws after that
//!   `clear` succeeds. After a `draw` error, the next `render` calls `draw`
//!   again. These retries happen even when no cell changes.
//! - The renderer redraws rows instead of scrolling them while a region is
//!   on the screen.
//!
//! # Payload contract
//!
//! The renderer moves the cursor to the region's origin before `draw`.
//! Each callback owns its cursor movement and reports the resulting position.
//! It can return `None` when the position is unknown or has pending wrap.
//! The renderer then treats the cursor as unknown and re-anchors it before
//! the next move. Each callback must also leave the pen at its default state
//! with no hyperlink open. The payload must not scroll the screen, so a
//! Sixel image must not reach the last row unless the terminal leaves the
//! cursor in place after it.

use std::fmt;
use std::io::{self, Write};
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::sync::Arc;

use crate::layout::{Position, Size};

/// Content that an external manager draws over a rectangle of cells.
///
/// The renderer calls these methods during
/// [`Screen::render`](crate::screen::Screen::render). See the
/// [module documentation](self) for when it calls them.
pub trait Region: fmt::Debug + Send + Sync + UnwindSafe + RefUnwindSafe {
    /// Return the identifier for this region.
    ///
    /// Two placements with the same id and size refer to the same region.
    /// The renderer compares ids and sizes, not pointers, to find a region
    /// between frames. A region placed again at a new size draws again.
    fn id(&self) -> u64;

    /// Return the region's size in cells.
    ///
    /// Return the same size for the life of the handle. To resize a
    /// region, place a new handle with the new size.
    fn size(&self) -> Size;

    /// Write the payload with the cursor at the region's top-left cell.
    ///
    /// The pen is the terminal default, and no hyperlink is open. Return
    /// `Some(position)` when the final cursor position is known in zero-based
    /// screen coordinates and has no pending wrap. Return `None` otherwise.
    /// The callback owns cursor movement and reports its final position.
    fn draw(&self, out: &mut dyn Write, ctx: &DrawContext) -> io::Result<Option<Position>>;

    /// Write the bytes that remove the region from the terminal.
    ///
    /// [`ClearContext::at_origin`] tells whether the cursor is at the
    /// region's last top-left cell. The renderer writes the cells of the
    /// area again after this call. Return `Some(position)` when the final
    /// cursor position is known in zero-based screen coordinates and has no
    /// pending wrap. Return `None` otherwise. The callback owns cursor
    /// movement and reports its final position.
    fn clear(&self, out: &mut dyn Write, ctx: &ClearContext) -> io::Result<Option<Position>>;
}

/// A cell's link to the region that covers it.
///
/// Two placements are equal when their regions have the same
/// [`Region::id`] and their offsets are equal.
#[derive(Clone, Debug)]
pub struct Placement {
    region: Arc<dyn Region>,
    offset: Position,
}

impl Placement {
    /// Create a placement for the cell at `offset` from the region's
    /// top-left cell.
    pub(crate) fn new(region: Arc<dyn Region>, offset: Position) -> Self {
        Self { region, offset }
    }

    /// Return the region that covers the cell.
    pub fn region(&self) -> &Arc<dyn Region> {
        &self.region
    }

    /// Return the cell's offset from the region's top-left cell.
    pub fn offset(&self) -> Position {
        self.offset
    }
}

impl PartialEq for Placement {
    fn eq(&self, other: &Self) -> bool {
        self.offset == other.offset
            && self.region.id() == other.region.id()
            && self.region.size() == other.region.size()
    }
}

impl Eq for Placement {}

/// Information that the renderer gives to [`Region::draw`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DrawContext {
    /// The screen position of the region's top-left cell.
    pub origin: Position,
    /// The erase that the renderer wrote earlier in this frame.
    pub cleared: Cleared,
    /// `true` when every cell in the region's area carries this region.
    /// `false` when other cells cover part of the area. Kitty sized text
    /// cannot share its cells with other text, so a sized-text payload
    /// writes nothing when this is `false`.
    pub complete: bool,
}

/// Information that the renderer gives to [`Region::clear`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClearContext {
    /// `true` when the cursor is at the region's last top-left cell.
    /// `false` when that cell is outside the screen, for example after the
    /// screen shrinks. Then the cursor is at an unrelated cell, so a clear
    /// that erases at the cursor must write nothing.
    pub at_origin: bool,
    /// The known cursor position before `clear` in zero-based screen
    /// coordinates, or `None` when it is unknown or pending wrap may occur.
    pub cursor: Option<Position>,
}

/// An erase that the renderer wrote before a draw.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Cleared {
    /// The renderer did not erase the screen in this frame.
    #[default]
    None,
    /// The renderer erased the whole screen with ED 2. Kitty removes image
    /// placements on this erase.
    Screen,
}
