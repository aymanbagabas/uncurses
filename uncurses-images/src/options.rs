//! Image geometry and sampling options.

use ::image::imageops::FilterType;

use crate::SymbolSet;

pub(crate) const DEFAULT_CELL_PIXELS: (u16, u16) = (8, 16);

/// How the source occupies the destination rectangle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Fit {
    /// Preserve the aspect ratio and fit the whole image inside the rectangle.
    #[default]
    Contain,
    /// Preserve the aspect ratio and crop the excess to fill the rectangle.
    Cover,
    /// Resize independently along both axes to fill the rectangle.
    Stretch,
    /// Use source pixel dimensions before applying the scale factor.
    Original,
}

/// A source rectangle in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crop {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Image geometry and sampling settings.
///
/// Options remain unchanged when passed to an image method. Images are centered
/// in the destination. Dimensions refer to physical pixels, not square cells.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageOptions {
    /// Physical cell width and height for symbol sampling. Defaults to `(8, 16)`.
    /// Kitty placeholders use their explicit cell size instead.
    pub cell_pixels: (u16, u16),
    /// The fit mode. Defaults to containment.
    pub fit: Fit,
    /// Uniform scale after fitting. Must be finite and greater than zero.
    /// Values above one zoom in; content outside the destination is cropped.
    pub scale: f64,
    /// Override the source width:height ratio. Both components must be nonzero.
    /// Stretch uses the destination ratio instead.
    pub aspect_ratio: Option<(u32, u32)>,
    /// Select part of the source before fitting.
    pub crop: Option<Crop>,
    /// Color for transparent source pixels and unused destination space.
    pub background: [u8; 3],
    /// Resampling filter. Defaults to triangle filtering.
    pub filter: FilterType,
    /// Glyph families for [`SymbolImage`](crate::SymbolImage).
    /// Defaults to [`SymbolSet::default`].
    pub symbols: SymbolSet,
    /// Floyd-Steinberg dithering for symbols on an indexed color profile.
    /// True-color output uses the original raster. Defaults to `true`.
    pub dither: bool,
}

impl Default for ImageOptions {
    fn default() -> Self {
        Self {
            cell_pixels: DEFAULT_CELL_PIXELS,
            fit: Fit::Contain,
            scale: 1.0,
            aspect_ratio: None,
            crop: None,
            background: [0, 0, 0],
            filter: FilterType::Triangle,
            symbols: SymbolSet::default(),
            dither: true,
        }
    }
}
