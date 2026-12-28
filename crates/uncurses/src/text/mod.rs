//! Text measurement and string painting for terminal-cell surfaces.
//!
//! This module is the text layer for [`SurfaceMut`](crate::buffer::SurfaceMut):
//! it segments UTF-8 strings into grapheme clusters, measures their terminal
//! display width, and writes cells into any mutable surface implementation.
//! Painting is literal by default; the optional [`Painter`] interprets inline
//! SGR and OSC 8 escapes as styling.
//!
//! ## Width measurement and grapheme handling
//!
//! Terminal layout is expressed in cells, not bytes or scalar values. The
//! width API therefore separates **segmentation** from **measurement**:
//!
//! * [`grapheme_cells`] always walks a string as extended grapheme clusters.
//! * [`WidthMode::Wc`] measures each cluster by summing its code points.
//! * [`WidthMode::Grapheme`] measures the whole cluster with
//!   [`grapheme_width`], including variation selectors, regional indicators,
//!   emoji modifiers, zero-width joiners, conjuncts, and spacing marks.
//! * [`wcwidth`] measures a single code point and returns `-1` for controls,
//!   for callers that handle tab, line feed, and other controls themselves.
//! * [`char_width`] is [`wcwidth`] with controls reported as `0`. It is useful
//!   for code that already has its own segmentation.
//!
//! ```text
//! bytes/scalars             grapheme cluster              terminal cells
//! ┌───────────────┐         ┌───────────────┐             ┌────┬────┐
//! │ "e" + U+0301  │ ──────▶ │ "e\u{0301}"   │ ─ width 1 ▶ │ é  │    │
//! └───────────────┘         └───────────────┘             └────┴────┘
//!
//! ┌───────────────┐         ┌───────────────┐             ┌────┬────┐
//! │ "中"          │ ──────▶ │ "中"          │ ─ width 2 ▶ │ 中 │ ▶  │
//! └───────────────┘         └───────────────┘             └────┴────┘
//! ```
//!
//! A width of `0` is not written as a standalone cell. While painting, a
//! zero-width cluster is appended to the previous pending cluster so combining
//! marks and similar suffixes stay attached to the base cell.
//!
//! ## East-Asian-Width policy
//!
//! The `eaw_wide` boolean is the East-Asian Ambiguous policy. When it is
//! `true`, code points whose East-Asian-Width property is `Ambiguous` are
//! measured as two cells; when it is `false`, they are measured as one. This is
//! intentionally independent from [`WidthMode`] so callers can choose the
//! terminal's ambiguous-width policy without changing grapheme segmentation.
//!
//! ## Painting and wrapping
//!
//! [`Painter`] binds a target [`SurfaceMut`](crate::buffer::SurfaceMut), a
//! [`WidthMode`], and an `eaw_wide` policy. It paints styled strings into the
//! target, honoring inline SGR (`CSI … m`) attributes and OSC 8 hyperlinks.
//! [`WrapMode`] controls only what happens when a non-zero-width cluster would
//! cross the right edge of the clipping rectangle: truncate or continue at the
//! next row.
//!
//! ## The `TextSurface` trait
//!
//! [`TextSurface`] is the ergonomic extension trait for drawing text onto any
//! surface. A surface supplies its [`WidthMode`] and East-Asian-Width policy;
//! the trait then provides [`TextSurface::set_str`],
//! [`TextSurface::set_str_wrap`], [`TextSurface::set_str_rect`],
//! [`TextSurface::set_str_rect_wrap`], and [`TextSurface::str_width`]. This
//! keeps higher-level widgets generic over `&mut impl TextSurface` instead of
//! depending on a concrete buffer type.
//!
//! ## Width rules
//!
//! [`wcwidth`] follows `wcwidth()` of the Python wcwidth library, including
//! `-1` for controls. A spacing mark takes its own cells, as most terminals
//! draw it. [`char_width`] is the same, but reports a control as
//! `0`; the caller handles controls such as tab and line feed itself.
//! [`grapheme_width`] measures a whole grapheme cluster, the way a terminal in
//! DEC mode 2027 counts it. Both read Unicode properties from ICU4X data.

mod display;
mod emoji_vs;
mod mode;
mod painter;
mod pen;
mod surface;
mod width;

#[cfg(all(test, uncurses_bench))]
mod bench;

pub use display::{Encode, SurfaceDisplay};
pub use mode::{WidthMode, WidthPolicy, WrapMode, grapheme_cells};
pub use painter::Painter;
pub use pen::Pen;
pub use surface::TextSurface;
pub(crate) use surface::literal_width;
pub use width::{char_width, grapheme_width, wcwidth};
