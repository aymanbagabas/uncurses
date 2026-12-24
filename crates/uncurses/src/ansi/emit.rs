//! Typed sequences and the zero-copy encoder that writes them.
//!
//! Every sequence this crate can send is a value: [`Cup`](super::cursor::Cup)
//! moves the cursor, [`El`](super::screen::El) erases part of a line, a
//! `&str` is text. Each value implements [`Emit`], which knows the most bytes
//! the value can take and how to write them. A [`Sink`] collects values:
//!
//! ```rust
//! use uncurses::ansi::cursor::Cup;
//! use uncurses::ansi::emit::Sink;
//! use uncurses::ansi::screen::El;
//!
//! let mut frame = Vec::new();
//! frame.emit((Cup::new(4, 9), El::Right, "status"));
//! assert_eq!(frame, b"\x1b[5;10H\x1b[Kstatus");
//! ```
//!
//! ## How the bytes are written
//!
//! A sink asks the value for its bound, makes room for that many bytes once,
//! and hands the value a [`Writer`] positioned at the free space. The writer
//! stores without checking capacity, so a tuple of sequences costs one
//! capacity check for the whole batch rather than one per byte.
//!
//! Numbers are formatted without a loop. A parameter's decimal digits, what
//! stands before them and the separator or final byte after make one 64-bit
//! word; the bytes of the word past the sequence land in reserved slack and
//! are overwritten by whatever comes next. A `CUU` is one store, and a `CUP`
//! two: the introducer with the row and its `;`, then the column with its
//! `H`.
//!
//! ## The contract
//!
//! [`Emit`] is an `unsafe` trait because the writer trusts the bound: an
//! implementation that writes more than [`Emit::max_len`] bytes writes past
//! the reserved space. Every type in this crate upholds the bound, and the
//! composite impls (tuples, [`Option`], references) derive
//! their bound from their parts, so composing existing sequences never needs
//! `unsafe`. Debug builds check every store against the bound.

use std::fmt;
use std::io;
use std::marker::PhantomData;
use std::mem::MaybeUninit;

use super::seq::SmallSeq;

/// Bytes a sink reserves past a value's bound.
///
/// Word stores write eight bytes and may advance by fewer. The slack keeps
/// those stores in bounds when the value ends with one.
pub const SLACK: usize = 8;

/// A value with a terminal wire form.
///
/// # Safety
///
/// [`emit`](Self::emit) must advance the writer by at most
/// [`max_len`](Self::max_len) bytes, counting every [`Writer`] call. A word
/// store counts the bytes it advances by, not the eight it touches. Nothing
/// else is required: every `Writer` method keeps its own stores within what
/// it advances by and the slack, whatever its arguments.
pub unsafe trait Emit {
    /// The most bytes [`emit`](Self::emit) writes.
    fn max_len(&self) -> usize;

