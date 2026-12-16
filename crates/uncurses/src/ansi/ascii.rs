//! Printable ASCII boundary constants used by the ANSI scanner.
//!
//! ## Category
//!
//! This module names the non-control byte at the start of the printable ASCII
//! range and the `DEL` byte at the end of the 7-bit control area. These values
//! are useful when classifying bytes before parsing CSI, OSC, DCS, and other
//! escape-sequence families.
//!
//! ## Conventions
//!
//! Constants are raw byte values, not escape sequences. `SP` is the literal
//! space byte (`0x20`); `DEL` is the single-byte delete control (`0x7f`).
//!
//! ## Mode interaction
//!
//! These bytes are independent of terminal modes. Higher-level modules such as
//! [`crate::ansi::text`] decide whether neighboring bytes form 7-bit (`ESC [`)
//! or 8-bit (`0x9b`) control sequences.

/// Space byte `0x20`, the first printable ASCII code point and the separator often used inside CSI parameter syntax as an intermediate byte.
pub const SP: u8 = 0x20;
/// Delete control byte `0x7f`, the last 7-bit ASCII byte. It is treated as a standalone control byte by the tokenizer.
pub const DEL: u8 = 0x7F;

/// Returns the length of the leading run of printable ASCII bytes.
pub(crate) fn printable_prefix(bytes: &[u8]) -> usize {
    let (blocks, _) = bytes.as_chunks::<16>();
    // Shift the printable range down to zero and reduce all lanes together.
    let blocks = blocks
        .iter()
        .take_while(|block| block.iter().fold(0, |max, &b| max.max(b.wrapping_sub(SP))) < DEL - SP)
        .count();
    let start = blocks * 16;
    start
        + bytes[start..]
            .iter()
            .take_while(|b| (SP..DEL).contains(b))
            .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printable_prefix_stops_in_full_blocks_and_the_tail() {
        let mut bytes = [b'~'; 33];
        bytes[0] = b' ';
        for at in [0, 15, 16, 32] {
            for byte in [0x1f, 0x7f, 0x80] {
                let mut input = bytes;
                input[at] = byte;
                assert_eq!(printable_prefix(&input), at, "byte {byte:#04x} at {at}");
            }
        }
        assert_eq!(printable_prefix(&bytes), bytes.len());
    }
}
