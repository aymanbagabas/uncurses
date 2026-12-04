//! Drag a block of Kitty sized text with the arrow keys.
//!
//! Run in Kitty with `cargo run -p examples --example sized_text_drag`.
//!
//! Controls:
//! - Arrow keys: move the block.
//! - Space: show or hide a box over the block.
//! - `q` or Esc: quit.
//!
//! The example tests text sizing support before it draws. A terminal
//! without support shows the text at normal size. While the box covers the
//! block, the area shows the box and blank cells. A `<` follows the block
//! on its top row. `--dump` writes the support query and four frames for
//! replay through a native terminal parser.

use std::io::{self, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use uncurses::ansi::text_sizing::TextSizing;
use uncurses::buffer::SurfaceMut;
use uncurses::event::{Event, KeyCode};
use uncurses::layout::{Position, Size};
use uncurses::program::{Probe, Program};
use uncurses::screen::Screen;
use uncurses::style::Style;
use uncurses::terminal::{EnvList, Stdin, Stdout};
use uncurses::text::TextSurface;
use uncurses_sizedtext::{SizedText, Support};

const TEXT: &str = "Drag";
const SIZING: TextSizing = TextSizing {
    scale: 2,
    width: 4,
    numerator: 0,
    denominator: 0,
    vertical: 0,
    horizontal: 0,
};
const TOP: u16 = 3;

/// Draw one frame with the block at `at`, or plain text without support.
fn frame<W: Write>(
    screen: &mut Screen<W>,
    block: Option<&Arc<SizedText>>,
    at: Position,
    covered: bool,
    status: &str,
) -> io::Result<()> {
    screen.clear();
    screen.set_str((0, 0), status, Style::new());
    screen.set_str(
        (0, 1),
        "Arrows move the block. Space covers it. q quits.",
        Style::new(),
    );
    let size = match block {
        Some(block) => {
            screen.place(at, block.clone());
            SIZING.size()?
        }
        None => {
            screen.set_str(at, TEXT, Style::new().bold());
            Size::new(TEXT.len() as u16, 1)
        }
    };
    screen.set_str((at.x + size.width, at.y), "<", Style::new());
    if covered {
        screen.set_str((at.x + 1, at.y + 1), "box", Style::new().reverse());
    }
    screen.render()
}

/// Write the query and each frame as a tab-separated name and hex bytes.
fn dump() -> io::Result<()> {
    let block = Arc::new(SizedText::new(1, TEXT, SIZING)?);
    let mut output = io::stdout().lock();
    let mut record = |name: &str, bytes: &[u8]| -> io::Result<()> {
        write!(output, "{name}\t")?;
        for byte in bytes {
            write!(output, "{byte:02x}")?;
        }
        writeln!(output)
    };
    let mut query = Vec::new();
    uncurses_sizedtext::Probe::new(&EnvList::new()).query_capabilities(&mut query, false)?;
    record("query", &query)?;
    let mut screen = Screen::new(Vec::new(), (80, 24));
    let status = format!("Sized text: {:?}", Support::Full);
    for (name, at, covered) in [
        ("start", Position::new(4, 5), false),
        ("moved", Position::new(20, 8), false),
        ("covered", Position::new(20, 8), true),
        ("margin", Position::new(72, 8), false),
    ] {
        frame(&mut screen, Some(&block), at, covered, &status)?;
        record(name, screen.writer())?;
        screen.writer_mut().clear();
    }
    Ok(())
}

fn detect(program: &mut Program<Stdin, Stdout>) -> io::Result<Support> {
    let core_probe = Probe::new(program.env());
    let mut sized_probe = uncurses_sizedtext::Probe::new(program.env());
    // The query needs five columns. A narrower window skips it.
    sized_probe.support = program.screen().size().width >= 5;
    let screen = program.screen_mut();
    let mut core = core_probe.query_capabilities(screen, false)?;
    let mut sized = sized_probe.query_capabilities(screen, true)?;
    if sized_probe.support {
        screen.invalidate();
        screen.invalidate_tracked_cursor();
    }
    screen.flush()?;
    let mut input = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(500);
    let result = (|| {
        'wait: while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            if !program.poll_event(Some(remaining))? {
                break;
            }
            while let Some(event) = program.try_read_event()? {
                core.record(&event);
                sized.record(&event);
                match event {
                    Event::PrimaryDeviceAttributes(_) => break 'wait,
                    // A cursor report on the first row can arrive as F3 first.
                    Event::KeyPress(key)
                        if sized_probe.support
                            && sized.support().is_none()
                            && key.code == KeyCode::F(3) => {}
                    Event::CursorPosition { .. } => {}
                    event => input.push(event),
                }
            }
        }
        program.apply_defaults(&core)
    })();
    for event in input.into_iter().rev() {
        program.unread_event(event);
    }
    result?;
    Ok(sized.support().unwrap_or(Support::Unsupported))
}

fn run(program: &mut Program<Stdin, Stdout>) -> io::Result<()> {
    program.init()?;
    program.enter_alt_screen()?;
    program.hide_cursor()?;

    let support = detect(program)?;
    let block = match support {
        Support::Full => Some(Arc::new(SizedText::new(1, TEXT, SIZING)?)),
        Support::WidthOnly | Support::Unsupported => None,
    };
    let status = format!("Sized text: {support:?}");
    let mut at = Position::new(4, TOP + 2);
    let mut covered = false;

    loop {
        let Size { width, height } = program.screen().size();
        // Keep the whole block and its marker on the screen, also after a
        // resize.
        let right = width.saturating_sub(SIZING.size()?.width + 1);
        let bottom = height.saturating_sub(SIZING.size()?.height);
        at = Position::new(at.x.min(right), at.y.min(bottom));
        frame(program.screen_mut(), block.as_ref(), at, covered, &status)?;
        match program.read_event()? {
            Event::KeyPress(key) => match key.code {
                KeyCode::Char('q') | KeyCode::Escape => return Ok(()),
                KeyCode::Space => covered = !covered,
                KeyCode::Up => at.y = at.y.saturating_sub(1).max(TOP),
                KeyCode::Down => at.y = at.y.saturating_add(1).min(bottom),
                KeyCode::Left => at.x = at.x.saturating_sub(1),
                KeyCode::Right => at.x = at.x.saturating_add(1).min(right),
                _ => {}
            },
            Event::Resize(_) => program.autoresize()?,
            _ => {}
        }
    }
}

fn main() -> io::Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("--dump") => return dump(),
        Some("--help" | "-h") => {
            println!("sized_text_drag [--dump]\nRun in Kitty. Arrows move the block.");
            return Ok(());
        }
        Some(argument) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown argument: {argument}"),
            ));
        }
        None => {}
    }
    let mut program = Program::stdio()?;
    let result = run(&mut program);
    let finish = program.finish();
    result.and(finish)
}
