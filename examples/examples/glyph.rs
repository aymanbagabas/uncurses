//! Register vector icons with the Glyph Protocol and print them.
//!
//! Run with `cargo run -p examples --example glyph`.
//! The example detects support with a `Probe`, registers two `vg` icons in
//! the registration block, and prints them after their replies arrive.
//! Terminals without support get fallback characters and a preview of the
//! registration bytes.
//!
//! Convert a query target to text without a terminal:
//! `cargo run -p examples --example glyph -- --query-text`.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use uncurses::ansi::glyph::{GLYPH_BLOCK, GlyphPayload, GlyphRegistration, write_glyph_register};
use uncurses::event::{Event, GlyphQueryTarget, GlyphReply};
use uncurses::program::{Probe, Program};
use uncurses::terminal::{Stdin, Stdout};

type StdProgram = Program<Stdin, Stdout>;

struct Icon {
    name: &'static str,
    codepoint: char,
    fallback: char,
    layers: &'static str,
}

const ICONS: [Icon; 2] = [
    Icon {
        name: "check",
        codepoint: *GLYPH_BLOCK.start(),
        fallback: '✓',
        layers: "stroke=2.5,fg:M5 12.5L10 17.5L19 6.5",
    },
    Icon {
        name: "sunset",
        codepoint: '\u{100001}',
        fallback: '●',
        layers: "fill=nonzero,lin(0 2 0 22 / 0 #ffc371 / 1 #ff5f6d):\
                 M12 2A10 10 0 1 1 11.99 2Z",
    },
];

fn registration(icon: &Icon) -> GlyphRegistration<'static> {
    GlyphRegistration::new(
        icon.codepoint,
        GlyphPayload::Vg {
            view_box: [0.0, 0.0, 24.0, 24.0],
            layers: icon.layers,
        },
    )
}

enum Outcome {
    Unsupported,
    NoVg(Vec<String>),
    Registered(Vec<(char, u8, Option<String>)>),
}

fn main() -> io::Result<()> {
    if std::env::args().any(|arg| arg == "--query-text") {
        let target =
            GlyphQueryTarget::Grapheme(vec!['\u{1f3f3}', '\u{fe0f}', '\u{200d}', '\u{1f308}']);
        let text = target.to_string();
        println!("Query target: {text}");
        return Ok(());
    }

    let mut program = Program::stdio()?;
    let result = run(&mut program);
    let finish = program.finish();
    let outcome = result?;
    finish?;

    let mut out = io::stdout().lock();
    match outcome {
        Outcome::Registered(replies) => {
            for icon in &ICONS {
                match replies.iter().find(|(cp, ..)| *cp == icon.codepoint) {
                    Some((_, 0, _)) => writeln!(
                        out,
                        "{} U+{:X}: {}",
                        icon.name,
                        u32::from(icon.codepoint),
                        icon.codepoint
                    )?,
                    Some((_, status, reason)) => writeln!(
                        out,
                        "{} rejected (status {status}, {}): {}",
                        icon.name,
                        reason.as_deref().unwrap_or("no reason"),
                        icon.fallback
                    )?,
                    None => writeln!(out, "{} got no reply: {}", icon.name, icon.fallback)?,
                }
            }
        }
        other => {
            match other {
                Outcome::NoVg(formats) => writeln!(
                    out,
                    "Glyph Protocol supported without vg (formats: {}).",
                    formats.join(", ")
                )?,
                _ => writeln!(out, "Glyph Protocol not supported.")?,
            }
            let fallbacks: Vec<String> = ICONS.iter().map(|i| i.fallback.to_string()).collect();
            writeln!(out, "Fallback icons: {}", fallbacks.join(" "))?;
            let mut preview = Vec::new();
            write_glyph_register(&mut preview, &registration(&ICONS[0]))?;
            writeln!(out, "Registration preview: {}", preview.escape_ascii())?;
        }
    }
    out.flush()
}

fn run(program: &mut StdProgram) -> io::Result<Outcome> {
    program.init()?;
    let probe = Probe {
        glyph_protocol: true,
        ..Probe::default()
    };
    let mut caps = probe.query_capabilities(program, &[])?;
    read_until(program, |event| caps.record(event))?;
    let Some(support) = caps.glyph_protocol() else {
        return Ok(Outcome::Unsupported);
    };
    if !support.formats.iter().any(|format| format == "vg") {
        return Ok(Outcome::NoVg(support.formats.clone()));
    }

    for icon in &ICONS {
        write_glyph_register(program.screen_mut(), &registration(icon))?;
    }
    program.screen_mut().flush()?;
    let mut replies = Vec::new();
    read_until(program, |event| {
        if let Event::Glyph(GlyphReply::Register {
            codepoint,
            status,
            reason,
        }) = event
        {
            replies.push((*codepoint, *status, reason.clone()));
        }
        replies.len() == ICONS.len()
    })?;
    Ok(Outcome::Registered(replies))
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
