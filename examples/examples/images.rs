//! Show one image as text symbols and with automatic protocol selection.
//!
//! Symbols use ordinary cells. Kitty placeholders show the pixels in
//! terminals that confirm support. The renderer manages each screen placement.
//!
//! ```sh
//! cargo run -p examples --example images -- [image]
//! ```
//!
//! Space moves the selected image, `r` removes or restores it, `s` changes
//! the symbol set, and `q` quits. `--dump` writes frames for the native replay.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use image::ImageDecoder;

use uncurses::{
    buffer::{Surface, SurfaceMut},
    color::Profile,
    event::Event,
    layout::Size,
    probe::Probe,
    program::Program,
    screen::{Optimizations, Screen},
    style::Style,
    terminal::{Stdin, Stdout},
    text::TextSurface,
};
use uncurses_images::{
    Capabilities, DynamicImage, ImageId, ImageOptions, KittyPlaceholders, Passthrough, Protocol,
    Renderer, SymbolSet,
};

type StdProgram = Program<Stdin, Stdout>;

const BLOCK: Size = Size::new(24, 8);
const SYMBOL_SETS: [(&str, SymbolSet); 4] = [
    ("upper_lower", SymbolSet::UPPER_LOWER),
    ("block", SymbolSet::BLOCK),
    ("braille", SymbolSet::BRAILLE),
    ("ascii", SymbolSet::ASCII),
];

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
                "usage: images [--dump] [image]",
            ));
        }
    }
    let source = match path {
        Some(path) => open(&path)?,
        None => gradient(),
    };
    if dump {
        return dump_placeholders(&source);
    }
    let mut program = Program::stdio()?;
    let result = run(&mut program, &source);
    let finish = program.finish();
    result.and(finish)
}

/// Decode an image file and apply its EXIF orientation.
fn open(path: &str) -> io::Result<DynamicImage> {
    let mut decoder = image::ImageReader::open(path)?
        .with_guessed_format()?
        .into_decoder()
        .map_err(io::Error::other)?;
    let orientation = decoder.orientation().map_err(io::Error::other)?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(io::Error::other)?;
    image.apply_orientation(orientation);
    Ok(image)
}

fn gradient() -> DynamicImage {
    let mut image = DynamicImage::new_rgb8(16, 16);
    if let Some(pixels) = image.as_mut_rgb8() {
        for (x, y, pixel) in pixels.enumerate_pixels_mut() {
            pixel.0 = [x as u8 * 16, y as u8 * 16, 128];
        }
    }
    image
}

struct State {
    renderer: Renderer,
    image_id: Option<ImageId>,
    shown: bool,
    moved: bool,
    symbols: usize,
}

impl State {
    fn update(&mut self, caps: &mut Capabilities, event: &Event) -> bool {
        let previous = (caps.kitty_placeholders(), caps.cell_pixels());
        caps.record(event);
        match event {
            Event::KeyPress(key) if key.matches("space") => self.moved = !self.moved,
            Event::KeyPress(key) if key.matches("r") => self.shown = !self.shown,
            Event::KeyPress(key) if key.matches("s") => {
                self.symbols = (self.symbols + 1) % SYMBOL_SETS.len();
            }
            Event::Resize(_) => {}
            _ => return previous != (caps.kitty_placeholders(), caps.cell_pixels()),
        }
        true
    }
}

fn run(program: &mut StdProgram, source: &DynamicImage) -> io::Result<()> {
    program.init()?;
    program.enter_alt_screen()?;
    let core_probe = Probe::new(program.env());
    let images_probe = uncurses_images::Probe::new(program.env(), program.get_window_size()?);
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
                    Event::KittyGraphics { .. }
                    | Event::TerminalName(_)
                    | Event::CellPixelSize(_)
                    | Event::WindowPixelSize(_)
                    | Event::WindowCellSize(_) => {}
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

    let mut state = State {
        renderer: Renderer::new(&caps),
        image_id: None,
        shown: true,
        moved: false,
        symbols: 0,
    };
    let result = (|| {
        paint(program.screen_mut(), source, &caps, &mut state)?;
        loop {
            let event = program.read_event()?;
            if matches!(&event, Event::KeyPress(key) if key.matches_any(["q", "esc", "ctrl+c"])) {
                return Ok(());
            }
            if !state.update(&mut caps, &event) {
                continue;
            }
            if matches!(event, Event::Resize(_)) {
                program.autoresize()?;
                program.request_cell_pixel_size()?;
            }
            paint(program.screen_mut(), source, &caps, &mut state)?;
        }
    })();
    let screen = program.screen_mut();
    state.renderer.delete_all(screen)?;
    screen.render()?;
    result
}

