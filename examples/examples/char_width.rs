//! Compare `wcwidth` and `char_width` for a few code points.
//!
//! `wcwidth` reports a control as `-1`, as the Python wcwidth library does.
//! `char_width` reports it as `0`. The caller decides what a control does:
//! this example expands a tab to the next multiple of eight columns.
//!
//! Run with `cargo run -p examples --example char_width`.

use uncurses::text::{char_width, wcwidth};

fn main() {
    println!("{:<24} {:>7} {:>10}", "code point", "wcwidth", "char_width");
    for (c, name) in [
        ('a', "LATIN SMALL LETTER A"),
        ('\u{4e2d}', "CJK IDEOGRAPH 4E2D"),
        ('\u{301}', "COMBINING ACUTE ACCENT"),
        ('\u{ad}', "SOFT HYPHEN"),
        ('\0', "NULL"),
        ('\t', "CHARACTER TABULATION"),
        ('\x1b', "ESCAPE"),
    ] {
        println!(
            "{name:<24} {:>7} {:>10}",
            wcwidth(c, false),
            char_width(c, false)
        );
    }

    let text = "a\tb";
    let mut column = 0;
    for c in text.chars() {
        column = match wcwidth(c, false) {
            -1 if c == '\t' => (column / 8 + 1) * 8,
            -1 => column,
            w => column + w as usize,
        };
    }
    println!("\n{text:?} ends at column {column} with tab stops every 8 columns");
}
