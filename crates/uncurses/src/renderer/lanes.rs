//! Lanes of cells and of bits, a word or vector at a time.

use super::Glyph;
use fearless_simd::{Level, Simd, dispatch, prelude::*, u8x16, u8x64, u32x8, u64x8};

/// Short strings use the target baseline. This is a compile-time choice,
/// including on machines which also support wider vectors.
#[inline(always)]
pub(super) fn printable_ascii_prefix(bytes: &[u8]) -> usize {
    dispatch!(Level::baseline(), s => prefix(s, bytes))
}

#[inline(always)]
fn prefix<S: Simd>(s: S, bytes: &[u8]) -> usize {
    let mut n = 0;
    for chunk in bytes.as_chunks::<16>().0 {
        let v = u8x16::from_slice(s, chunk);
        let bad = (v - 0x20).simd_ge(0x5f);
        if bad.any_true() {
            return n + bad.to_bitmask().trailing_zeros() as usize;
        }
        n += 16;
    }
    if let Some(word) = bytes[n..].first_chunk::<8>() {
        // A high bit, a borrow below space, or a carry into bit 7
        // above '~' marks a bad byte. Carries between lanes can only
        // affect bytes after the first failure in little-endian order.
        let word = u64::from_le_bytes(*word);
        let bad = (word
            | word.wrapping_sub(0x2020_2020_2020_2020)
            | word.wrapping_add(0x0101_0101_0101_0101))
            & 0x8080_8080_8080_8080;
        n += bad.trailing_zeros() as usize / 8;
        if bad != 0 {
            return n;
        }
    }
    n + bytes[n..]
        .iter()
        .take_while(|&&b| b.wrapping_sub(0x20) < 0x5F)
        .count()
}

/// All of `bytes` side by side.
#[inline(always)]
pub(in crate::renderer) fn load<S: Simd>(s: S, bytes: &[u8; 64]) -> u8x64<S> {
    u8x64::load_array_ref(s, bytes)
}

/// The low `n` bits, for `n` up to 64.
#[inline(always)]
pub(in crate::renderer) fn below(n: usize) -> u64 {
    1u64.checked_shl(n as u32).map_or(u64::MAX, |bit| bit - 1)
}

/// The bits set in `mask`, from the lowest.
#[inline(always)]
pub(in crate::renderer) fn ones(mut mask: u64) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        let bit = mask.trailing_zeros() as usize;
        (mask != 0).then(|| {
            mask &= mask - 1;
            bit
        })
    })
}

/// Indices of the spaces to paint with the blank pen.
#[inline(always)]
pub(super) fn spaces(bytes: &[u8; 16]) -> impl Iterator<Item = usize> {
    ones(dispatch!(Level::baseline(), s => u8x16::from_slice(s,bytes).simd_eq(0x20).to_bitmask()))
}

/// Compare incoming ASCII with its destination before the store destroys
/// the only copy of the previous image. A block is equal only when all
/// four UTF-8 bytes of each glyph and all eight bytes of its pen agree.
#[inline]
pub(super) fn ascii_equal(bytes: &[u8], glyphs: &[u32], pens: &[u64], pen: u64) -> bool {
    dispatch!(Level::baseline(), s => {
        let (lo, hi) = u8x16::from_slice(s, bytes).widen();
        let ((a, b), (c, d)) = (lo.widen(), hi.widen());
        let diff = a.simd_ne(fearless_simd::u32x4::from_slice(s, &glyphs[..4]))
            | b.simd_ne(fearless_simd::u32x4::from_slice(s, &glyphs[4..8]))
            | c.simd_ne(fearless_simd::u32x4::from_slice(s, &glyphs[8..12]))
            | d.simd_ne(fearless_simd::u32x4::from_slice(s, &glyphs[12..]));
        let ink = u64x8::from_slice(s, &pens[..8]).simd_ne(pen)
            | u64x8::from_slice(s, &pens[8..]).simd_ne(pen);
        !(diff.any_true() | ink.any_true())
    })
}

/// First different column. A single reduction across both planes skips
/// equal blocks. Extract lane bits only once, on the block that differs.
#[inline(always)]
pub(super) fn first<S: Simd>(s: S, a: &[u32], b: &[u32], x: &[u64], y: &[u64]) -> usize {
    let n = a.len();
    let mut i = 0;
    while i + 8 <= n {
        let glyphs = u32x8::from_slice(s, &a[i..i + 8]).simd_ne(u32x8::from_slice(s, &b[i..i + 8]));
        let pens = u64x8::from_slice(s, &x[i..i + 8]).simd_ne(u64x8::from_slice(s, &y[i..i + 8]));
        let changed = glyphs | fearless_simd::mask32x8::from(pens);
        if changed.any_true() {
            return i + changed.to_bitmask().trailing_zeros() as usize;
        }
        i += 8;
    }
    while i < n && (a[i] == b[i]) & (x[i] == y[i]) {
        i += 1;
    }
    i
}

