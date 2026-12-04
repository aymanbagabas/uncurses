//! Select an image protocol automatically and keep the terminal clean.
//!
//! `Images` reads the terminal support and draws each image with the best
//! protocol: Kitty placeholders, native Kitty graphics, iTerm2, Sixel, or
//! text symbols. Native protocols become regions that the renderer draws,
//! moves, and clears with the other cells.
//!
//! ```sh
//! cargo run -p examples --example images_auto -- [image]
//! ```
//!
//! Space moves, removes, and restores the image. `d` shows a dialog over it.
//! On Unix, `Ctrl-Z` suspends the program, and the image comes back on
//! resume. `q` quits. `--dump` writes the frames of each protocol as
//! hexadecimal records for `examples/tests/images_auto_native.py`.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use uncurses::{
    buffer::SurfaceMut,
    cell::Cell,
    color::{Color, Profile},
    event::Event,
    layout::{Rect, Size},
    program::{Probe, Program},
    screen::Screen,
    style::Style,
    terminal::{Stdin, Stdout},
    text::TextSurface,
};
use uncurses_images::{Image, ImageCapabilities, ImageOptions, ImageProtocol, Images};

type StdProgram = Program<Stdin, Stdout>;

const IMAGE_ID: u32 = 1;

fn main() -> io::Result<()> {
    let mut dump = false;
    let mut path = None;
    for argument in std::env::args().skip(1) {
        if argument == "--dump" {
            dump = true;
        } else if path.is_none() && !argument.starts_with('-') {
            path = Some(argument);
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "usage: images_auto [--dump] [image]",
            ));
        }
    }
    let source = match path {
        Some(path) => Image::open(path)?,
        None => Image::from_rgb(
            16,
            16,
            (0..16)
                .flat_map(|y| (0..16).flat_map(move |x| [x * 16, y * 16, 128]))
                .collect(),
        )?,
    };
    if dump {
        return dump_frames(&source);
    }
    let mut program = Program::stdio()?;
    let result = run(&mut program, &source);
    let finish = program.finish();
    result.and(finish)
}

/// What the frame shows.
#[derive(Clone, Copy, Default)]
struct State {
    step: usize,
    dialog: bool,
}