    /// Write the value's bytes.
    fn emit(&self, w: &mut Writer<'_>);
}

/// An [`Emit`] value that knows exactly how many bytes it writes.
///
/// A planner prices a sequence by its length and then writes the same
/// value, so what it priced is what goes out.
pub trait Encoded: Emit {
    /// The number of bytes [`emit`](Emit::emit) writes.
    fn encoded_len(&self) -> usize;
}

/// Somewhere to write [`Emit`] values.
pub trait Sink {
    /// Append the bytes of `value`.
    ///
    /// Pass text and byte strings by reference (`"text"`, `b"bytes"`) and
    /// group values in a tuple to write them with one capacity check.
    fn emit<E: Emit>(&mut self, value: E);
}

impl Sink for Vec<u8> {
    #[inline(always)]
    fn emit<E: Emit>(&mut self, value: E) {
        let bound = value.max_len();
        self.reserve(bound.saturating_add(SLACK));
        let len = self.len();
        // SAFETY: `reserve` left at least `bound + SLACK` bytes of spare
        // capacity after `len`, and `Emit` promises to advance by at most
        // `bound`, so every byte up to the new length is initialized.
        unsafe {
            let mut w = Writer::new(self.as_mut_ptr().add(len), bound);
            value.emit(&mut w);
            self.set_len(len + w.written());
        }
    }
}

impl<const N: usize> Sink for SmallSeq<N> {
    /// Append the bytes of `value`.
    ///
    /// Panics when the bound and the [`SLACK`] do not fit in the space left.
    #[inline(always)]
    fn emit<E: Emit>(&mut self, value: E) {
        let bound = value.max_len();
        assert!(
            bound.saturating_add(SLACK) <= N - self.len(),
            "SmallSeq<{N}> is too small"
        );
        // SAFETY: checked above; see the `Vec` impl.
        unsafe {
            let mut w = Writer::new(self.end_ptr(), bound);
            value.emit(&mut w);
            self.set_len(self.len() + w.written());
        }
    }
}

/// Write `value` to `w` with one `write_all`, or no call when it is empty.
///
/// Short values stage on the stack; longer ones stage in a vector.
pub fn write_to<E: Emit + ?Sized, W: io::Write + ?Sized>(w: &mut W, value: &E) -> io::Result<()> {
    let mut stack = SmallSeq::<256>::new();
    if value.max_len().saturating_add(SLACK) <= 256 {
        stack.emit(value);
        if stack.is_empty() {
            return Ok(());
        }
        w.write_all(stack.as_bytes())
    } else {
        w.write_all(&to_vec(value))
    }
}

/// Collect the bytes of `value` into a new vector.
pub fn to_vec<E: Emit + ?Sized>(value: &E) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.max_len() + SLACK);
    out.emit(value);
    out
}

/// The bytes of typed values in a row, for a test to feed or to look for.
#[cfg(test)]
macro_rules! seq {
    ($($value:expr),+ $(,)?) => { $crate::ansi::emit::to_vec(&($($value,)+)) };
}
#[cfg(test)]
pub(crate) use seq;

/// Assert that `$out` holds the bytes of the typed values in a row. A
/// failure prints both sides escaped.
#[cfg(test)]
macro_rules! assert_sent {
    ($out:expr, $($value:expr),+ $(,)?) => {
        assert_eq!(
            $out.escape_ascii().to_string(),
            $crate::ansi::emit::seq![$($value),+].escape_ascii().to_string(),
        )
    };
}
#[cfg(test)]
pub(crate) use assert_sent;

/// Whether `wanted` is somewhere in `out`.
#[cfg(test)]
pub(crate) fn holds(out: &[u8], wanted: &[u8]) -> bool {
    out.windows(wanted.len()).any(|w| w == wanted)
}

/// Format `value` as text.
///
/// Every sequence in this crate is ASCII, and text values are `str`, so the
/// result is valid UTF-8 whenever the value's text parts are.
///
/// ```rust
/// use uncurses::ansi::cursor::Cup;
/// use uncurses::ansi::emit::display;
///
/// assert_eq!(format!("{}", display(&Cup::new(0, 4))), "\x1b[;5H");
/// ```
pub fn display<E: Emit + ?Sized>(value: &E) -> Display<'_, E> {
    Display(value)
}

/// The [`fmt::Display`] adapter returned by [`display`].
pub struct Display<'a, E: ?Sized>(&'a E);

impl<E: Emit + ?Sized> fmt::Display for Display<'_, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut stack = SmallSeq::<256>::new();
        let heap;
        let bytes = if self.0.max_len().saturating_add(SLACK) <= 256 {
            stack.emit(self.0);
            stack.as_bytes()
        } else {
            heap = to_vec(self.0);
            &heap
        };
        f.write_str(&String::from_utf8_lossy(bytes))
    }
}

/// A write cursor over space a [`Sink`] reserved for one value.
///
/// Stores do not check capacity in release builds; [`Emit`]'s contract keeps
/// them in bounds. Debug builds assert each store.
pub struct Writer<'a> {
    pos: *mut u8,
    start: *mut u8,
    #[cfg(debug_assertions)]
    bound: *mut u8,
    _space: PhantomData<&'a mut [MaybeUninit<u8>]>,
}

