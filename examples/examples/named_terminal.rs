//! What a frame costs once the terminal has named itself.
//!
//! Run with `cargo run -p examples --example named_terminal`.
//! A page of text scrolls sideways, is selected, then dimmed behind a dialog,
//! then ruled off, and then a counter ticks in its corner while the caret waits
//! elsewhere.
//! Each terminal's answers to a `Probe` go through
//! [`Optimizations::with_probed`], and the table shows the bytes each frame
//! takes: xterm lists horizontal scrolling and moves the text with it, puts the
//! selection into reverse video in place, and repeats the rule from the patch
//! that taught it to, kitty changes any look of the text in place, and all three
//! save the caret and restore it. The answers are written here, so no terminal is needed; `Program::apply_defaults` does
//! the same with real ones.

use uncurses::event::Event;
use uncurses::probe::Capabilities;
use uncurses::renderer::{Canvas, Optimizations, Placement, Renderer};
use uncurses::style::Style;

const W: u16 = 80;
const H: u16 = 24;

const TEXT: &str = "The quick brown fox jumps over the lazy dog while the band plays on.";

/// Paint the page scrolled `aside` columns, with the rows `selected` in reverse
/// video, dimmed behind a dialog when `dialog`, with a rule for its last row when `ruled`, and with
/// `count` in the corner above it.
fn paint(
    canvas: &mut Canvas,
    aside: usize,
    selected: std::ops::Range<u16>,
    dialog: bool,
    ruled: bool,
    count: u32,
) {
    canvas.clear();
    let look = if dialog {
        Style::new().faint()
    } else {
        Style::new()
    };
    let (plain, reverse) = (canvas.pen(&look), canvas.pen(&look.reverse()));
    for y in 0..H {
        let pen = if selected.contains(&y) {
            reverse
        } else {
            plain
        };
        canvas.put_str(0, y, &TEXT[aside..], pen);
    }
    let border = canvas.pen(&Style::new().bold());
    if dialog {
        for y in 9..14 {
            canvas.put_str(24, y, &format!("{:^32}", ""), border);
        }
        canvas.put_str(32, 11, "Discard changes?", border);
    }
    if ruled {
        canvas.put_str(0, H - 1, &"─".repeat(usize::from(W)), border);
    }
    canvas.put_str(W - 1, H - 2, &count.to_string(), border);
}

fn main() {
    println!(
        "{:<18}{:>8}{:>8}{:>8}{:>8}{:>8}",
        "", "aside", "select", "dialog", "rule", "tick"
    );
    for name in [
        "(no answer)",
        "XTerm(390)",
        "ghostty 1.2.0",
        "kitty(0.39.0)",
    ] {
        let mut caps = Capabilities::default();
        if !name.starts_with('(') {
            caps.record(&Event::TerminalName(name.into()));
        }
        if name.starts_with("XTerm") {
            // A VT420 with horizontal scrolling and rectangular editing.
            let attributes = vec![Some(64), Some(21), Some(28)];
            caps.record(&Event::PrimaryDeviceAttributes(attributes));
        }
        let mut canvas = Canvas::new(W, H);
        let mut renderer = Renderer::new();
        renderer.set_placement(Placement::Fullscreen);
        renderer.set_optimizations(Optimizations::xterm().with_probed(&caps));
        renderer.set_reset_style(true);
        renderer.set_cursor_position((48, 11));

        let mut out = Vec::new();
        paint(&mut canvas, 0, 0..0, false, false, 0);
        renderer.render(&mut canvas, &mut out);
        print!("{name:<18}");
        for (selected, dialog, ruled, count) in [
            (0..0, false, false, 0),
            (3..9, false, false, 0),
            (3..9, true, false, 0),
            (3..9, true, true, 0),
            (3..9, true, true, 1),
        ] {
            out.clear();
            paint(&mut canvas, 4, selected, dialog, ruled, count);
            renderer.render(&mut canvas, &mut out);
            print!("{:>8}", out.len());
        }
        println!();
    }
}
