//! Image processing and terminal images for uncurses.
//!
//! [`Image`] decodes, crops, fits, and rasterizes pixels. Two outputs draw
//! an image as ordinary cells through the usual buffer API:
//!
//! - [`Image::symbols`] approximates the pixels with text glyphs and colors.
//!   Any terminal can show the result.
//! - [`Image::kitty_placeholder`] makes Kitty Unicode placeholder cells.
//!   [`PlaceholderImages`] uploads their pixels and deletes them on request.
//!
//! Three outputs draw the pixels natively as regions. Place them with
//! [`SurfaceMut::place`](uncurses::buffer::SurfaceMut::place) in each frame:
//!
//! - [`Image::kitty`] makes a [`KittyImage`]. Its pixels upload one time and
//!   stay in the terminal until [`KittyImage::remove`].
//! - [`Image::sixel`] makes a [`SixelImage`].
//! - [`Image::iterm2`] makes an [`Iterm2Image`].
//!
//! [`ImageCapabilities`] reads the terminal support, and [`Images`] selects
//! a protocol for each image automatically.
//!
//! [`Probe`] queries Kitty graphics support and the cell size in pixels.
//! Compose it with the core probe under one Primary DA terminator, and pass
//! each reply to its [`Capabilities`] record.

mod color;
pub mod dither;
mod geometry;
mod image;
mod options;
mod probe;
mod protocols;
pub mod quant;
mod selection;

pub use ::image::{ImageFormat, imageops::FilterType};
pub use image::Image;
pub use options::{Crop, Fit, ImageOptions};
pub use probe::{Capabilities, Probe};
pub use protocols::kitty_placeholders::{PlaceholderImage, PlaceholderImages};
pub use protocols::native::{Iterm2Image, KittyImage, SixelImage};
pub use protocols::symbols::SymbolSet;
pub use selection::{ImageCapabilities, ImageProtocol, Images};

fn invalid(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message)
}
