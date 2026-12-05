//! Cell-based terminal images for uncurses.
//!
//! Each image type implements [`Image`]: it has an application-supplied
//! [`id`](Image::id) and a [`size`](Image::size) in cells. It can
//! [`draw`](Image::draw) itself on a screen and [`clear`](Image::clear)
//! itself from the screen. Sources are [`DynamicImage`]
//! values. [`decode`] and [`open`] add bounded decoding, EXIF orientation,
//! and conversion to sRGB.
//!
//! [`SymbolImage`] approximates the pixels with text glyphs and colors. Any
//! terminal can show the result.

mod color;
mod geometry;
mod image;
mod options;
mod protocol;
mod protocols;

pub use ::image::{DynamicImage, ImageFormat, imageops::FilterType};
pub use image::{decode, decode_with_format, open};
pub use options::{Crop, Fit, ImageOptions};
pub use protocol::Image;
pub use protocols::symbols::{SymbolImage, SymbolSet};

fn invalid(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message)
}
