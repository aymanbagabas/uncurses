//! Width-aware truncation and cutting for ANSI-decorated strings.
//!
//! ## Category
//!
//! This module shortens strings by terminal display columns while preserving
//! escape sequences such as SGR resets and OSC hyperlinks. Escape bytes do not
//! count toward width.
//!
//! ## Width conventions
//!
//! Width is computed by [`crate::ansi::text::tokenize`] using [`WidthMode`].
//! Visible text is truncated only on token boundaries; escape sequences before,
//! inside, or after the retained text are copied so terminal state remains
//! attached to the result.
//!
//! ## Mode interaction
//!
//! Truncation does not emulate terminal modes. Mode-dependent sequence semantics
//! are preserved as bytes but not interpreted.
//!
//! Sequence boundaries and widths come from [`crate::ansi::text`];
//! which byte ends a control string, and when a byte in `0x80..=0x9F`
//! is a C1 control rather than part of a character, are documented there.

use super::text::{TokenKind, WidthMode, string_width, tokenize};

#[inline]
fn bs(b: &[u8]) -> &str {
    // The tokenizer never splits a character: text tokens are whole grapheme
    // clusters, and every sequence scanner steps a whole UTF-8 character at a
    // time. Nothing enforced that, and when a scanner did split one - 0x9C is
    // 8-bit ST and also a continuation byte, so an OSC title containing a
    // check mark ended mid-character - the ill-formed bytes arrived here and
    // this was undefined behaviour. Checked where checking is free.
    debug_assert!(
        std::str::from_utf8(b).is_ok(),
        "token split a UTF-8 character: {b:?}"
    );
    // SAFETY: `b` is a token slice of `&str` input, taken on character
    // boundaries, as asserted above.
    unsafe { std::str::from_utf8_unchecked(b) }
}

/// Truncate `s` to at most `length` display columns, appending `tail` if truncation occurs.
///
/// ANSI escape sequences are preserved verbatim and do not count toward the width budget. When `length == 0`, this function returns an empty string.
pub fn truncate(s: &str, length: usize, tail: &str) -> String {
    truncate_mode(s, length, tail, WidthMode::default(), false)
}

/// Width-mode variant of [`truncate`].
///
/// `mode` and `eaw_wide` control grapheme width calculation. If the input already fits, it is returned unchanged; otherwise the visible prefix is shortened enough to fit `tail`, and trailing escape sequences are still copied.
pub fn truncate_mode(
    s: &str,
    length: usize,
    tail: &str,
    mode: WidthMode,
    eaw_wide: bool,
) -> String {
    if length == 0 {
        return String::new();
    }
    if string_width(s.as_bytes(), mode, eaw_wide) <= length {
        return s.to_string();
    }
    let tail_w = string_width(tail.as_bytes(), mode, eaw_wide);
    let budget = length.saturating_sub(tail_w);

    let mut out = String::new();
    let mut used = 0usize;
    let mut tail_inserted = false;
    for tok in tokenize(s.as_bytes(), mode, eaw_wide) {
        match tok.kind {
            TokenKind::Escape => out.push_str(bs(tok.bytes)),
            TokenKind::Control => {
                if !tail_inserted {
                    out.push_str(bs(tok.bytes));
                }
            }
            TokenKind::Text => {
                if tail_inserted {
                    continue;
                }
                let w = usize::from(tok.width);
                if used + w > budget {
                    out.push_str(tail);
                    tail_inserted = true;
                    // Continue scanning to capture trailing escapes (e.g. SGR reset).
                    continue;
                }
                out.push_str(bs(tok.bytes));
                used += w;
            }
        }
    }
    if !tail_inserted {
        out.push_str(tail);
    }
    out
}

/// Truncate `s` from the left until at most `length` display columns remain.
///
/// If truncation occurs, `prefix` is prepended after any leading escape sequences needed to preserve active terminal state.
pub fn truncate_left(s: &str, length: usize, prefix: &str) -> String {
    truncate_left_mode(s, length, prefix, WidthMode::default(), false)
}

/// Width-mode variant of [`truncate_left`].
///
/// `mode` and `eaw_wide` control grapheme width calculation. Escape sequences before the cut are retained before `prefix` so styling can carry into the visible suffix.
pub fn truncate_left_mode(
    s: &str,
    length: usize,
    prefix: &str,
    mode: WidthMode,
    eaw_wide: bool,
) -> String {
    let total = string_width(s.as_bytes(), mode, eaw_wide);
    if total <= length {
        return s.to_string();
    }
    let prefix_w = string_width(prefix.as_bytes(), mode, eaw_wide);
    let drop = total.saturating_sub(length.saturating_sub(prefix_w));

    let mut head_escapes = String::new();
    let mut out = String::new();
    let mut dropped = 0usize;
    let mut dropping = true;
    for tok in tokenize(s.as_bytes(), mode, eaw_wide) {
        match tok.kind {
            TokenKind::Escape => {
                if dropping {
                    head_escapes.push_str(bs(tok.bytes));
                } else {
                    out.push_str(bs(tok.bytes));
                }
            }
            TokenKind::Control => {
                if !dropping {
                    out.push_str(bs(tok.bytes));
                }
            }
            TokenKind::Text => {
                let w = usize::from(tok.width);
                if dropping {
                    dropped += w;
                    if dropped >= drop {
                        dropping = false;
                    }
                } else {
                    out.push_str(bs(tok.bytes));
                }
            }
        }
    }
    let mut result = String::new();
    // Preserve escapes encountered before the cut so style carries over.
    result.push_str(&head_escapes);
    result.push_str(prefix);
    result.push_str(&out);
    result
}

