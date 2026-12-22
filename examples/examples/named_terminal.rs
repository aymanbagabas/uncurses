//! What a frame costs once the terminal has named itself.
//!
//! Run with `cargo run -p examples --example named_terminal`.
//! A page of text scrolls sideways, is selected, then dimmed behind a boxed
//! dialog, then ruled off, and then a counter ticks in its corner while the
//! caret waits elsewhere. Beside a list, a log then scrolls a line and its
//! lines change.
//! Each terminal's answers to a `Probe` go through
//! [`Optimizations::with_probed`], and the tables show the bytes each frame
//! takes: xterm lists horizontal scrolling and moves the text with it, puts the
//! selection into reverse video in place, and repeats the rule and fills the
//! sides of a box from the patch that taught it to, kitty changes any look of
//! the text in place and brackets a frame with the shorter synchronized-output
//! markers, and all three save the caret and restore it and draw a box's lines
//! in DEC Special Graphics. With synchronized output, a terminal without
//! margins scrolls the log's whole rows and draws the list again. Raw mode adds
//! tab stops of the renderer's own at the log's edge. The answers are written
//! here, so no terminal is needed; `Program::apply_defaults` does the same with
//! real ones.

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
        canvas.put_str(24, 9, &format!("┌{}┐", "─".repeat(30)), border);
        for y in 10..13 {
            canvas.put_str(24, y, &format!("│{:^30}│", ""), border);
        }
        canvas.put_str(24, 13, &format!("└{}┘", "─".repeat(30)), border);
        canvas.put_str(31, 11, "Discard changes?", border);
    }
    if ruled {
        canvas.put_str(0, H - 1, &"─".repeat(usize::from(W)), border);
    }
    canvas.put_str(W - 1, H - 2, &count.to_string(), border);
}

/// Paint a list of files and, beside it from column `LOG`, a log scrolled
/// `scrolled` lines, its words as they are at `tick`.
fn paint_log(canvas: &mut Canvas, scrolled: usize, tick: usize) {
    canvas.clear();
    let pen = canvas.pen(&Style::new());
    for y in 0..H {
        let line = usize::from(y) + scrolled;
        let word = ["read", "wrote", "moved"][(line + tick) % 3];
        let bytes = line * 37 % 1000;
        canvas.put_str(0, y, &format!("file-{y:02}.rs"), pen);
        canvas.put_str(LOG, y, &format!("{line:>4} {word:<6}{bytes:>5} bytes"), pen);
    }
}

/// Where the log starts, between the default tab stops.
const LOG: u16 = 21;

/// The renderer for a terminal that answered as `name` does, in raw mode.
fn renderer_for(name: &str) -> Renderer {
    let mut caps = Capabilities::default();
    if !name.starts_with('(') {
        caps.record(&Event::TerminalName(name.into()));
    }
    if name.starts_with("XTerm") {
        // A VT420 with horizontal scrolling and rectangular editing.
        let attributes = vec![Some(64), Some(21), Some(28)];
        caps.record(&Event::PrimaryDeviceAttributes(attributes));
    }
    let mut renderer = Renderer::new();
    renderer.set_placement(Placement::Fullscreen);
    // What raw mode makes safe: tabs, backspaces, and tab stops of the
    // renderer's own, which the program puts back on exit.
    let raw = Optimizations::TABS | Optimizations::BS | Optimizations::TAB_STOPS;
    renderer.set_optimizations(Optimizations::xterm().with_probed(&caps) | raw);
    // xterm draws as it goes; the others take synchronized output.
    renderer.set_synchronized_output(!name.starts_with("XTerm") && !name.starts_with('('));
    renderer
}

fn main() {
    println!(
        "{:<18}{:>8}{:>8}{:>8}{:>8}{:>8}",
        "", "aside", "select", "dialog", "rule", "tick"
    );
    let names = [
        "(no answer)",
        "XTerm(390)",
        "ghostty 1.2.0",
        "kitty(0.39.0)",
    ];
    for name in names {
        let mut canvas = Canvas::new(W, H);
        let mut renderer = renderer_for(name);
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
    println!("\n{:<18}{:>8}{:>8}{:>8}", "", "scroll", "tail", "again");
    for name in names {
        let mut canvas = Canvas::new(W, H);
        let mut renderer = renderer_for(name);
        let mut out = Vec::new();
        paint_log(&mut canvas, 0, 0);
        renderer.render(&mut canvas, &mut out);
        print!("{name:<18}");
        for tick in 0..3 {
            out.clear();
            paint_log(&mut canvas, 1, tick);
            renderer.render(&mut canvas, &mut out);
            print!("{:>8}", out.len());
        }
        println!();
    }
}
