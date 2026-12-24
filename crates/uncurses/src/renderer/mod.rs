//! The cell-diff renderer.
//!
//! A [`Canvas`] holds what the application wants shown: a [`Glyph`] and a
//! [`Pen`] per cell. A [`Renderer`] holds what it knows about the terminal,
//! and [renders](Renderer::render) a canvas by writing the cheapest bytes
//! that make the terminal show it, [fullscreen](Placement::Fullscreen) with
//! absolute moves or [inline](Placement::Inline) as a band of rows
//! addressed relative to the cursor. [`History`] chooses whether the
//! renderer keeps an image of the terminal to compare with, and
//! [`Optimizations`] lists the editing sequences the terminal supports.
//!
//! ## The model
//!
//! - A [`Glyph`] is what a column shows. A scalar is stored as its own UTF-8
//!   bytes, so writing it out is a single store; a cluster of several scalars
//!   is interned and the glyph holds its index.
//! - A [`Pen`] is how a column looks. A style without an underline color or
//!   a link fits in the pen; any other is interned.
//! - Interning hands out one value per distinct cluster or style, so equal
//!   columns are equal words and a changed column is found by integer
//!   comparison alone.
//!
//! ## Rendering
//!
//! Painting marks the columns to compare in each row. The renderer first
//! looks for blocks that can scroll into place, then scans the remaining
//! changes in row order. Scrolls, erases, and writes all update the same
//! model of the terminal. Independent writes can go out in another order
//! when moves and pen changes cost less that way.
mod atlas;
#[cfg(uncurses_bench)]
mod bench;
pub(crate) mod canvas;
pub(crate) mod caps;
mod clusters;
mod glyph;
mod pen;
mod plan;
#[allow(clippy::module_inception)]
mod renderer;
mod surface;
pub(crate) mod term;
#[cfg(test)]
mod tests;

// The cell encoder behind `Screen`.
pub(crate) mod buffer;
pub(crate) mod color_cache;
mod commit;
pub mod cost;
pub(crate) mod cursor;
#[cfg(test)]
mod cursor_planner_tests;
pub(crate) mod frame;
pub(crate) mod hash;
pub(crate) mod scroll;
pub(crate) mod sgr;
pub(crate) mod state;
pub(crate) mod sync;
pub(crate) mod tabstops;
pub(crate) mod transform;

#[cfg(test)]
mod transform_branch_tests;

#[cfg(test)]
#[path = "tests/golden.rs"]
mod golden;

#[cfg(test)]
#[path = "tests/render.rs"]
mod render_tests;

#[cfg(test)]
#[path = "tests/optimizations_golden.rs"]
mod optimizations_golden;

pub(crate) use buffer::RenderBuffer;
pub(crate) use state::CellEncoder;

pub use canvas::{Canvas, Plane, RowDamage, RowsMut};
pub use caps::Optimizations;
pub use glyph::{Glyph, GlyphText};
pub use pen::Pen;
pub use renderer::{Drift, History, Placement, Renderer};
pub use surface::{CellView, Edit};
