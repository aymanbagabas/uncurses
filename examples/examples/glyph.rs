//! Register vector icons with the Glyph Protocol and print them.
//!
//! Run with `cargo run -p examples --example glyph`.
//! The example detects support with a `Probe`, registers two `vg` icons in
//! the registration block, and prints them after their replies arrive.
//! Terminals without support get fallback characters and a preview of the
//! registration bytes.
//!
//! Use a compiled TrueType outline instead of `vg`:
//! `cargo run -p examples --example glyph -- --glyf`.
//! This mode uses an original, unhinted check outline and needs no font file
//! or font encoder. It works with terminals that advertise `glyf`, including
//! Rio 0.5.32.
//!
//! Convert a query target to text without a terminal:
//! `cargo run -p examples --example glyph -- --query-text`.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use uncurses::ansi::glyph::{GLYPH_BLOCK, GlyphPayload, GlyphRegistration, write_glyph_register};
use uncurses::event::{Event, GlyphQueryTarget, GlyphReply};
use uncurses::probe::{Probe as _, Record, Terminator};
use uncurses::program::{Probe as CoreProbe, Program};
use uncurses::terminal::{Stdin, Stdout};
use uncurses_glyph::Probe;

type StdProgram = Program<Stdin, Stdout>;

struct Icon {
    name: &'static str,
    codepoint: char,
    fallback: char,
    payload: GlyphPayload<'static>,
    options: &'static [(&'static str, &'static str)],
}

const ICONS: [Icon; 2] = [
    Icon {
        name: "check",
        codepoint: *GLYPH_BLOCK.start(),
        fallback: '✓',
        payload: GlyphPayload::Vg {
            view_box: [0.0, 0.0, 24.0, 24.0],
            layers: "stroke=2.5,fg:M5 12.5L10 17.5L19 6.5",
        },
        options: &[],
    },
    Icon {
        name: "sunset",
        codepoint: '\u{100001}',
        fallback: '●',
        payload: GlyphPayload::Vg {
            view_box: [0.0, 0.0, 24.0, 24.0],
            layers: "fill=nonzero,lin(0 2 0 22 / 0 #ffc371 / 1 #ff5f6d):\
                     M12 2A10 10 0 1 1 11.99 2Z",
        },
        options: &[],
    },
];

// One clockwise contour in Y-up coordinates: (100,500), (200,700),
// (400,500), (800,900), (900,800), (400,200). All six points are on-curve.
// The record has no instructions and uses signed 16-bit coordinate deltas.
const CHECK_GLYF: &[u8] = &[
    0x00, 0x01, 0x00, 0x64, 0x00, 0xc8, 0x03, 0x84, 0x03, 0x84, 0x00, 0x05, 0x00, 0x00, 0x09, 0x05,
    0x00, 0x64, 0x00, 0x64, 0x00, 0xc8, 0x01, 0x90, 0x00, 0x64, 0xfe, 0x0c, 0x01, 0xf4, 0x00, 0xc8,
    0xff, 0x38, 0x01, 0x90, 0xff, 0x9c, 0xfd, 0xa8,
];

const GLYF_ICONS: [Icon; 1] = [Icon {
    name: "check",
    codepoint: *GLYPH_BLOCK.start(),
    fallback: '✓',
    payload: GlyphPayload::Glyf(CHECK_GLYF),
    options: &[("upm", "1000"), ("aw", "1000"), ("lh", "1000")],
}];

fn registration(icon: &Icon) -> GlyphRegistration<'static> {
    let mut registration = GlyphRegistration::new(icon.codepoint, icon.payload);
    registration.options = icon.options;
    registration
}

enum Outcome {
    Unsupported,
    UnsupportedFormat(Vec<String>),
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

    let icons: &[Icon] = if std::env::args().any(|arg| arg == "--glyf") {
        &GLYF_ICONS
    } else {
        &ICONS
    };
    let format = icons[0].payload.format();
    let mut program = Program::stdio()?;
    let result = run(&mut program, icons);
    let finish = program.finish();
    let outcome = result?;
    finish?;

    let mut out = io::stdout().lock();
    match outcome {
        Outcome::Registered(replies) => {
            for icon in icons {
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
                Outcome::UnsupportedFormat(formats) => writeln!(
                    out,
                    "Glyph Protocol supported without {format} (formats: {}).",
                    formats.join(", ")
                )?,
                _ => writeln!(out, "Glyph Protocol not supported.")?,
            }
            let fallbacks: Vec<String> = icons.iter().map(|i| i.fallback.to_string()).collect();
            writeln!(out, "Fallback icons: {}", fallbacks.join(" "))?;
            let mut preview = Vec::new();
            write_glyph_register(&mut preview, &registration(&icons[0]))?;
            writeln!(out, "Registration preview: {}", preview.escape_ascii())?;
        }
    }
    out.flush()
}

fn run(program: &mut StdProgram, icons: &[Icon]) -> io::Result<Outcome> {
    program.init()?;
    let core_probe = CoreProbe::new(program.env());
    let mut probe = Probe::new(program.env());
    probe.support = true;
    let mut core_caps = core_probe.query_capabilities(program.screen_mut(), Terminator::Omit)?;
    let mut caps = probe.query_capabilities(program.screen_mut(), Terminator::PrimaryDa)?;
    program.screen_mut().flush()?;
    read_until(program, |event| {
        core_caps.record(event);
        caps.record(event);
        matches!(event, Event::PrimaryDeviceAttributes(_))
    })?;
    program.apply_defaults(&core_caps)?;
    let Some(support) = caps.support() else {
        return Ok(Outcome::Unsupported);
    };
    let format = icons[0].payload.format();
    if !support.formats.iter().any(|supported| supported == format) {
        return Ok(Outcome::UnsupportedFormat(support.formats.clone()));
    }

    for icon in icons {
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
        replies.len() == icons.len()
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
        if let Some(event) = program.try_read_event()?
            && done(&event)
        {
            return Ok(());
        }
    }
    Ok(())
}
