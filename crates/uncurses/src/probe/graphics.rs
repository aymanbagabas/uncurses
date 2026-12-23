//! Whether the terminal displays PNG images over the Kitty graphics
//! protocol, asked with a query that carries one, and correlated to its own
//! image ID.

use std::io::{self, Write};
use std::num::NonZeroU32;

use base64::{Engine, engine::general_purpose::STANDARD};

/// Evidence that the terminal decoded a PNG sent to it directly.
///
/// Obtained from [`Capabilities::kitty_png`](super::Capabilities::kitty_png).
/// Use the token only with the connection that produced it.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct KittyPng(());

/// A one-pixel transparent PNG, base64.
const PIXEL: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNgAAIAAAUAAen63NgAAAAASUVORK5CYII=";

impl KittyPng {
    /// Ask the terminal to decode a one-pixel PNG, sent directly, without
    /// keeping or showing it. A terminal that can answers `OK` under the same
    /// image ID; one that cannot answers an error or nothing.
    pub(super) fn query(writer: &mut impl Write, id: NonZeroU32) -> io::Result<()> {
        // Direct transmission, `t=d`, is the default.
        write!(writer, "\x1b_Ga=q,i={id},f=100;{PIXEL}\x1b\\")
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
        let mut chunks = png.chunks(3072);
        let count = chunks.len();
        for i in 0..count {
            let raw = chunks.next().unwrap();
            let n = STANDARD.encode_slice(raw, &mut encoded).unwrap();
            // Direct transmission and a last chunk, `t=d` and `m=0`, are the
            // defaults; only a chunk with more to come says so.
            writer.write_all(match (i == 0, i + 1 == count) {
                (true, true) => b"\x1b_Ga=T,f=100,C=1,q=2;".as_slice(),
                (true, false) => b"\x1b_Ga=T,f=100,C=1,q=2,m=1;",
                (false, true) => b"\x1b_Gm=0;",
                (false, false) => b"\x1b_Gm=1;",
            })?;
            writer.write_all(&encoded[..n])?;
            writer.write_all(b"\x1b\\")?;
        }
        Ok(())
    }
}
