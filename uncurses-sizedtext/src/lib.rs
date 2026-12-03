//! Kitty sized text (OSC 66) as an uncurses screen region.
//!
//! [`SizedText`] is a [`Region`](uncurses::region::Region) that draws one
//! block of text at a larger or fractional font size. Place it on a screen
//! with [`SurfaceMut::place`](uncurses::buffer::SurfaceMut::place). The
//! screen's renderer calls the region when its area changes, and the region
//! writes or erases the block.
//!
//! [`query`] and [`Detector`] test whether the terminal supports the
//! protocol. The test draws blank sized text and compares cursor position
//! reports, as the
//! [text sizing protocol](https://sw.kovidgoyal.net/kitty/text-sizing-protocol/)
//! recommends.
//!
//! ```no_run
//! use std::sync::Arc;
//!
//! use uncurses::ansi::text_sizing::TextSizing;
//! use uncurses::buffer::SurfaceMut;
//! use uncurses::layout::Position;
//! use uncurses::program::Program;
//! use uncurses_sizedtext::SizedText;
//!
//! # fn main() -> std::io::Result<()> {
//! let mut program = Program::stdio()?;
//! let result = (|| {
//!     program.init()?;
//!     let sizing = TextSizing { scale: 2, width: 5, ..TextSizing::default() };
//!     let title = Arc::new(SizedText::new(1, "Hello", sizing)?);
//!     program.screen_mut().place(Position::new(0, 0), title);
//!     program.screen_mut().render()?;
//!     program.read_event().map(drop)
//! })();
//! let finish = program.finish();
//! result.and(finish)
//! # }
//! ```

mod detect;
mod region;

pub use detect::{Detector, Support, query};
pub use region::SizedText;