/// Remove `left` display columns from the start and `right` display columns from the end of `s`.
///
/// The result includes only whole grapheme clusters within the retained column interval.
/// ANSI escape sequences are preserved and do not count toward either cut amount.
pub fn cut(s: &str, left: usize, right: usize) -> String {
    cut_mode(s, left, right, WidthMode::default(), false)
}

/// Width-mode variant of [`cut`].
///
/// `mode` and `eaw_wide` control grapheme width calculation. If the requested cuts leave no visible columns, the result is empty; otherwise trailing escape sequences are retained.
pub fn cut_mode(s: &str, left: usize, right: usize, mode: WidthMode, eaw_wide: bool) -> String {
    if left == 0 && right == 0 {
        return s.to_string();
    }
    let total = string_width(s.as_bytes(), mode, eaw_wide);
    if left >= total {
        return String::new();
    }
    let keep_end = total.saturating_sub(right);
    if keep_end <= left {
        return String::new();
    }
    let mut out = String::new();
    let mut col = 0usize;
    for tok in tokenize(s.as_bytes(), mode, eaw_wide) {
        match tok.kind {
            TokenKind::Escape => out.push_str(bs(tok.bytes)),
            TokenKind::Control => {
                if col >= left && col < keep_end {
                    out.push_str(bs(tok.bytes));
                }
            }
            TokenKind::Text => {
                let w = usize::from(tok.width);
                if col >= left && col + w <= keep_end {
                    out.push_str(bs(tok.bytes));
                }
                col += w;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_basic() {
        assert_eq!(truncate("hello world", 5, ""), "hello");
    }

    #[test]
    fn truncate_with_tail() {
        assert_eq!(truncate("hello world", 8, "..."), "hello...");
    }

    #[test]
    fn truncate_no_op() {
        assert_eq!(truncate("hi", 5, "..."), "hi");
    }

    #[test]
    fn truncate_preserves_ansi() {
        let s = "\x1b[31mhello world\x1b[m";
        let got = truncate(s, 5, "");
        assert_eq!(got, "\x1b[31mhello\x1b[m");

        let s = "\x1b[31ma世\x1b[m\u{301}b\n";
        assert_eq!(truncate(s, 3, "…"), "\x1b[31ma…\x1b[m");
    }

    #[test]
    fn truncate_wide_chars() {
        assert_eq!(truncate("中文测试", 4, ""), "中文");
        // Width-3 budget with 2-wide chars: only first fits.
        assert_eq!(truncate("中文", 3, ""), "中");
        assert_eq!(truncate("a世b", 3, "…"), "a…");
        assert_eq!(truncate("a世b", 2, ""), "a");
    }

    #[test]
    fn truncate_zero_length() {
        assert_eq!(truncate("hello", 0, ""), "");
        assert_eq!(truncate("hello", 0, "..."), "");
    }

    #[test]
    fn truncate_left_basic() {
        assert_eq!(truncate_left("hello world", 5, ""), "world");
    }

    #[test]
    fn truncate_left_with_prefix() {
        assert_eq!(truncate_left("hello world", 8, "..."), "...world");
    }

    #[test]
    fn cut_basic() {
        assert_eq!(cut("hello world", 2, 2), "llo wor");
    }

    #[test]
    fn cut_wide_chars() {
        for mode in [WidthMode::Wc, WidthMode::Grapheme] {
            for (s, left, right, expected) in [
                ("a世bc", 0, 3, "a"),
                ("世ab", 1, 1, "a"),
                ("a世bc", 1, 2, "世"),
                ("世a", 1, 1, ""),
            ] {
                assert_eq!(
                    cut_mode(s, left, right, mode, false),
                    expected,
                    "s={s:?}, left={left}, right={right}, mode={mode:?}"
                );
            }
        }
    }

    #[test]
    fn cut_controls_follow_original_columns() {
        assert_eq!(cut("世a\n", 1, 0), "a");
        assert_eq!(cut("世\na", 1, 0), "\na");
    }

    #[test]
    fn cut_preserves_ansi() {
        let s = "\x1b]8;;https://example.com\x1b\\\x1b[31ma世bc\x1b[m\x1b]8;;\x1b\\";
        assert_eq!(
            cut(s, 0, 3),
            "\x1b]8;;https://example.com\x1b\\\x1b[31ma\x1b[m\x1b]8;;\x1b\\"
        );
    }

    #[test]
    fn cut_zero_zero_is_noop() {
        assert_eq!(cut("hello", 0, 0), "hello");
    }

    #[test]
    fn cut_too_wide() {
        assert_eq!(cut("hi", 10, 0), "");
    }

    #[test]
    fn truncate_preserves_osc_link() {
        let s = "\x1b]8;;https://example.com\x1b\\link text\x1b]8;;\x1b\\";
        let got = truncate(s, 4, "");
        assert_eq!(got, "\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\");

        let s = "\x1b]8;;https://example.com\x1b\\a世b\x1b]8;;\x1b\\";
        assert_eq!(
            truncate(s, 3, "…"),
            "\x1b]8;;https://example.com\x1b\\a…\x1b]8;;\x1b\\"
        );
    }
}
