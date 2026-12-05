//! Ordinary text approximations of images.

mod catalog;
mod render;
mod selection;
#[cfg(test)]
mod tests;

pub use selection::SymbolSet;
use selection::Tags;

use std::io::{self, Write};

use ::image::DynamicImage;
use uncurses::buffer::Buffer;
use uncurses::color::Profile;
use uncurses::layout::{Position, Size};
use uncurses::screen::Screen;
use uncurses::text::{TextSurface, WidthMode};

use crate::protocol::{erase, place};
use crate::{Image, ImageOptions, image::Source};

/// Text symbols that approximate an image with ordinary cells.
///
/// [`ImageOptions::symbols`] selects the glyph families. The matcher samples
/// an 8-by-8 grid per cell, chooses nearby shapes, then fits foreground and
/// background colors to the output profile. Wide glyphs compete with two
/// adjacent narrow cells. Any terminal can show the result.
///
/// [`draw`](Image::draw) and [`clear`](Image::clear) change only cells.
///
/// ```
/// use image::{DynamicImage, Rgb, RgbImage};
/// use uncurses::{color::Profile, screen::Screen};
/// use uncurses_images::{Image, ImageOptions, SymbolImage, SymbolSet};
///
/// let source = DynamicImage::ImageRgb8(RgbImage::from_pixel(1, 1, Rgb([255, 0, 0])));
/// let mut screen = Screen::new(Vec::new(), (8, 4));
/// screen.set_color_profile(Profile::TrueColor);
/// let options = ImageOptions {
///     symbols: SymbolSet::UPPER_LOWER,
///     ..ImageOptions::default()
/// };
/// let mut image = SymbolImage::new(1, &source, (2, 1).into(), &options, &screen)?;
/// image.draw(&mut screen, (1, 1))?;
/// screen.render()?;
/// assert!(String::from_utf8_lossy(screen.writer()).contains('▀'));
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Debug)]
pub struct SymbolImage {
    id: u32,
    cells: Buffer,
    shown: Option<Position>,
}

impl SymbolImage {
    /// Approximate `image` for the destination screen.
    ///
    /// The screen supplies the color profile and the text-width policy.
    /// `UPPER_LOWER` alone uses a faster two-sample path for undithered or
    /// true-color output. Dithering maps the samples to the output palette
    /// before glyph matching. Colorless output assumes light ink on a dark
    /// background and emits unstyled glyphs. The screen and options stay
    /// unchanged.
    pub fn new<W: Write>(
        id: u32,
        image: &DynamicImage,
        size: Size,
        options: &ImageOptions,
        screen: &Screen<W>,
    ) -> io::Result<Self> {
        Self::with_policy(
            id,
            image,
            size,
            options,
            screen.color_profile(),
            screen.width_mode(),
            screen.eaw_wide(),
        )
    }

    /// Approximate `image` with an explicit profile and text-width policy.
    ///
    /// Obtain `mode` and `eaw_wide` from the destination's
    /// [`TextSurface`](uncurses::text::TextSurface) implementation.
    /// Two-cell glyphs occupy adjacent columns. An unmatched final column
    /// stays blank. An empty selection for the policy returns an input error.
    pub fn with_policy(
        id: u32,
        image: &DynamicImage,
        size: Size,
        options: &ImageOptions,
        profile: Profile,
        mode: WidthMode,
        eaw_wide: bool,
    ) -> io::Result<Self> {
        Self::from_source(
            id,
            &Source::from_dynamic(image)?,
            size,
            options,
            profile,
            mode,
            eaw_wide,
        )
    }

    pub(crate) fn from_source(
        id: u32,
        source: &Source,
        size: Size,
        options: &ImageOptions,
        profile: Profile,
        mode: WidthMode,
        eaw_wide: bool,
    ) -> io::Result<Self> {
        let cells = source.symbols_with_policy(
            size,
            options,
            profile,
            options.symbols.clone(),
            mode,
            eaw_wide,
        )?;
        Ok(Self {
            id,
            cells,
            shown: None,
        })
    }

    /// Borrow the ordinary cells for composition or clipped copies.
    pub fn cells(&self) -> &Buffer {
        &self.cells
    }
}

impl Image for SymbolImage {
    fn id(&self) -> u32 {
        self.id
    }

    fn size(&self) -> Size {
        Size::new(self.cells.width(), self.cells.height())
    }

    fn draw<W: Write>(
        &mut self,
        screen: &mut Screen<W>,
        at: impl Into<Position>,
    ) -> io::Result<()> {
        place(&self.cells, screen, &mut self.shown, at.into());
        Ok(())
    }

    fn clear<W: Write>(&mut self, screen: &mut Screen<W>) -> io::Result<()> {
        if let Some(at) = self.shown.take() {
            erase(&self.cells, screen, at);
        }
        Ok(())
    }
}
