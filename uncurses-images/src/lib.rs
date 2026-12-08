//! Cell-based terminal images for uncurses.
//!
//! [`Probe`] queries Kitty graphics features and cell and window sizes.
//! Compose it with the core probe under one Primary DA terminator, and pass
//! each reply to its [`Capabilities`] record.
//!
//! - [`Protocol::Symbols`] approximates the pixels with text glyphs and
//!   colors. Any terminal can show the result.
//! - [`Protocol::KittyPlaceholders`] shows the pixels through ordinary cells.
//!
//! [`Renderer`] selects a protocol and manages image placements on one screen.
//! [`Renderer::draw`] returns an [`ImageId`] for each placement, and
//! [`Renderer::delete`] removes that placement. Call
//! [`Screen::render`](uncurses::screen::Screen::render) to commit the frame.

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
pub use protocol::{ImageId, KittyPlaceholders, Protocol, Renderer};
pub use protocols::kitty::Passthrough;
pub use protocols::symbols::SymbolSet;

fn invalid(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message)
}
