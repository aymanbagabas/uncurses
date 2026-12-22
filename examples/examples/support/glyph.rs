//! Shared terminal display for the glyph examples.

use std::collections::BTreeSet;
use std::io::{self, Write};
use std::time::{Duration, Instant};

use uncurses::ansi::glyph::GlyphPayload;
use uncurses::event::{Event, GlyphReply};
use uncurses::probe::{Probe as _, Record, Terminator};
use uncurses::program::{Probe as CoreProbe, Program};
use uncurses::style::Style;
use uncurses::terminal::{Stdin, Stdout};
use uncurses::text::TextSurface;
use uncurses_glyph::vg::Glyph;
use uncurses_glyph::{GlyphMap, Probe};

type StdProgram = Program<Stdin, Stdout>;

pub fn show(names: &[(&str, char)], icons: &[Glyph]) -> io::Result<()> {
    if std::env::args().any(|arg| arg == "--dump") {
        for ((name, _), icon) in names.iter().zip(icons) {
            if let GlyphPayload::Vg { layers, .. } = icon.as_payload() {
                println!("{name}: {layers}");
            }
        }
        return Ok(());
    }
    let mut program = Program::stdio()?;
    let result = run(&mut program, names, icons);
    let finish = program.finish();
    result.and(finish)
}

fn run(program: &mut StdProgram, names: &[(&str, char)], icons: &[Glyph]) -> io::Result<()> {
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

    let mut glyphs = GlyphMap::new();
    let mut codepoints = Vec::new();
    for icon in icons {
        codepoints.push(glyphs.insert(icon.as_payload()).map_err(io::Error::other)?);
    }

    let vg = caps
        .support()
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
    for (row, ((name, fallback), codepoint)) in names.iter().zip(&codepoints).enumerate() {
        let line = if registered.contains(codepoint) {
            format!("{codepoint} {name} (U+{:X})", u32::from(*codepoint))
        } else {
            format!("{fallback} {name} (fallback)")
        };
        screen.set_str((0, row as u16), &line, Style::new());
    }
    screen.set_str(
        (0, icons.len() as u16 + 1),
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
        if let Some(event) = program.try_read_event()?
            && done(&event)
        {
            return Ok(());
        }
    }
    Ok(())
}
