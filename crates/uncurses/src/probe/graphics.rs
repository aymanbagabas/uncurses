//! Whether the terminal displays PNG images over the Kitty graphics
//! protocol, asked with a query that carries one, and correlated to its own
//! image ID.

use std::io::{self, Write};
use std::num::NonZeroU32;

use base64::{Engine, engine::general_purpose::STANDARD};

use crate::ansi::sequence::controls;

/// Evidence that the terminal decoded a PNG sent to it directly.
///
/// Obtained from [`Capabilities::kitty_png`](super::Capabilities::kitty_png).
/// Use the token only with the connection that produced it.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct KittyPng(());

/// A one-pixel transparent PNG, base64.
const PIXEL: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNgAAIAAAUAAen63NgAAAAASUVORK5CYII=";

controls! {
    /// Ask whether a PNG decodes, under the image ID that follows. Direct
    /// transmission, `t=d`, is the default.
    pub(super) AskPng = [APC G a=q, f=100, i=];

    /// Ends a command, after its data.
    pub(super) EndCommand = [ST];

    /// Introduces a chunk of a PNG shown at the cursor, which stays there.
    /// Direct transmission and a last chunk, `m=0`, are the defaults, so
    /// only a chunk with more to come says so. A command names a key at
    /// least.
    pub(super) enum Chunk {
        /// The whole image.
        Whole = [APC G a=T, f=100, C=1, q=2;],
        /// The first of several.
        First = [APC G a=T, f=100, C=1, q=2, m=1;],
        /// One with more on either side.
        Middle = [APC G m=1;],
        /// The last of several.
        Last = [APC G m=0;],
    }
}

impl Chunk {
    /// The kind of chunk `i` of `count`.
    pub(super) fn of(i: usize, count: usize) -> Self {
        match (i == 0, i + 1 == count) {
            (true, true) => Self::Whole,
            (true, false) => Self::First,
            (false, false) => Self::Middle,
            (false, true) => Self::Last,
        }
    }
}

impl KittyPng {
    /// Ask the terminal to decode a one-pixel PNG, sent directly, without
    /// keeping or showing it. A terminal that can answers `OK` under the same
    /// image ID; one that cannot answers an error or nothing.
    pub(super) fn query(writer: &mut impl Write, id: NonZeroU32) -> io::Result<()> {
        write!(writer, "{AskPng}{id};{PIXEL}{EndCommand}")
    }

    /// The token, when `options` and `payload` are the terminal's `OK` to
    /// the query with image ID `id`.
    pub(super) fn confirm(
        id: NonZeroU32,
        options: &[(String, String)],
        payload: &[u8],
    ) -> Option<Self> {
        let mut ids = options.iter().filter(|(k, _)| k == "i");
        let only = ids.next().filter(|_| ids.next().is_none())?;
        (only.1.parse::<NonZeroU32>().ok()? == id && payload == b"OK").then_some(Self(()))
    }

    /// Display PNG bytes at the cursor, asking the terminal to leave the
    /// cursor in place. A terminal that predates that request moves the
    /// cursor past the image, so move it before drawing anything after.
    ///
    /// The [Kitty graphics protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/)
    /// accepts at most 4,096 encoded bytes per chunk. This uses one fixed
    /// stack buffer and direct transmission, including over SSH. The PNG
    /// remains the caller's. The terminal decodes and validates the image.
    /// Finish a transmission before interleaving other graphics commands.
    /// Use a buffered writer to bound memory on a slow connection.
    ///
    /// # Errors
    ///
    /// Returns an error on empty input or a writer failure. A successful
    /// write says nothing about image decoding or terminal resource limits.
    pub fn write(self, writer: &mut impl Write, png: &[u8]) -> io::Result<()> {
        if png.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty PNG"));
        }
        let mut encoded = [0; 4096];
        let chunks = png.chunks(3072);
        let count = chunks.len();
        for (i, raw) in chunks.enumerate() {
            let n = STANDARD.encode_slice(raw, &mut encoded).unwrap();
            write!(writer, "{}", Chunk::of(i, count))?;
            writer.write_all(&encoded[..n])?;
            write!(writer, "{EndCommand}")?;
        }
        Ok(())
    }
}
