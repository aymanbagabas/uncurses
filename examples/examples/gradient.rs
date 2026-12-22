//! Truecolor gradient with a mouse-driven color inspector.
//!
//! Fills the window with a smooth 2D color field. Each character cell is split
//! into two side-by-side sub-pixels using the left-half block `▌`: its
//! foreground paints the left half and its background paints the right half, so
//! one column of cells carries two columns of color and the horizontal gradient
//! looks twice as smooth. Colors come from [`Color::hsl`] and the renderer
//! downsamples them to whatever the terminal's color
//! [`Profile`](uncurses::color::Profile) allows: exact on a true-color
//! terminal, quantized to 256 or 16 colors elsewhere, dropped entirely with no
//! color. Same code, every terminal.
//!
//! Hover shows the live pointer cell in a hint bar; **click** to open a
//! floating color panel (swatch, hex, RGB, HSL), like an image editor's info
//! readout. The panel prefers the cursor's bottom-right and flips to stay on
//! screen. Press `space` to toggle it back to the hint bar.
//!
//! When the terminal reports SGR-pixel mouse support
//! ([`Capabilities::supports`](uncurses::program::Capabilities::supports)), the
//! example enables pixel-accurate tracking and resolves *which half* of a cell
//! the pointer is over, reading the exact sub-pixel color. Otherwise it
//! degrades seamlessly to cell coordinates and reads the cell's left
//! sub-pixel. The example asks for the capabilities it needs itself, then
//! adapts to whatever the terminal answers.
//!
//! Run with `cargo run --example gradient`. Resize to watch it reflow;
//! press `q` or `Ctrl-C` to quit.

use std::io::Write;
use uncurses::ansi::mode::Mode;
use uncurses::buffer::Bounded;
use uncurses::cell::Cell;
use uncurses::color::Color;
use uncurses::event::{Event, Key, Mouse, mouse_pixel_to_cell};
use uncurses::probe::{Probe as _, Record, Terminator};
use uncurses::program::{Capabilities, MouseTracking, Probe, Program, ProgramOptions};
use uncurses::screen::Screen;
use uncurses::style::Style;
use uncurses::terminal::{Stdin, Stdout, Terminal};
use uncurses::text::TextSurface;

/// Saturation of the gradient field, shared by the render and the readout.
const SATURATION: f32 = 0.9;
/// Floating panel dimensions.
const BOX_W: u16 = 22;
const BOX_H: u16 = 5;

struct State {
    pointer: Option<Mouse>,
    show_box: bool,
    /// Window size in pixels, from a resize event or size reply.
    window_pixels: Option<(u16, u16)>,
}

fn main() -> std::io::Result<()> {
    // Request motion tracking and pixel-accurate coordinates. The screen only
    // turns pixels on when the terminal actually supports SGR-pixel encoding,
    // so this degrades to cell coordinates on its own.
    let mut program = Program::with_options(
        Terminal::stdio(),
        ProgramOptions {
            mouse: Some(MouseTracking::MOTION | MouseTracking::PIXELS),
            ..ProgramOptions::default()
        },
    )?;
    program.init()?;
    program.enter_alt_screen()?;
    program.hide_cursor()?;
    // `init` probes nothing, so ask for the capabilities this example needs.
    // The replies arrive as ordinary events; the run loop records each one in
    // `caps`, and `resolve` reads `MOUSE_SGR_PIXEL` from it once the terminal
    // has answered.
    let mut probe = Probe::new(program.env());
    probe.modes = vec![
        Mode::SYNCHRONIZED_OUTPUT,
        Mode::UNICODE_CORE,
        Mode::IN_BAND_RESIZE,
        Mode::MOUSE_SGR_PIXEL,
    ];
    let caps = probe.query_capabilities(program.screen_mut(), Terminator::PrimaryDa)?;
    program.screen_mut().flush()?;
    // Seed the pixel size now, and refresh it on resize.
    program.request_window_pixel_size()?;

    let result = run(&mut program, caps);
    program.finish()?;
    result
}

