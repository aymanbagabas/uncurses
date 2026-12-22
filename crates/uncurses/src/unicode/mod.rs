//! Unicode text primitives.
//!
//! Low-level Unicode operations shared across the crate, independent of any
//! cell, style, or terminal concern. Today this is grapheme-cluster
//! segmentation; future Unicode helpers (normalization, property lookups, and
//! the like) belong here too.
//!
//! Segmentation follows Unicode extended grapheme clusters, using ICU4X data.

mod segment;

pub use segment::graphemes;
