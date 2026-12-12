//! Progress-bar OSC sequences.
//!
//! ## Category
//!
//! OSC 9;4 communicates taskbar or tab progress state: reset, indeterminate,
//! normal percentage, error percentage, and warning percentage.
//!
//! ## OSC framing
//!
//! All sequences use `ESC ] 9 ; 4 ; state [; percentage] BEL`. Percentages passed
//! to writers are clamped into `0..=100` before emission.
//!
//! ## Mode interaction
//!
//! These notifications are not controlled by terminal modes. Unsupported
//! terminals ignore the OSC string.

use std::io::{self, Write};

use super::seq::push_u16;

/// Reset or hide progress: exact bytes `ESC ] 9 ; 4 ; 0 BEL` (`b"\x1b]9;4;0\x07"`).
pub const RESET_PROGRESS_BAR: &[u8] = b"\x1b]9;4;0\x07";

/// Set indeterminate progress: exact bytes `ESC ] 9 ; 4 ; 3 BEL` (`b"\x1b]9;4;3\x07"`).
pub const SET_INDETERMINATE_PROGRESS_BAR: &[u8] = b"\x1b]9;4;3\x07";

fn clamp_percentage(p: i32) -> u8 {
    p.clamp(0, 100) as u8
}

fn push_progress(buf: &mut Vec<u8>, state: u8, percentage: i32) {
    buf.extend_from_slice(b"\x1b]9;4;");
    buf.push(state);
    buf.push(b';');
    push_u16(buf, clamp_percentage(percentage).into());
    buf.push(0x07);
}

/// Set normal progress with `ESC ] 9 ; 4 ; 1 ; <percentage> BEL`.
///
/// `percentage` is clamped to `0..=100` before it is emitted.
pub fn write_set_progress_bar<W: Write>(w: &mut W, percentage: i32) -> io::Result<()> {
    write!(w, "\x1b]9;4;1;{}\x07", clamp_percentage(percentage))
}

/// Push the bytes of [`write_set_progress_bar`] onto the end of `buf`.
pub fn push_set_progress_bar(buf: &mut Vec<u8>, percentage: i32) {
    push_progress(buf, b'1', percentage);
}

/// Set error progress with `ESC ] 9 ; 4 ; 2 ; <percentage> BEL`.
///
/// `percentage` is clamped to `0..=100` before it is emitted.
pub fn write_set_error_progress_bar<W: Write>(w: &mut W, percentage: i32) -> io::Result<()> {
    write!(w, "\x1b]9;4;2;{}\x07", clamp_percentage(percentage))
}

/// Push the bytes of [`write_set_error_progress_bar`] onto the end of `buf`.
pub fn push_set_error_progress_bar(buf: &mut Vec<u8>, percentage: i32) {
    push_progress(buf, b'2', percentage);
}

/// Set warning progress with `ESC ] 9 ; 4 ; 4 ; <percentage> BEL`.
///
/// `percentage` is clamped to `0..=100` before it is emitted.
pub fn write_set_warning_progress_bar<W: Write>(w: &mut W, percentage: i32) -> io::Result<()> {
    write!(w, "\x1b]9;4;4;{}\x07", clamp_percentage(percentage))
}

/// Push the bytes of [`write_set_warning_progress_bar`] onto the end of `buf`.
pub fn push_set_warning_progress_bar(buf: &mut Vec<u8>, percentage: i32) {
    push_progress(buf, b'4', percentage);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_matches_write() {
        type Write1 = fn(&mut Vec<u8>, i32) -> io::Result<()>;
        type Push1 = fn(&mut Vec<u8>, i32);
        let pairs: [(Write1, Push1); 3] = [
            (write_set_progress_bar, push_set_progress_bar),
            (write_set_error_progress_bar, push_set_error_progress_bar),
            (
                write_set_warning_progress_bar,
                push_set_warning_progress_bar,
            ),
        ];
        for (write, push) in pairs {
            for percentage in [-1, 0, 9, 10, 100, 101] {
                let (mut want, mut got) = (Vec::new(), Vec::new());
                write(&mut want, percentage).unwrap();
                push(&mut got, percentage);
                assert_eq!(got, want, "{percentage}");
            }
        }
    }
}