fn run(program: &mut StdProgram, source: &Image) -> io::Result<()> {
    program.init()?;
    program.enter_alt_screen()?;
    let core_probe = Probe::new(program.env());
    let images_probe = uncurses_images::Probe::new(program.env());
    let screen = program.screen_mut();
    let mut core = core_probe.query_capabilities(screen, false)?;
    let mut caps = images_probe.query_capabilities(screen, true)?;
    screen.flush()?;
    let mut input = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(300);
    let result = (|| {
        'wait: while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            if !program.poll_event(Some(remaining))? {
                break;
            }
            while let Some(event) = program.try_read_event()? {
                core.record(&event);
                caps.record(&event);
                match event {
                    Event::PrimaryDeviceAttributes(_) => break 'wait,
                    Event::KittyGraphics { .. } | Event::CellPixelSize(_) => {}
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

    let estimated = program.get_window_size()?.estimated_cell_pixel_size();
    let capabilities = |caps: &uncurses_images::Capabilities| {
        let mut capabilities = ImageCapabilities::from_capabilities(caps);
        capabilities.cell_pixels = capabilities.cell_pixels.or(estimated);
        capabilities
    };
    let mut images = Images::from_capabilities(&caps);
    images.capabilities = capabilities(&caps);
    let mut state = State::default();
    #[cfg(unix)]
    let suspend: uncurses::event::Key = "ctrl+z".parse().unwrap();
    paint(program.screen_mut(), &mut images, source, state)?;
    loop {
        let event = program.read_event()?;
        caps.record(&event);
        match event {
            Event::KeyPress(key) if key.matches_any(["q", "esc", "ctrl+c"]) => break,
            Event::KeyPress(key) if key.matches("space") => state.step = (state.step + 1) % 3,
            Event::KeyPress(key) if key.matches("d") => state.dialog = !state.dialog,
            #[cfg(unix)]
            Event::KeyPress(key) if key == suspend => {
                program.suspend()?;
                program.resume()?;
                // The terminal may have lost the pixels while suspended.
                images.upload_all(program.screen_mut())?;
            }
            Event::Resize(_) => {
                program.autoresize()?;
                program.request_cell_pixel_size()?;
            }
            _ => {}
        }
        // A late reply, such as a Kitty reply through tmux, can change the
        // support at any event.
        images.capabilities = capabilities(&caps);
        paint(program.screen_mut(), &mut images, source, state)?;
    }
    let screen = program.screen_mut();
    screen.clear();
    images.remove(screen, IMAGE_ID)?;
    images.render(screen)
}

fn paint<W: Write>(
    screen: &mut Screen<W>,
    images: &mut Images,
    source: &Image,
    state: State,
) -> io::Result<()> {
    screen.clear();
    screen.set_str(
        (0, 0),
        "Space: move/remove. D: dialog. Ctrl-Z: suspend. Q: quit.",
        Style::EMPTY,
    );
    let size = screen.size();
    if size.width < 32 || size.height < 9 {
        images.remove(screen, IMAGE_ID)?;
        screen.set_str((0, 1), "Resize to at least 32x9.", Style::EMPTY);
    } else if state.step == 2 {
        images.remove(screen, IMAGE_ID)?;
        screen.set_str((0, 1), "Removed", Style::EMPTY);
    } else {
        let x = if state.step == 0 { 2 } else { 18 };
        let area = Rect::new(x, 3, 12, 4);
        let protocol = images.draw(screen, IMAGE_ID, area, source, &ImageOptions::default())?;
        screen.set_str((0, 1), &format!("{protocol:?}"), Style::EMPTY);
        if state.dialog {
            // Text with a background color hides a native Kitty image.
            let style = Style::new().fg(Color::White).bg(Color::Black);
            let dialog = Rect::new(x + 2, 4, 8, 2);
            screen.fill_rect(dialog, &Cell::BLANK.with_style(style));
            screen.set_str((x + 3, 4), "Dialog", style);
        }
    }
    images.render(screen)
}

fn record(screen: &mut Screen<Vec<u8>>, name: &str) {
    print!("{name}\t");
    for byte in screen.writer_mut().drain(..) {
        print!("{byte:02x}");
    }
    println!();
}

/// Write the frames that `images_auto_native.py` replays.
fn dump_frames(source: &Image) -> io::Result<()> {
    let mut caps = ImageCapabilities {
        kitty_placeholders: true,
        kitty: true,
        iterm2: true,
        sixel: true,
        cell_pixels: Some(Size::new(8, 16)),
    };
    for protocol in [
        ImageProtocol::KittyPlaceholders,
        ImageProtocol::Kitty,
        ImageProtocol::Iterm2,
        ImageProtocol::Sixel,
        ImageProtocol::Symbols,
    ] {
        let mut screen = Screen::new(Vec::new(), (40, 12));
        screen.set_fullscreen(true);
        screen.set_color_profile(Profile::TrueColor);
        let mut images = Images::new(caps);
        for (name, step, dialog) in [
            ("shown", 0, false),
            ("unchanged", 0, false),
            ("dialog", 0, true),
            ("moved", 1, false),
            ("redrawn", 1, false),
            ("resumed", 1, false),
            ("removed", 2, false),
        ] {
            if name == "redrawn" || name == "resumed" {
                screen.invalidate();
            }
            if name == "resumed" {
                images.upload_all(&mut screen)?;
            }
            paint(&mut screen, &mut images, source, State { step, dialog })?;
            record(&mut screen, &format!("{protocol:?} {name}"));
        }
        match protocol {
            ImageProtocol::KittyPlaceholders => caps.kitty_placeholders = false,
            ImageProtocol::Kitty => caps.kitty = false,
            ImageProtocol::Iterm2 => caps.iterm2 = false,
            ImageProtocol::Sixel => caps.sixel = false,
            ImageProtocol::Symbols => {}
        }
    }
    Ok(())
}
