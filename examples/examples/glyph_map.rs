//! Keep icons in a `GlyphMap`, register them, and draw them as cells.
//!
//! Run with `cargo run -p examples --example glyph_map`.
//! The map assigns codepoints in the registration block. When the terminal
//! lists `vg`, the example registers every icon and draws the confirmed
//! codepoints with `Screen::set_str`. Other icons use a fallback character.
//! Press any key to quit.

use std::collections::BTreeSet;
use std::io::{self, Write};
use std::time::{Duration, Instant};

use uncurses::ansi::glyph::GlyphPayload;
use uncurses::event::{Event, GlyphReply};
use uncurses::program::{Probe, Program};
use uncurses::style::Style;
use uncurses::terminal::{Stdin, Stdout};
use uncurses::text::TextSurface;
use uncurses_glyph::GlyphMap;

type StdProgram = Program<Stdin, Stdout>;

const ICONS: [(&str, char, &str); 2] = [
    ("check", '✓', "stroke=2.5,fg:M5 12.5L10 17.5L19 6.5"),
    (
        "sunset",
        '●',
        "fill=nonzero,lin(0 2 0 22 / 0 #ffc371 / 1 #ff5f6d):M12 2A10 10 0 1 1 11.99 2Z",
    ),
];

fn main() -> io::Result<()> {
    let mut program = Program::stdio()?;
    let result = run(&mut program);
    let finish = program.finish();
    result.and(finish)
}

fn run(program: &mut StdProgram) -> io::Result<()> {
    program.init()?;
    let probe = Probe {
        glyph_protocol: true,
        ..Probe::default()
    };
    let mut caps = probe.query_capabilities(program, &[])?;
    read_until(program, |event| caps.record(event))?;
    program.apply_capabilities(&probe, &caps)?;

    let mut glyphs = GlyphMap::new();
    let mut codepoints = Vec::new();
    for (_, _, layers) in ICONS {
        let payload = GlyphPayload::Vg {
            view_box: [0.0, 0.0, 24.0, 24.0],
            layers,
        };
        codepoints.push(glyphs.insert(payload).map_err(io::Error::other)?);
    }

    let vg = caps
        .glyph_protocol()
        .is_some_and(|support| support.formats.iter().any(|format| format == "vg"));
    let mut registered = BTreeSet::new();
    if vg {
        glyphs.register_all(program.screen_mut())?;
        program.screen_mut().flush()?;
        let mut replies = 0;
        read_until(program, |event| {
            if let Event::Glyph(GlyphReply::Register {
                codepoint, status, ..
            }) = event
            {
                replies += 1;
                if *status == 0 {
                    registered.insert(*codepoint);
                }
            }
            replies == glyphs.len()
        })?;
    }

    program.enter_alt_screen()?;
    let screen = program.screen_mut();
    for (row, ((name, fallback, _), codepoint)) in ICONS.iter().zip(&codepoints).enumerate() {
        let line = if registered.contains(codepoint) {
            format!("{codepoint} {name} (U+{:X})", u32::from(*codepoint))
        } else {
            format!("{fallback} {name} (fallback)")
        };
        screen.set_str((0, row as u16), &line, Style::new());
    }
    screen.set_str(
        (0, ICONS.len() as u16 + 1),
        "Press any key to quit.",
        Style::new(),
    );
    screen.render()?;

    while !matches!(program.read_event()?, Event::KeyPress(_)) {}
    Ok(())
}

/// Read events until `done` returns `true` or 300 ms pass.
fn read_until(program: &mut StdProgram, mut done: impl FnMut(&Event) -> bool) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_millis(300);
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if !program.poll_event(Some(remaining))? {
            break;
        }
        while let Some(event) = program.try_read_event()? {
            if done(&event) {
                return Ok(());
            }
        }
    }
    Ok(())
}