fn run(program: &mut Program<Stdin, Stdout>, mut caps: Capabilities) -> std::io::Result<()> {
    let quit: [Key; 3] = ["q", "esc", "ctrl+c"].map(|s| s.parse().unwrap());
    let space: Key = "space".parse().unwrap();
    let mut state = State {
        pointer: None,
        show_box: false,
        window_pixels: None,
    };
    render(program, &caps, &state);

    loop {
        let ev = program.read_event()?;
        caps.record(&ev);
        if matches!(ev, Event::PrimaryDeviceAttributes(_)) {
            program.apply_defaults(&caps)?;
        }
        match ev {
            Event::KeyPress(ref k) if quit.contains(k) => break,
            Event::KeyPress(ref k) if !k.repeat && *k == space => state.show_box = !state.show_box,
            Event::MouseMove(m) => state.pointer = Some(m),
            // The first click switches from the hint bar to the inspector.
            Event::MouseClick(m) => {
                state.pointer = Some(m);
                state.show_box = true;
            }
            Event::WindowPixelSize(size) => {
                state.window_pixels = Some(size.into());
            }
            Event::Resize(size) => {
                program.autoresize()?;
                state.window_pixels = if size.xpixel > 0 && size.ypixel > 0 {
                    Some((size.xpixel, size.ypixel))
                } else {
                    program.request_window_pixel_size()?;
                    None
                };
            }
            _ => continue,
        }
        render(program, &caps, &state);
    }
    Ok(())
}

fn render(program: &mut Program<Stdin, Stdout>, caps: &Capabilities, state: &State) {
    let w = program.screen().width();
    let h = program.screen().height();
    if w == 0 || h == 0 {
        return;
    }

    draw_gradient(program.screen_mut(), w, h);

    // The panel and the hint bar are mutually exclusive: when the panel is up,
    // it stands in for the hint.
    let mut panel_shown = false;
    if state.show_box
        && let Some((cx, cy, sub)) = resolve(program, caps, state)
        && cx < w
        && cy < h
        && let Some((bx, by)) = place_box(cx, cy, w, h)
    {
        let color = color_at(sub.min(w * 2 - 1), cy, w, h);
        draw_info_box(program.screen_mut(), bx, by, color);
        panel_shown = true;
    }
    if !panel_shown {
        // While the inspector is off, the hint bar reports the live pointer
        // cell (resolved from pixels when available, raw otherwise).
        let coords = state.pointer.map(|m| {
            resolve(program, caps, state)
                .map(|(cx, cy, _)| (cx, cy))
                .unwrap_or((m.x, m.y))
        });
        let where_ = match coords {
            Some((x, y)) => format!("({x}, {y})"),
            None => "(–, –)".to_string(),
        };
        let label = Style::default()
            .bold()
            .fg(Color::Black)
            .bg(Color::BrightWhite);
        program.screen_mut().set_str(
            (2, 1),
            &format!(" gradient {where_} — click: inspect · space: toggle · q: quit "),
            label,
        );
    }

    let _ = program.screen_mut().render();
}

/// Paint the half-block color field. Each cell is a left-half block `▌`: its
/// foreground is the left sub-pixel and its background the right one, so a grid
/// of `w` cells spans `2 * w` color columns. Hue sweeps across the (doubled)
/// columns; lightness sweeps down the rows.
fn draw_gradient(screen: &mut Screen<Stdout>, w: u16, h: u16) {
    for y in 0..h {
        for x in 0..w {
            let left = color_at(x * 2, y, w, h);
            let right = color_at(x * 2 + 1, y, w, h);
            let cell = Cell::new("▌", 1).with_style(Style::default().fg(left).bg(right));
            screen.set_cell((x, y), &cell);
        }
    }
}

/// Color of sub-pixel column `sub` on row `y`, given the cell grid size.
fn color_at(sub: u16, y: u16, w: u16, h: u16) -> Color {
    let cols = u32::from(w) * 2;
    let hue = f32::from(sub) / cols.max(1) as f32 * 360.0;
    let light = 0.65 - (f32::from(y) / f32::from(h.max(1))) * 0.4;
    Color::hsl(hue, SATURATION, light)
}