impl Writer<'_> {
    /// Create a writer at `start`.
    ///
    /// # Safety
    ///
    /// `start` must be valid for writes of `bound + SLACK` bytes for the
    /// writer's lifetime.
    #[inline(always)]
    unsafe fn new(start: *mut u8, bound: usize) -> Self {
        #[cfg(not(debug_assertions))]
        let _ = bound;
        Self {
            pos: start,
            start,
            #[cfg(debug_assertions)]
            bound: start.wrapping_add(bound),
            _space: PhantomData,
        }
    }

    /// Bytes written so far.
    #[inline(always)]
    pub fn written(&self) -> usize {
        // SAFETY: both pointers are in the same allocation and `pos` only
        // moves forward from `start`.
        unsafe { self.pos.offset_from(self.start) as usize }
    }

    /// Check, in debug builds, that advancing by `len` stays within the bound.
    #[inline(always)]
    fn check(&self, len: usize) {
        #[cfg(debug_assertions)]
        assert!(
            self.pos.wrapping_add(len) <= self.bound,
            "an Emit impl wrote past its max_len"
        );
        let _ = len;
    }

    /// Write one byte.
    #[inline(always)]
    pub fn byte(&mut self, b: u8) {
        self.check(1);
        // SAFETY: `Emit`'s contract keeps the store within the reservation.
        unsafe {
            self.pos.write(b);
            self.pos = self.pos.add(1);
        }
    }

    /// Write a byte slice.
    #[inline(always)]
    pub fn bytes(&mut self, s: &[u8]) {
        self.check(s.len());
        // SAFETY: as for `byte`; `s` cannot overlap space the sink reserved.
        unsafe {
            self.pos.copy_from_nonoverlapping(s.as_ptr(), s.len());
            self.pos = self.pos.add(s.len());
        }
    }

    /// Write one byte per item, mapped by `f`.
    ///
    /// The count is known before the first store, so a simple map such as
    /// narrowing wider integers compiles to vector code.
    #[inline(always)]
    pub fn map_bytes<T: Copy>(&mut self, items: &[T], f: impl Fn(T) -> u8) {
        self.check(items.len());
        for (k, &item) in items.iter().enumerate() {
            // SAFETY: as for `byte`; `k` stays below the checked length.
            unsafe { self.pos.add(k).write(f(item)) };
        }
        // SAFETY: as above.
        self.pos = unsafe { self.pos.add(items.len()) };
    }

    /// Write a fixed-size array with one store.
    #[inline(always)]
    pub fn array<const N: usize>(&mut self, a: [u8; N]) {
        self.check(N);
        // SAFETY: as for `byte`.
        unsafe {
            self.pos.cast::<[u8; N]>().write_unaligned(a);
            self.pos = self.pos.add(N);
        }
    }

    /// Write the first `len` bytes of `a`, at most all of them.
    ///
    /// The store covers all of `a`, so the value's bound counts it whole.
    #[inline(always)]
    pub fn first_of<const N: usize>(&mut self, a: &[u8; N], len: usize) {
        self.array(*a);
        // SAFETY: back over bytes `array` just wrote.
        self.pos = unsafe { self.pos.sub(N - len.min(N)) };
    }

    /// Write the low `len` bytes of `word` in little-endian order.
    ///
    /// The store covers eight bytes; the ones past `len` fall in space that
    /// the next write or the [`SLACK`] absorbs. A `len` above eight writes
    /// and advances by eight.
    #[inline(always)]
    pub fn word(&mut self, word: u64, len: usize) {
        let len = len.min(8);
        self.check(len);
        // SAFETY: the bound covers `len` bytes and `SLACK` covers the rest
        // of the eight-byte store.
        unsafe {
            self.pos.cast::<u64>().write_unaligned(word.to_le());
            self.pos = self.pos.add(len);
        }
    }

    /// Write `r;g;b` followed by `then`, in two stores.
    ///
    /// The three components are formatted independently, so their digit
    /// arithmetic overlaps; the red and green parts, at most `255;255;`,
    /// shift together into one word.
    #[inline(always)]
    pub fn rgb_then(&mut self, r: u8, g: u8, b: u8, then: u8) {
        let part = |n: u8| {
            let (word, len) = byte_digits_of(n);
            (word | ((b';' as u64) << (8 * len)), len + 1)
        };
        let ((r, r_len), (g, g_len)) = (part(r), part(g));
        self.word(r | (g << (8 * r_len)), r_len + g_len);
        self.decimal_u8_then(b, then);
    }

    /// Write the decimal digits of `n`, which must be below 100 000.
    #[inline(always)]
    pub fn decimal(&mut self, n: u32) {
        let (word, len) = digits(n);
        self.word(word, len);
    }

    /// Write the decimal digits of `n`, below 100 000, followed by `then`.
    ///
    /// The number and its separator or final byte go out in one store.
    #[inline(always)]
    pub fn decimal_then(&mut self, n: u32, then: u8) {
        let (word, len) = digits(n);
        self.word(word | ((then as u64) << (8 * len)), len + 1);
    }

    /// Write the decimal digits of a byte followed by `then`, in one store.
    #[inline(always)]
    pub fn decimal_u8_then(&mut self, n: u8, then: u8) {
        let (word, len) = byte_digits_of(n);
        self.word(word | ((then as u64) << (8 * len)), len + 1);
    }

    /// Move back to an earlier position, discarding what was written after
    /// it. `to` must not exceed [`written`](Self::written).
    #[inline(always)]
    pub fn rewind(&mut self, to: usize) {
        assert!(to <= self.written());
        // SAFETY: `to` is within what was written.
        self.pos = unsafe { self.start.add(to) };
    }
}

