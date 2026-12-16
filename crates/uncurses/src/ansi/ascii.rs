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

pub(crate) fn is_printable(bytes: &[u8]) -> bool {
    let (blocks, tail) = bytes.as_chunks::<16>();
    // Shift the printable range down to zero and reduce all lanes together.
    blocks
        .iter()
        .all(|block| block.iter().fold(0, |max, &b| max.max(b.wrapping_sub(SP))) < DEL - SP)
        && tail.iter().all(|b| (SP..DEL).contains(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printable_scan_checks_full_blocks_and_the_tail() {
        let mut bytes = [b'~'; 33];
        bytes[0] = b' ';
        for at in [0, 15, 16, 32] {
            for byte in [0x1f, 0x7f, 0x80] {
                let mut input = bytes;
                input[at] = byte;
                assert!(!is_printable(&input), "byte {byte:#04x} at {at}");
                assert!(is_printable(&input[..at]));
            }
        }
        assert!(is_printable(&bytes));
    }
}