fn paint<W: Write>(
    screen: &mut Screen<W>,
    source: &DynamicImage,
    caps: &Capabilities,
    state: &mut State,
) -> io::Result<()> {
    let renderer = Renderer::new(caps);
    if renderer.protocol() != state.renderer.protocol() {
        state.renderer.delete_all(screen)?;
        state.renderer = renderer;
        state.image_id = None;
    }
    if let Some(id) = state.image_id.take() {
        state.renderer.delete(screen, id)?;
    }
    screen.clear();
    let (name, symbols) = &SYMBOL_SETS[state.symbols];
    screen.set_str(
        (0, 0),
        "Space: move. R: remove/restore. S: symbols. Q: quit.",
        Style::EMPTY,
    );
    if screen.size().width < 54 || screen.size().height < 14 {
        screen.set_str((0, 1), "Resize to at least 54x14.", Style::EMPTY);
        return screen.render();
    }
    let options = ImageOptions {
        cell_pixels: caps.cell_pixels(),
        symbols: symbols.clone(),
        ..ImageOptions::default()
    };
    let x = 2;
    if !state.shown {
        screen.set_str((x, 2), "Image removed", Style::EMPTY);
        return screen.render();
    }
    let y = if state.moved { 5 } else { 3 };
    let label = match (state.renderer.protocol(), screen.color_profile()) {
        (Protocol::KittyPlaceholders(_), Profile::TrueColor) => "Kitty placeholders",
        (Protocol::KittyPlaceholders(_) | Protocol::Symbols, _) => "Symbols",
        _ => "Other protocol",
    };
    screen.set_str((x, 2), &format!("{label} ({name})"), Style::EMPTY);
    state.image_id = Some(
        state
            .renderer
            .draw(screen, source, BLOCK, (2, y + 1), &options)?,
    );
    screen.render()
}

fn record(screen: &mut Screen<Vec<u8>>, name: &str) {
    print!("{name}\t");
    for byte in screen.writer_mut().drain(..) {
        print!("{byte:02x}");
    }
    println!();
}