/// The number of decimal digits of `n`, which must be below 100 000.
#[inline(always)]
pub const fn decimal_len(n: u32) -> usize {
    1 + (n >= 10) as usize + (n >= 100) as usize + (n >= 1_000) as usize + (n >= 10_000) as usize
}

/// The most bytes [`digits`] produces.
pub const MAX_DIGITS: usize = 5;

/// The decimal digits of `n` packed little-endian into a word, with their
/// count. `n` must be below 100 000: debug builds assert it, and a larger
/// value gives wrong digits, never more than five bytes.
///
/// The digits come out of a handful of multiplies instead of a division
/// loop. `n` splits into a top digit and a four-digit rest; the rest splits
/// into two base-100 halves, one in each 16-bit lane of a word; and one
/// multiply divides both lanes by ten at once, because for `x < 100`,
/// `x * 103 >> 10 == x / 10` (the error of `103/1024` against `1/10` stays
/// below one part in ten for every two-digit `x`). The quotient of the high
/// lane shifts down into bits the mask then drops, so the lanes never mix.
///
/// Leading zeros are zero bytes at the low end of the word, so a trailing
/// zero count finds them; one digit always remains so zero prints as `0`.
#[inline(always)]
pub const fn digits(n: u32) -> (u64, usize) {
    debug_assert!(n < 100_000);
    let top = n / 10_000;
    let rest = n - top * 10_000;
    let lanes = (rest / 100) | ((rest % 100) << 16);
    let tens = ((lanes * 103) >> 10) & 0x000F_000F;
    let ones = lanes - tens * 10;
    let raw = (top as u64) | (((tens | (ones << 8)) as u64) << 8);
    // The ones digit sits in byte 4. Setting its lowest bit caps the count
    // of leading zero bytes at four, so zero keeps one digit.
    let skip = ((raw | (1 << 32)).trailing_zeros() / 8) as usize;
    ((raw | 0x30_3030_3030) >> (8 * skip), MAX_DIGITS - skip)
}

/// The decimal digits of a byte packed little-endian into a word, with
/// their count.
///
/// The same scheme as [`digits`] at three digits: `x * 41 >> 12 == x / 100`
/// for every `x <= 255`.
#[inline(always)]
pub const fn byte_digits(n: u8) -> (u64, usize) {
    let n = n as u32;
    let hundreds = (n * 41) >> 12;
    let rest = n - hundreds * 100;
    let tens = (rest * 103) >> 10;
    let ones = rest - tens * 10;
    let raw = (hundreds | (tens << 8) | (ones << 16)) as u64;
    let skip = ((raw | (1 << 16)).trailing_zeros() / 8) as usize;
    ((raw | 0x30_3030) >> (8 * skip), 3 - skip)
}

