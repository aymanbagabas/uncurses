//! Fixed-capacity stack buffer for short escape sequences.
//!
//! [`SmallSeq`] collects the bytes of one sequence inline, then sends them to
//! a writer with one `write_all`. Hot paths use it to emit a complete command
//! with one writer call and no allocation.
//!
//! ```rust
//! use uncurses::ansi::seq::SmallSeq;
//!
//! let mut seq = SmallSeq::<16>::new();
//! seq.extend_from_slice(b"\x1b[");
//! seq.push_u8(1);
//! seq.push(b';');
//! seq.push_u8(31);
//! seq.push(b'm');
//! assert_eq!(seq.as_bytes(), b"\x1b[1;31m");
//!
//! let mut out = Vec::new();
//! seq.write_to(&mut out)?;
//! assert_eq!(out, b"\x1b[1;31m");
//! # Ok::<(), std::io::Error>(())
//! ```
//!
//! [`push_u16`] pushes decimal digits onto a `Vec<u8>`. The `push_*` sequence
//! functions in [`cursor`](super::cursor), [`screen`](super::screen),
//! [`mode`](super::mode), and [`sgr`](super::sgr) use it to build output in a
//! `Vec<u8>`.

use std::fmt;
use std::io::{self, Write};

/// A byte buffer that holds up to `N` bytes on the stack.
///
/// The caller stages every byte, including introducers, separators, and final
/// bytes. Reuse one buffer with [`clear`](Self::clear).
///
/// The push methods panic when the bytes exceed `N`. Size `N` for the longest
/// sequence the caller builds.
#[derive(Clone)]
pub struct SmallSeq<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> SmallSeq<N> {
    /// Create an empty buffer.
    #[inline]
    pub const fn new() -> Self {
        Self {
            buf: [0; N],
            len: 0,
        }
    }

    /// Return the number of staged bytes.
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Return `true` when the buffer holds no bytes.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Remove all staged bytes.
    #[inline]
    pub fn clear(&mut self) {
        self.len = 0;
    }

    /// Borrow the staged bytes.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    /// Append one byte.
    ///
    /// Panics if the buffer is full.
    #[inline]
    pub fn push(&mut self, b: u8) {
        self.buf[self.len] = b;
        self.len += 1;
    }

    /// Append a byte slice.
    ///
    /// Panics if the bytes do not fit.
    #[inline]
    pub fn extend_from_slice(&mut self, s: &[u8]) {
        let end = self.len + s.len();
        self.buf[self.len..end].copy_from_slice(s);
        self.len = end;
    }

    /// Append the decimal digits of `n`.
    ///
    /// Panics if the digits do not fit.
    #[inline]
    pub fn push_u8(&mut self, n: u8) {
        if n >= 100 {
            self.push(b'0' + n / 100);
            self.push(b'0' + n / 10 % 10);
        } else if n >= 10 {
            self.push(b'0' + n / 10);
        }
        self.push(b'0' + n % 10);
    }

    /// Write the staged bytes with one `write_all` call.
    ///
    /// Returns any I/O error from `w`. The staged bytes stay in the buffer.
    #[inline]
    pub fn write_to<W: Write>(&self, w: &mut W) -> io::Result<()> {
        w.write_all(self.as_bytes())
    }
}

impl<const N: usize> Default for SmallSeq<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> fmt::Debug for SmallSeq<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SmallSeq")
            .field(&self.as_bytes().escape_ascii().to_string())
            .finish()
    }
}

/// Push the decimal digits of `n` onto the end of `buf`.
///
/// ```rust
/// use uncurses::ansi::seq::push_u16;
///
/// let mut buf = b"\x1b[".to_vec();
/// push_u16(&mut buf, 42);
/// assert_eq!(buf, b"\x1b[42");
/// ```
#[inline]
pub fn push_u16(buf: &mut Vec<u8>, n: u16) {
    let mut digits = [0u8; 5];
    let mut start = digits.len();
    let mut n = n;
    loop {
        start -= 1;
        digits[start] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    buf.extend_from_slice(&digits[start..]);
}

/// Push `CSI <n> <final_byte>` onto `buf`.
#[inline]
pub(crate) fn push_csi(buf: &mut Vec<u8>, n: u16, final_byte: u8) {
    buf.extend_from_slice(b"\x1b[");
    push_u16(buf, n);
    buf.push(final_byte);
}

/// Push `CSI <a> ; <b> <final_byte>` onto `buf`.
#[inline]
pub(crate) fn push_csi2(buf: &mut Vec<u8>, a: u16, b: u16, final_byte: u8) {
    buf.extend_from_slice(b"\x1b[");
    push_u16(buf, a);
    buf.push(b';');
    push_u16(buf, b);
    buf.push(final_byte);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_u16_matches_display_for_every_value() {
        let mut buf = Vec::new();
        for n in 0..=u16::MAX {
            buf.clear();
            push_u16(&mut buf, n);
            assert_eq!(buf, n.to_string().as_bytes());
        }
    }
}