/// Write the frames that `images_placeholders_native.py` replays.
fn dump_placeholders(source: &DynamicImage) -> io::Result<()> {
    let mut screen = Screen::new(Vec::new(), (40, 12));
    screen.set_fullscreen(true);
    screen.set_synchronized_output(true);
    screen.set_color_profile(Profile::TrueColor);
    screen.set_optimizations(screen.optimizations() | Optimizations::REP);
    let options = ImageOptions {
        cell_pixels: (8, 16).into(),
        symbols: SymbolSet::UPPER_LOWER,
        ..ImageOptions::default()
    };
    let mut renderer = Renderer::with_protocol(Protocol::KittyPlaceholders(
        KittyPlaceholders::new(Passthrough::None),
    ));

    let mut background = renderer.draw(&mut screen, source, (12, 4).into(), (2, 3), &options)?;
    screen.render()?;
    record(&mut screen, "shown");
    screen.render()?;
    record(&mut screen, "unchanged");

    screen.set_str((2, 4), "XX", Style::EMPTY);
    screen.render()?;
    record(&mut screen, "origin covered");
    screen.set_str((6, 5), "TOP", Style::EMPTY);
    screen.render()?;
    record(&mut screen, "middle covered");

    let foreground = renderer.draw(&mut screen, source, (4, 2).into(), (8, 4), &options)?;
    screen.render()?;
    record(&mut screen, "second image");
    renderer.delete(&mut screen, foreground)?;
    screen.render()?;
    record(&mut screen, "second removed");

    renderer.delete(&mut screen, background)?;
    background = renderer.draw(&mut screen, source, (12, 4).into(), (2, 3), &options)?;
    screen.render()?;
    record(&mut screen, "restored");

    let copied = screen.cell((7, 4).into()).unwrap().clone();
    screen.set_cell((2, 4), &copied);
    screen.render()?;
    record(&mut screen, "source offset");
    renderer.delete(&mut screen, background)?;
    background = renderer.draw(&mut screen, source, (12, 4).into(), (2, 3), &options)?;
    screen.render()?;
    record(&mut screen, "offset restored");

    renderer.delete(&mut screen, background)?;
    background = renderer.draw(&mut screen, source, (12, 4).into(), (2, 5), &options)?;
    screen.render()?;
    record(&mut screen, "vertical");
    renderer.delete(&mut screen, background)?;
    background = renderer.draw(&mut screen, source, (12, 4).into(), (28, 8), &options)?;
    screen.render()?;
    record(&mut screen, "bottom right");

    screen.resize((40, 10));
    screen.clear();
    screen.invalidate();
    renderer.delete(&mut screen, background)?;
    background = renderer.draw(&mut screen, source, (12, 4).into(), (26, 5), &options)?;
    screen.render()?;
    record(&mut screen, "resized");

    renderer.delete(&mut screen, background)?;
    let mut symbols = Renderer::with_protocol(Protocol::Symbols);
    let symbol_id = symbols.draw(&mut screen, source, (12, 4).into(), (26, 5), &options)?;
    screen.render()?;
    record(&mut screen, "symbols");
    symbols.delete(&mut screen, symbol_id)?;
    background = renderer.draw(&mut screen, source, (12, 4).into(), (26, 5), &options)?;
    screen.render()?;
    record(&mut screen, "placeholders restored");
    renderer.delete(&mut screen, background)?;
    screen.render()?;
    record(&mut screen, "removed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(screen: &Screen<Vec<u8>>) -> String {
        (2..40)
            .map(|x| screen.cell((x, 2).into()).unwrap().content())
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    #[test]
    fn symbol_renderer_draws_and_deletes_placements() -> io::Result<()> {
        let source = gradient();
        let mut screen = Screen::new(Vec::new(), (54, 14));
        screen.set_color_profile(Profile::TrueColor);
        let caps = Capabilities::default();
        let mut state = State {
            renderer: Renderer::new(&caps),
            image_id: None,
            shown: true,
            moved: false,
            symbols: 0,
        };
        paint(&mut screen, &source, &caps, &mut state)?;
        assert_eq!(label(&screen), "Symbols (upper_lower)");
        assert!(state.image_id.is_some());

        state.moved = true;
        paint(&mut screen, &source, &caps, &mut state)?;
        assert!(state.image_id.is_some());
        state.shown = false;
        paint(&mut screen, &source, &caps, &mut state)?;
        assert_eq!(label(&screen), "Image removed");
        assert!(state.image_id.is_none());
        Ok(())
    }

    #[test]
    fn late_kitty_reply_updates_the_renderer() -> io::Result<()> {
        use uncurses::event::{Key, KeyCode, KeyModifiers};
        use uncurses::terminal::{EnvList, Winsize};

        let probe = uncurses_images::Probe::new(&EnvList::default(), Winsize::default());
        let mut caps = probe.query_capabilities(&mut Vec::new(), false)?;
        let mut screen = Screen::new(Vec::new(), (54, 14));
        screen.set_color_profile(Profile::Ansi256);
        let mut state = State {
            renderer: Renderer::new(&caps),
            image_id: None,
            shown: true,
            moved: false,
            symbols: 0,
        };
        let source = gradient();
        paint(&mut screen, &source, &caps, &mut state)?;
        assert_eq!(label(&screen), "Symbols (upper_lower)");
        screen.writer_mut().clear();

        assert!(state.update(
            &mut caps,
            &Event::KittyGraphics {
                options: vec![("i".into(), "31".into()), ("U".into(), "1".into())],
                payload: b"OK".to_vec(),
            },
        ));
        paint(&mut screen, &source, &caps, &mut state)?;
        assert!(matches!(
            state.renderer.protocol(),
            Protocol::KittyPlaceholders(_)
        ));
        assert!(!String::from_utf8_lossy(screen.writer()).contains("a=t,"));
        assert_eq!(label(&screen), "Symbols (upper_lower)");

        screen.set_color_profile(Profile::TrueColor);
        paint(&mut screen, &source, &caps, &mut state)?;
        assert_eq!(label(&screen), "Kitty placeholders (upper_lower)");
        assert!(String::from_utf8_lossy(screen.writer()).contains("a=t,"));

        let unbound = Event::KeyPress(Key::new(KeyCode::Char('x'), KeyModifiers::empty()));
        assert!(!state.update(&mut caps, &unbound));
        assert!(state.update(&mut caps, &Event::CellPixelSize((10, 20).into())));

        screen.writer_mut().clear();
        assert!(state.update(
            &mut caps,
            &Event::KittyGraphics {
                options: vec![("i".into(), "31".into())],
                payload: b"OK".to_vec(),
            },
        ));
        paint(&mut screen, &source, &caps, &mut state)?;
        assert_eq!(label(&screen), "Symbols (upper_lower)");
        assert!(String::from_utf8_lossy(screen.writer()).contains("a=d,"));
        Ok(())
    }
}
