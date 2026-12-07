//! Ordinary text approximations of images.

mod catalog;
mod render;
mod selection;
#[cfg(test)]
mod tests;

pub use selection::SymbolSet;
use selection::Tags;

use std::io::{self, Write};

use uncurses::buffer::Buffer;
use uncurses::layout::{Position, Size};
use uncurses::screen::Screen;

use crate::protocol::{erase, place};
use crate::{Capabilities, ImageOptions, image::Source};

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
    shown: Option<Position>,
}

impl SymbolImage {
    /// Approximate `source` for the destination in `caps`.
    ///
    /// The capabilities supply the cell size, color profile, and text-width
    /// policy. Two-cell glyphs occupy adjacent columns. An unmatched final
    /// column stays blank. An empty selection for the policy returns an input
    /// error. `UPPER_LOWER` alone uses a faster two-sample path for undithered
    /// or true-color output. Dithering maps samples to the output palette
    /// before glyph matching. Colorless output emits unstyled glyphs.
    pub(crate) fn new(
        source: &Source,
        size: Size,
        options: &ImageOptions,
        caps: &Capabilities,
    ) -> io::Result<Self> {
        let policy = caps.width_policy();
        let cells = source.symbols_with_policy(
            size,
            caps.cell_pixels(),
            options,
            caps.color_profile(),
            options.symbols.clone(),
            policy.mode,
            policy.eaw_wide,
        )?;
        Ok(Self { cells, shown: None })
    }

    /// Borrow the ordinary cells for composition or clipped copies.
    pub(crate) fn cells(&self) -> &Buffer {
        &self.cells
    }
}

impl SymbolImage {
    pub(crate) fn draw<W: Write>(
        &mut self,
        screen: &mut Screen<W>,
        at: impl Into<Position>,
    ) -> io::Result<()> {
        place(&self.cells, screen, &mut self.shown, at.into());
        Ok(())
    }

    pub(crate) fn clear<W: Write>(&mut self, screen: &mut Screen<W>) -> io::Result<()> {
        if let Some(at) = self.shown.take() {
            erase(&self.cells, screen, at);
        }
        Ok(())
    }
}