/// Resolve the pointer to a `(cell_x, cell_y, sub_pixel_column)`.
///
/// With pixel-accurate mouse the raw event is in pixels. Scaling it across the
/// window's `2 * w` sub-pixel columns selects the left or right half of a
/// cell. Without pixel mouse the event is already a cell, so the inspector
/// falls back to the cell's left sub-pixel. Returns `None` while pixel mouse
/// is on but the window pixel size is not known yet.
fn resolve(
    program: &Program<Stdin, Stdout>,
    caps: &Capabilities,
    state: &State,
) -> Option<(u16, u16, u16)> {
    let m = state.pointer?;
    // Read the record live: the replies arrive after init, so a value cached
    // at startup would be wrong.
    if !caps.supports(Mode::MOUSE_SGR_PIXEL) {
        return Some((m.x, m.y, m.x.saturating_mul(2)));
    }
    let (pw, ph) = state.window_pixels?;
    let (w, h) = (program.screen().width(), program.screen().height());
    // Scale across the grid rather than dividing by a cell width: the window
    // pixel size can include padding, so a truncated cell width drifts.
    let cell = mouse_pixel_to_cell(m, pw, ph, w, h);
    let sub = (u32::from(m.x) * u32::from(w) * 2 / u32::from(pw.max(1))) as u16;
    Some((cell.x, cell.y, sub))
}

/// Place the panel near `(px, py)`, preferring the cursor's bottom-right and
/// flipping to the opposite side on each axis when it would fall off screen.
/// Returns `None` if the window is too small to hold the panel.
fn place_box(px: u16, py: u16, w: u16, h: u16) -> Option<(u16, u16)> {
    if w < BOX_W || h < BOX_H {
        return None;
    }
    let bx = if px + 2 + BOX_W <= w {
        px + 2
    } else if px > BOX_W {
        px - BOX_W - 1
    } else {
        w - BOX_W
    };
    let by = if py + 1 + BOX_H <= h {
        py + 1
    } else if py >= BOX_H {
        py - BOX_H
    } else {
        h - BOX_H
    };
    Some((bx, by))
}

/// Draw the floating color-info panel at `(bx, by)` for `color`.
fn draw_info_box(screen: &mut Screen<Stdout>, bx: u16, by: u16, color: Color) {
    let (r, g, b) = color.to_rgb();
    let (hue, sat, light) = color.to_hsl();

    let bg = Color::Rgb(24, 24, 32);
    let panel = Style::default().fg(Color::BrightWhite).bg(bg);
    let border = Style::default().fg(Color::BrightBlack).bg(bg);
    let dim = Style::default().fg(Color::BrightBlack).bg(bg);

    let span = usize::from(BOX_W - 2);
    screen.set_str((bx, by), &format!("╭{}╮", "─".repeat(span)), border);
    screen.set_str(
        (bx, by + BOX_H - 1),
        &format!("╰{}╯", "─".repeat(span)),
        border,
    );
    for row in 1..BOX_H - 1 {
        screen.set_str((bx, by + row), "│", border);
        screen.set_str((bx + 1, by + row), &" ".repeat(span), panel);
        screen.set_str((bx + BOX_W - 1, by + row), "│", border);
    }

    let cx = bx + 2;
    // Solid color swatch from the background color.
    screen.set_str((cx, by + 1), "    ", Style::default().bg(color));
    screen.set_str((cx + 5, by + 1), &color.to_hex(), panel);
    screen.set_str((cx, by + 2), &format!("rgb {r:>3} {g:>3} {b:>3}"), dim);
    screen.set_str(
        (cx, by + 3),
        &format!(
            "hsl {:>3.0}° {:>3.0}% {:>3.0}%",
            hue,
            sat * 100.0,
            light * 100.0
        ),
        dim,
    );
}
