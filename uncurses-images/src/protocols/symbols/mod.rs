//! Ordinary text approximations of images.

mod catalog;
mod render;
mod selection;
#[cfg(test)]
mod tests;

pub use selection::SymbolSet;
use selection::Tags;

use std::io;

use uncurses::buffer::Buffer;
use uncurses::color::Profile;
use uncurses::layout::Size;
use uncurses::text::WidthPolicy;

use crate::{ImageOptions, image::Source};

/// Text symbols that approximate an image with ordinary cells.
///
/// [`ImageOptions::symbols`] selects the glyph families. The matcher samples
/// an 8-by-8 grid per cell, chooses nearby shapes, then fits foreground and
/// background colors to the output profile. Wide glyphs compete with two
/// adjacent narrow cells. Any terminal can show the result.
///
#[derive(Debug)]
pub(crate) struct SymbolImage {
    cells: Buffer,
}

impl SymbolImage {
    /// Approximate `source` with the destination cell size and output settings.
    ///
    /// Two-cell glyphs occupy adjacent columns. An unmatched final
    /// column stays blank. An empty selection for the policy returns an input
    /// error. `UPPER_LOWER` alone uses a faster two-sample path for undithered
    /// or true-color output. Dithering maps samples to the output palette
    /// before glyph matching. Colorless output emits unstyled glyphs.
    pub(crate) fn new(
        source: &Source,
        size: Size,
        options: &ImageOptions,
        cell_pixels: Size,
        profile: Profile,
        width: WidthPolicy,
    ) -> io::Result<Self> {
        let cells = source.symbols_with_policy(
            size,
            cell_pixels,
            options,
            profile,
            options.symbols.clone(),
            width.mode,
            width.eaw_wide,
        )?;
        Ok(Self { cells })
    }

    /// Borrow the ordinary cells for composition or clipped copies.
    pub(crate) fn cells(&self) -> &Buffer {
        &self.cells
    }
}
