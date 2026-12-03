//! Image processing and cell-based terminal images for uncurses.
//!
//! [`Image`] decodes, crops, fits, and rasterizes pixels. Two outputs draw
//! an image as ordinary cells through the usual buffer API:
//!
//! - [`Image::symbols`] approximates the pixels with text glyphs and colors.
//!   Any terminal can show the result.
//! - [`Image::kitty_placeholder`] makes Kitty Unicode placeholder cells.
//!   [`PlaceholderImages`] uploads their pixels and deletes them on request.

mod color;
pub mod dither;
mod geometry;
mod image;
mod options;
mod protocols;
pub mod quant;

pub use ::image::{ImageFormat, imageops::FilterType};
pub use image::Image;
pub use options::{Crop, Fit, ImageOptions};
pub use protocols::kitty_placeholders::{PlaceholderImage, PlaceholderImages};
pub use protocols::symbols::SymbolSet;

fn invalid(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message)
}
