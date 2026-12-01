//! Keep icons in a `GlyphMap`, register them, and draw them as cells.
//!
//! Run with `cargo run -p examples --example glyph_map`.
//! The map assigns codepoints in the registration block. When the terminal
//! lists `vg`, the example registers every icon and draws the confirmed
//! codepoints with `Screen::set_str`. Other icons use a fallback character.
//! Press any key to quit.
//! Use `--dump` to inspect the constructed payloads without a terminal.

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
use uncurses_glyph::vg::{Glyph, Layer, Paint, Solid, Spread, Stop};

type StdProgram = Program<Stdin, Stdout>;

const ICONS: [(&str, char); 2] = [("check", '✓'), ("sunset", '●')];

fn main() -> io::Result<()> {
    let icons = icons().map_err(io::Error::other)?;
    if std::env::args().any(|arg| arg == "--dump") {
        for ((name, _), icon) in ICONS.iter().zip(&icons) {
            if let GlyphPayload::Vg { layers, .. } = icon.as_payload() {
                println!("{name}: {layers}");
            }
        }
        return Ok(());
    }
    let mut program = Program::stdio()?;
    let result = run(&mut program, &icons);
    let finish = program.finish();
    result.and(finish)
}

fn icons() -> Result<[Glyph; 2], uncurses_glyph::vg::Error> {
    let view_box = [0.0, 0.0, 24.0, 24.0];
    let stops = [
        Stop {
            offset: 0.0,
            color: Solid::Rgba([255, 195, 113, 255]),
        },
        Stop {
            offset: 1.0,
            color: Solid::Rgba([255, 95, 109, 255]),
        },
    ];
    Ok([
        Glyph::new(
            view_box,
            &[Layer::stroke(
                "M5 12.5L10 17.5L19 6.5",
                2.5,
                Paint::Solid(Solid::Foreground(1.0)),
            )],
        )?,
        Glyph::new(
            view_box,
            &[Layer::fill(
                "M12 2A10 10 0 1 1 11.99 2Z",
                Paint::Linear {
                    points: [0.0, 2.0, 0.0, 22.0],
                    spread: Spread::Pad,
                    transform: None,
                    stops: &stops,
                },
            )],
        )?,
    ])
}

fn run(program: &mut StdProgram, icons: &[Glyph; 2]) -> io::Result<()> {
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
    for icon in icons {
        codepoints.push(glyphs.insert(icon.as_payload()).map_err(io::Error::other)?);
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
    for (row, ((name, fallback), codepoint)) in ICONS.iter().zip(&codepoints).enumerate() {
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
