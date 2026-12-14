//! A planar cell grid rendered straight to bytes.
//!
//! The [`Canvas`] is the lowest layer that still diffs: two frames of
//! packed columns, each a 32-bit [`Glyph`] and a 64-bit [`Pen`] in separate
//! planes, compared and encoded in one pass per changed row. It shares no
//! state with [`Screen`](crate::screen::Screen); use it where output speed
//! matters more than the screen's richer cell model, or to build a backend.
//!
//! ## The model
//!
//! - A [`Glyph`] is what a column shows. A scalar is stored as its own UTF-8
//!   bytes, so writing it out is a single store; a cluster of several scalars
//!   is interned in the canvas and the glyph holds its index.
//! - A [`Pen`] is how a column looks. A style without an underline color or
//!   a link fits in the pen; any other is interned in the canvas.
//! - Interning hands out one value per distinct cluster or style, so equal
//!   columns are equal words and a changed column is found by integer
//!   comparison alone.
//!
//! ## Rendering
//!
//! Painting notes the columns it touches on each row. A render compares just
//! those columns of the painted frame with the shown one, a chunk of words at
//! a time, and for every changed run writes the cheapest cursor move, the
//! SGR and OSC 8 changes, and the glyphs, copying the run into the shown
//! frame as it goes. Short unchanged gaps are printed again when that is
//! shorter than moving past them, and a row that ends in blanks ends with an
//! erase. Before the row pass, a block of rows that moved together is
//! scrolled into place inside a scroll region when that costs fewer bytes
//! than painting it again.

#[cfg(uncurses_bench)]
mod bench;
mod canvas;
mod clusters;
mod diff;
mod glyph;
mod moves;
mod pen;
mod render;
mod scroll;
mod shift;
mod term;

pub use canvas::Canvas;
pub use glyph::{Glyph, GlyphText};
pub use pen::Pen;

#[cfg(test)]
mod tests;