/// [`byte_digits`] of every byte, the digits in the low three bytes and
/// their count in the top one: color parameters are mostly bytes, and one
/// load from this kilobyte replaces the digit arithmetic.
static BYTE_DIGITS: [u32; 256] = {
    let mut table = [0; 256];
    let mut n = 0;
    while n < 256 {
        let (word, len) = byte_digits(n as u8);
        table[n] = word as u32 | (len as u32) << 24;
        n += 1;
    }
    table
};

/// [`byte_digits`] from [`BYTE_DIGITS`].
#[inline(always)]
fn byte_digits_of(n: u8) -> (u64, usize) {
    let entry = BYTE_DIGITS[usize::from(n)];
    (u64::from(entry & 0x00FF_FFFF), (entry >> 24) as usize)
}

// ---------------------------------------------------------------------------
// Composite values.

// SAFETY: writes exactly `len` bytes.
unsafe impl Emit for [u8] {
    #[inline(always)]
    fn max_len(&self) -> usize {
        self.len()
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        w.bytes(self);
    }
}

// SAFETY: writes exactly `len` bytes.
unsafe impl Emit for str {
    #[inline(always)]
    fn max_len(&self) -> usize {
        self.len()
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        w.bytes(self.as_bytes());
    }
}

// SAFETY: writes exactly `N` bytes.
unsafe impl<const N: usize> Emit for [u8; N] {
    #[inline(always)]
    fn max_len(&self) -> usize {
        N
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        w.array(*self);
    }
}

// SAFETY: writes one byte.
unsafe impl Emit for u8 {
    #[inline(always)]
    fn max_len(&self) -> usize {
        1
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        w.byte(*self);
    }
}

// SAFETY: writes the UTF-8 form, at most four bytes.
unsafe impl Emit for char {
    #[inline(always)]
    fn max_len(&self) -> usize {
        4
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        w.bytes(self.encode_utf8(&mut [0; 4]).as_bytes());
    }
}

// SAFETY: delegates to `T`.
unsafe impl<T: Emit + ?Sized> Emit for &T {
    #[inline(always)]
    fn max_len(&self) -> usize {
        (**self).max_len()
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        (**self).emit(w);
    }
}

// SAFETY: `None` writes nothing; `Some` delegates.
unsafe impl<T: Emit> Emit for Option<T> {
    #[inline(always)]
    fn max_len(&self) -> usize {
        self.as_ref().map_or(0, Emit::max_len)
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        if let Some(value) = self {
            value.emit(w);
        }
    }
}

impl Encoded for [u8] {
    #[inline(always)]
    fn encoded_len(&self) -> usize {
        self.len()
    }
}

impl Encoded for str {
    #[inline(always)]
    fn encoded_len(&self) -> usize {
        self.len()
    }
}

impl<const N: usize> Encoded for [u8; N] {
    #[inline(always)]
    fn encoded_len(&self) -> usize {
        N
    }
}

impl Encoded for u8 {
    #[inline(always)]
    fn encoded_len(&self) -> usize {
        1
    }
}

impl Encoded for char {
    #[inline(always)]
    fn encoded_len(&self) -> usize {
        self.len_utf8()
    }
}

impl<T: Encoded + ?Sized> Encoded for &T {
    #[inline(always)]
    fn encoded_len(&self) -> usize {
        (**self).encoded_len()
    }
}

impl<T: Encoded> Encoded for Option<T> {
    #[inline(always)]
    fn encoded_len(&self) -> usize {
        self.as_ref().map_or(0, Encoded::encoded_len)
    }
}

macro_rules! tuple {
    ($($name:ident)+) => {
        // SAFETY: the bound is the sum of the parts' bounds, and the parts
        // are written in order.
        unsafe impl<$($name: Emit),+> Emit for ($($name,)+) {
            #[inline(always)]
            fn max_len(&self) -> usize {
                #[allow(non_snake_case)]
                let ($($name,)+) = self;
                0usize $(.saturating_add($name.max_len()))+
            }
            #[inline(always)]
            fn emit(&self, w: &mut Writer<'_>) {
                #[allow(non_snake_case)]
                let ($($name,)+) = self;
                $($name.emit(w);)+
            }
        }

        impl<$($name: Encoded),+> Encoded for ($($name,)+) {
            #[inline(always)]
            fn encoded_len(&self) -> usize {
                #[allow(non_snake_case)]
                let ($($name,)+) = self;
                0 $(+ $name.encoded_len())+
            }
        }
    };
}

