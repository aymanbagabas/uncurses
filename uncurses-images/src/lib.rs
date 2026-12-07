//! Cell-based terminal images for uncurses.
//!
//! [`Probe`] queries the cell and window sizes. Compose it with the core probe
//! under one Primary DA terminator, and pass each reply to its
//! [`Capabilities`] record. [`Protocol::from`] captures the capabilities and
//! selects symbols. [`Protocol::symbols`] selects symbols directly.
//!
//! [`Protocol::new_image`] prepares decoded [`DynamicImage`] pixels as an
//! [`Image`]. Symbols approximate pixels with text glyphs and colors. Any
//! terminal can show the result. [`Image`] can draw and clear its ordinary cells.

mod color;
mod geometry;
mod image;
mod options;
mod probe;
mod protocol;
mod protocols;

pub use ::image::{DynamicImage, ImageFormat, imageops::FilterType};
pub use options::{Crop, Fit, ImageOptions};
pub use probe::{Capabilities, Probe};
pub use protocol::{Image, Protocol};
pub use protocols::symbols::SymbolSet;

fn invalid(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message)
}
