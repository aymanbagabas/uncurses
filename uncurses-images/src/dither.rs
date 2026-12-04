//! Built-in and custom palette dithering.
//!
//! Put an implementation in [`crate::ImageOptions::dither`] through an `Arc`.
//! `None` selects undithered output. The default is [`FloydSteinberg`].
//! Built-ins use Oklab for color matching and diffusion.

use std::{any::Any, fmt, io};

use image::RgbImage;
use quantette::{color_map::IndexedColorMap, deps::palette::Oklab};

use crate::color;

mod builtins;
pub use builtins::{Bayer8x8, FloydSteinberg, Noise};

/// Sampled image data and destination colors.
///
/// The image pipeline supplies the complete raster. Palette entries are sRGB bytes.
/// Algorithm settings belong to the implementation.
#[derive(Clone, Copy, Debug)]
pub struct DitherContext<'a> {
    pixels: &'a RgbImage,
    palette: &'a [[u8; 3]],
}

impl<'a> DitherContext<'a> {
    /// Use a fixed sRGB palette with nearest-color lookup.
    pub fn new(pixels: &'a RgbImage, palette: &'a [[u8; 3]]) -> Self {
        Self { pixels, palette }
    }

    /// The original RGB pixels.
    pub fn pixels(&self) -> &'a RgbImage {
        self.pixels
    }

    /// The destination colors in palette index order.
    pub fn palette(&self) -> &'a [[u8; 3]] {
        self.palette
    }

    /// Map pixels to the nearest palette colors in Oklab.
    pub fn nearest(&self) -> io::Result<Vec<u8>> {
        let map = color::color_map(self.palette)?;
        Ok(map.map_to_indices(&self.colors()))
    }

    pub(crate) fn colors(&self) -> Vec<Oklab> {
        color::colors(self.pixels)
    }

    pub(crate) fn mapping(&self) -> io::Result<color::ColorMap> {
        color::color_map(self.palette)
    }
}

/// A repeatable mapping from pixels to palette indices.
///
/// Return one valid index per pixel in row order. The image pipeline validates
/// results before terminal output. Keep configuration immutable while its
/// shared handle is in use. Replace the handle when configuration changes.
pub trait Dither: Any + fmt::Debug + Send + Sync {
    fn dither(&self, context: DitherContext<'_>) -> io::Result<Vec<u8>>;

    /// Validate algorithm settings before image processing.
    fn validate(&self) -> io::Result<()> {
        Ok(())
    }

    /// Whether another implementation has equivalent configuration.
    ///
    /// Options use this method for value comparisons. An override must define
    /// an equivalence relation.
    fn same(&self, _other: &dyn Dither) -> bool {
        false
    }
}

pub(crate) fn map(dither: &dyn Dither, context: DitherContext<'_>) -> io::Result<Vec<u8>> {
    color::validate_palette(context.palette)?;
    dither.validate()?;
    let indices = dither.dither(context)?;
    color::validate_indices(
        &indices,
        context.pixels.as_raw().len() / 3,
        context.palette.len(),
    )?;
    Ok(indices)
}

#[cfg(test)]
mod tests;