/// The cells whose glyphs differ, and those whose pens do.
#[inline(always)]
pub(super) fn compare(g: &[u32; 8], p: &[u64; 8], old: &[u32; 8], saved: &[u64; 8]) -> (u64, u64) {
    dispatch!(Level::baseline(), s => (
        u32x8::from_slice(s, g).simd_ne(u32x8::from_slice(s, old)).to_bitmask(),
        u64x8::from_slice(s, p).simd_ne(u64x8::from_slice(s, saved)).to_bitmask(),
    ))
}

/// Which of eight cells differ between the frames, and which continue a wide
/// glyph in the painted one and in the shown one.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Eight {
    pub changed: u64,
    pub next: u64,
    pub shown: u64,
}

impl Eight {
    /// Look at cells of glyphs `g` and pens `p` over `old` and `saved`.
    #[inline(always)]
    pub fn of(g: &[u32; 8], p: &[u64; 8], old: &[u32; 8], saved: &[u64; 8]) -> Self {
        dispatch!(Level::baseline(), s => {
            let (next, shown) = (u32x8::from_slice(s, g), u32x8::from_slice(s, old));
            let ink = u64x8::from_slice(s, p).simd_ne(u64x8::from_slice(s, saved));
            let changed = next.simd_ne(shown) | fearless_simd::mask32x8::from(ink);
            let mut eight = Self {
                changed: changed.to_bitmask(),
                ..Self::default()
            };
            // Hardly any row holds a wide glyph.
            let inner = Glyph::CONTINUATION.0;
            let (next, shown) = (next.simd_eq(inner), shown.simd_eq(inner));
            if (next | shown).any_true() {
                eight.next = next.to_bitmask();
                eight.shown = shown.to_bitmask();
            }
            eight
        })
    }
}

/// Which of the glyphs `g` are `glyph`.
#[inline(always)]
pub(super) fn holding(g: &[u32; 8], glyph: u32) -> u64 {
    dispatch!(Level::baseline(), s => u32x8::from_slice(s, g).simd_eq(glyph).to_bitmask())
}

/// Two classifications from one set of loads. Callers which only want
/// the difference mask let the compiler discard the width calculation.
#[inline(always)]
pub(super) fn classify(g: &[u32; 8], p: &[u64; 8], old: &[u32; 8], saved: &[u64; 8]) -> (u64, u64) {
    dispatch!(Level::baseline(), s => {
        let glyphs=u32x8::from_slice(s,g);
        let ink=u64x8::from_slice(s,p).simd_ne(u64x8::from_slice(s,saved));
        let changed=glyphs.simd_ne(u32x8::from_slice(s,old)) | fearless_simd::mask32x8::from(ink);
        (changed.to_bitmask(), (glyphs-1).simd_ge(0x7f).to_bitmask())
    })
}

#[cfg(test)]
#[test]
fn overwrite_detection_reads_every_byte_of_both_planes() {
    let bytes = *b"0123456789abcdef";
    let glyphs = bytes.map(u32::from);
    let ink = 0x01ab_cdef_ffff_aabb;
    let pens = [ink; 16];
    assert!(ascii_equal(&bytes, &glyphs, &pens, ink));
    for i in 0..16 {
        let mut changed = glyphs;
        changed[i] |= 0x8000_0000;
        assert!(!ascii_equal(&bytes, &changed, &pens, ink));
        let mut styled = pens;
        styled[i] ^= 1u64 << (i * 4);
        assert!(!ascii_equal(&bytes, &glyphs, &styled, ink));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pattern_of_spaces_keeps_its_lane_order() {
        for mask in 0..=u16::MAX {
            let space = |i: usize| mask & (1 << i) != 0;
            let bytes = std::array::from_fn(|i| if space(i) { b' ' } else { b'x' });
            assert!(spaces(&bytes).eq((0..16).filter(|&i| space(i))));
        }
    }

    #[test]
    fn first_failure_across_word_and_vector_boundaries() {
        for at in 0..39 {
            for byte in 0..=u8::MAX {
                let mut bytes = [b'~'; 39];
                bytes[at] = byte;
                let expected = if (b' '..=b'~').contains(&byte) {
                    bytes.len()
                } else {
                    at
                };
                assert_eq!(printable_ascii_prefix(&bytes), expected);
            }
        }
    }
}