tuple!(A);
tuple!(A B);
tuple!(A B C);
tuple!(A B C D);
tuple!(A B C D E);
tuple!(A B C D E F);
tuple!(A B C D E F G);
tuple!(A B C D E F G H);
tuple!(A B C D E F G H I);
tuple!(A B C D E F G H I J);
tuple!(A B C D E F G H I J K);
tuple!(A B C D E F G H I J K L);

/// Implement [`fmt::Display`] for sequence types through [`display`].
macro_rules! display_via_emit {
    ($($ty:ty),+ $(,)?) => {
        $(impl ::std::fmt::Display for $ty {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                ::std::fmt::Display::fmt(&$crate::ansi::emit::display(self), f)
            }
        })+
    };
}
pub(crate) use display_via_emit;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digits_match_display_for_every_value() {
        for n in 0..100_000u32 {
            let (word, len) = digits(n);
            let bytes = word.to_le_bytes();
            assert_eq!(&bytes[..len], n.to_string().as_bytes(), "{n}");
            assert_eq!(decimal_len(n), len, "{n}");
        }
    }

    #[test]
    fn byte_digits_match_display_for_every_byte() {
        for n in 0..=u8::MAX {
            let (word, len) = byte_digits(n);
            assert_eq!(&word.to_le_bytes()[..len], n.to_string().as_bytes());
            assert_eq!(byte_digits_of(n), (word, len));
        }
    }

    #[test]
    fn composites_concatenate_their_parts() {
        assert_eq!(to_vec(&(&b"a"[..], "", *b"bc")), b"abc");
        assert_eq!(
            to_vec(&(b'x', "y\u{e9}", 'z', None::<u8>, Some(b'!'))),
            "xy\u{e9}z!".as_bytes()
        );
    }

    /// The writer's stores land at the end of what is already there, and the
    /// slack a word store touches never counts toward the length.
    #[test]
    fn sinks_append_after_existing_bytes() {
        let mut out = b"prefix".to_vec();
        out.emit((digits_value(42), b';'));
        assert_eq!(out, b"prefix42;");

        let mut small = SmallSeq::<32>::new();
        small.extend_from_slice(b"[");
        small.emit(digits_value(7));
        assert_eq!(small.as_bytes(), b"[7");
    }

    fn digits_value(n: u32) -> impl Emit {
        struct D(u32);
        // SAFETY: up to five digits.
        unsafe impl Emit for D {
            fn max_len(&self) -> usize {
                MAX_DIGITS
            }
            fn emit(&self, w: &mut Writer<'_>) {
                w.decimal(self.0);
            }
        }
        D(n)
    }

    /// A word store never advances past what it wrote, whatever the length
    /// it is given, so an `Emit` impl that keeps to its bound cannot expose
    /// bytes nobody wrote.
    #[test]
    fn a_word_store_advances_by_at_most_eight() {
        struct Twelve;
        // SAFETY: advances by at most twelve bytes.
        unsafe impl Emit for Twelve {
            fn max_len(&self) -> usize {
                12
            }
            fn emit(&self, w: &mut Writer<'_>) {
                w.word(u64::from_le_bytes(*b"ABCDEFGH"), 12);
            }
        }
        let mut out = vec![b'Z'; 64];
        out.clear();
        out.emit(Twelve);
        assert_eq!(out, b"ABCDEFGH");
    }

    #[test]
    #[should_panic(expected = "SmallSeq<16> is too small")]
    fn a_small_sequence_rejects_values_beyond_its_space() {
        SmallSeq::<16>::new().emit([0u8; 12]);
    }

    #[test]
    fn long_values_stage_on_the_heap() {
        let long = "x".repeat(1000);
        let mut out = Vec::new();
        write_to(&mut out, long.as_str()).unwrap();
        assert_eq!(out, long.as_bytes());
        assert_eq!(display(long.as_str()).to_string(), long);
    }
}
