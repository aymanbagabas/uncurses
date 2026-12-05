//! Show one image as text symbols and with automatic protocol selection.
//!
//! Both outputs are ordinary cells. Symbols approximate the pixels with glyphs
//! and colors, so they work in any terminal. Kitty placeholders show the real
//! pixels in terminals that support the Kitty graphics protocol. A `Protocol`
//! from the probed capabilities selects the type for each image. Each image
//! sends its pixels on its first draw, and deletes them when the application
//! clears it.
//!
//! ```sh
//! cargo run -p examples --example images -- [image]
//! ```
//!
//! Pass a PNG or JPEG with an embedded ICC profile to show its sRGB colors.
//!
//! Space moves the selected image, `r` removes or restores it, `s` changes
//! the symbol set, and `q` quits. `--dump` writes the placeholder frames as
//! hexadecimal records for `examples/tests/images_placeholders_native.py`.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use uncurses::{
    buffer::{Surface, SurfaceMut},
    color::Profile,
    event::Event,
    layout::Size,
    program::{Probe, Program},
    screen::{Optimizations, Screen},
    style::Style,
    terminal::{Stdin, Stdout},
    text::TextSurface,
};
use uncurses_images::{
    AnyImage, Capabilities, DynamicImage, Image, ImageOptions, PlaceholderImage, Protocol,
    SymbolImage, SymbolSet,
};

type StdProgram = Program<Stdin, Stdout>;

const IMAGE_ID: u32 = 1;
const SYMBOLS_ID: u32 = 2;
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
        Some(path) => uncurses_images::open(path)?,
        None => gradient()?,
    };
    if dump {
        return dump_placeholders(&source);
    }
    let mut program = Program::stdio()?;
    let result = run(&mut program, &source);
    let finish = program.finish();
    result.and(finish)
}

fn gradient() -> io::Result<DynamicImage> {
    let mut image = DynamicImage::new_rgb8(16, 16);
    if let Some(pixels) = image.as_mut_rgb8() {
        for (x, y, pixel) in pixels.enumerate_pixels_mut() {
            pixel.0 = [x as u8 * 16, y as u8 * 16, 128];
        }
    }
    Ok(image)
}

/// A prepared image and the inputs that built it.
struct Prepared<I> {
    image: I,
    protocol: Protocol,
    symbols: usize,
}

impl<I> Prepared<I> {
    fn matches(&self, protocol: &Protocol, symbols: usize) -> bool {
        self.protocol == *protocol && self.symbols == symbols
    }
}

struct State {
    reference: Option<Prepared<SymbolImage>>,
    prepared: Option<Prepared<AnyImage>>,
    shown: bool,
    moved: bool,
    symbols: usize,
}

fn run(program: &mut StdProgram, source: &DynamicImage) -> io::Result<()> {
    program.init()?;
    program.enter_alt_screen()?;
    let core_probe = Probe::new(program.env());
    let images_probe = uncurses_images::Probe::new(program.env(), program.get_window_size()?);
    let screen = program.screen_mut();
    let mut core = core_probe.query_capabilities(screen, false)?;
    let mut image_caps = images_probe.query_capabilities(screen, true)?;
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
                image_caps.record(&event);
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
        reference: None,
        prepared: None,
        shown: true,
        moved: false,
        symbols: 0,
    };
    let result = (|| {
        paint(program.screen_mut(), source, &image_caps, &mut state)?;
        loop {
            let event = program.read_event()?;
            image_caps.record(&event);
            match event {
                Event::KeyPress(key) if key.matches_any(["q", "esc", "ctrl+c"]) => {
                    return Ok(());
                }
                Event::KeyPress(key) if key.matches("space") => state.moved = !state.moved,
                Event::KeyPress(key) if key.matches("r") => state.shown = !state.shown,
                Event::KeyPress(key) if key.matches("s") => {
                    state.symbols = (state.symbols + 1) % SYMBOL_SETS.len();
                }
                Event::Resize(_) => {
                    program.autoresize()?;
                    program.request_cell_pixel_size()?;
                }
                _ => {}
            }
            paint(program.screen_mut(), source, &image_caps, &mut state)?;
        }
    })();
    // Delete the uploaded pixels after an error too.
    let screen = program.screen_mut();
    screen.clear();
    let cleanup = remove(screen, &mut state).and_then(|()| screen.render());
    result.and(cleanup)
}

fn remove<W: Write>(screen: &mut Screen<W>, state: &mut State) -> io::Result<()> {
    match state.prepared.take() {
        Some(mut prepared) => prepared.image.clear(screen),
        None => Ok(()),
    }
}

fn paint<W: Write>(
    screen: &mut Screen<W>,
    source: &DynamicImage,
    caps: &Capabilities,
    state: &mut State,
) -> io::Result<()> {
    screen.clear();
    let (name, symbols) = &SYMBOL_SETS[state.symbols];
    screen.set_str(
        (0, 0),
        "Space: move. R: remove/restore. S: symbols. Q: quit.",
        Style::EMPTY,
    );
    let protocol = Protocol::from_screen(caps, screen);
    let size = screen.size();
    if size.width < 54 || size.height < 14 {
        remove(screen, state)?;
        screen.set_str((0, 1), "Resize to at least 54x14.", Style::EMPTY);
        return screen.render();
    }
    screen.set_str((2, 2), &format!("Symbols ({name})"), Style::EMPTY);
    let cell_pixels = caps.cell_pixels();
    let options = ImageOptions {
        cell_pixels: (cell_pixels.width, cell_pixels.height),
        symbols: symbols.clone(),
        ..ImageOptions::default()
    };
    if !state
        .reference
        .as_ref()
        .is_some_and(|reference| reference.matches(&protocol, state.symbols))
    {
        state.reference = Some(Prepared {
            image: SymbolImage::new(SYMBOLS_ID, source, BLOCK, &options, screen)?,
            protocol: protocol.clone(),
            symbols: state.symbols,
        });
    }
    if let Some(reference) = &mut state.reference {
        reference.image.draw(screen, (2, 3))?;
    }

    let x = 28;
    let y = if state.moved { 5 } else { 3 };
    if !state.shown {
        remove(screen, state)?;
        screen.set_str((x, 2), "Automatic: removed", Style::EMPTY);
        return screen.render();
    }
    let current = state
        .prepared
        .as_ref()
        .is_some_and(|prepared| prepared.matches(&protocol, state.symbols));
    if !current {
        remove(screen, state)?;
        let image = protocol.image(IMAGE_ID, source, BLOCK, &options)?;
        state.prepared = Some(Prepared {
            image,
            protocol: protocol.clone(),
            symbols: state.symbols,
        });
    }
    if let Some(prepared) = &mut state.prepared {
        let label = match prepared.image {
            AnyImage::KittyPlaceholders(_) => "Automatic: Kitty",
            _ => "Automatic: symbols",
        };
        screen.set_str((x, 2), label, Style::EMPTY);
        prepared.image.draw(screen, (x, y + 1))?;
    }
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
        symbols: SymbolSet::UPPER_LOWER,
        ..ImageOptions::default()
    };
    let cell_pixels = Size::new(8, 16);
    let mut first = PlaceholderImage::new(1, source, Size::new(12, 4), cell_pixels, &options)?;
    let mut second = PlaceholderImage::new(2, source, Size::new(4, 2), cell_pixels, &options)?;

    first.draw(&mut screen, (2, 3))?;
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
    second.draw(&mut screen, (8, 4))?;
    screen.render()?;
    record(&mut screen, "second image");
    second.clear(&mut screen)?;
    screen.render()?;
    record(&mut screen, "second removed");
    first.draw(&mut screen, (2, 3))?;
    screen.render()?;
    record(&mut screen, "restored");

    // A copied cell keeps its complete coordinates.
    let copied = screen.cell((7, 4).into()).unwrap().clone();
    screen.set_cell((2, 4), &copied);
    screen.render()?;
    record(&mut screen, "source offset");
    first.draw(&mut screen, (2, 3))?;
    screen.render()?;
    record(&mut screen, "offset restored");
    // A move blanks the old cells.
    first.draw(&mut screen, (2, 5))?;
    screen.render()?;
    record(&mut screen, "vertical");
    first.draw(&mut screen, (28, 8))?;
    screen.render()?;
    record(&mut screen, "bottom right");

    // A new terminal state needs a clear and a new draw.
    screen.resize((40, 10));
    screen.clear();
    screen.invalidate();
    first.clear(&mut screen)?;
    first.draw(&mut screen, (26, 5))?;
    screen.render()?;
    record(&mut screen, "resized");

    screen.set_color_profile(Profile::Ansi256);
    first.clear(&mut screen)?;
    SymbolImage::new(3, source, Size::new(12, 4), &options, &screen)?.draw(&mut screen, (26, 5))?;
    screen.render()?;
    record(&mut screen, "symbols");
    screen.set_color_profile(Profile::TrueColor);
    first.draw(&mut screen, (26, 5))?;
    screen.render()?;
    record(&mut screen, "placeholders restored");
    first.clear(&mut screen)?;
    screen.render()?;
    record(&mut screen, "removed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(screen: &Screen<Vec<u8>>) -> String {
        (28..46)
            .map(|x| screen.cell((x, 2).into()).unwrap().content())
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    fn assert_symbol_copy(screen: &Screen<Vec<u8>>) {
        for y in 0..BLOCK.height {
            for x in 0..BLOCK.width {
                assert_eq!(
                    screen.cell((28 + x, 4 + y).into()),
                    screen.cell((2 + x, 3 + y).into())
                );
            }
        }
    }

    #[test]
    fn automatic_output_follows_capabilities_and_cleans_up() -> io::Result<()> {
        let source = gradient()?;
        let mut caps = Capabilities::default();
        let mut screen = Screen::new(Vec::new(), (54, 14));
        screen.set_color_profile(Profile::TrueColor);
        let mut state = State {
            reference: None,
            prepared: None,
            shown: true,
            moved: false,
            symbols: 0,
        };

        paint(&mut screen, &source, &caps, &mut state)?;
        assert_eq!(label(&screen), "Automatic: symbols");
        assert_symbol_copy(&screen);

        caps.record(&Event::KittyGraphics {
            options: vec![("i".into(), "31".into())],
            payload: b"OK".to_vec(),
        });
        screen.writer_mut().clear();
        paint(&mut screen, &source, &caps, &mut state)?;
        assert_eq!(label(&screen), "Automatic: Kitty");
        assert!(
            String::from_utf8_lossy(screen.writer()).contains("\x1b_Ga=t,"),
            "the selected image must upload its pixels"
        );
        assert!(
            screen
                .cell((28, 4).into())
                .unwrap()
                .content()
                .starts_with('\u{10eeee}')
        );

        screen.set_color_profile(Profile::Ansi256);
        screen.writer_mut().clear();
        paint(&mut screen, &source, &caps, &mut state)?;
        assert_eq!(label(&screen), "Automatic: symbols");
        assert_symbol_copy(&screen);
        assert!(
            String::from_utf8_lossy(screen.writer()).contains("\x1b_Ga=d,d=I,i=1,"),
            "the old Kitty pixels must be deleted"
        );
        Ok(())
    }

    #[test]
    fn moves_removals_and_symbol_sets_keep_kitty_resources_in_step() -> io::Result<()> {
        let source = gradient()?;
        let mut caps = Capabilities::default();
        caps.record(&Event::KittyGraphics {
            options: vec![("i".into(), "31".into())],
            payload: b"OK".to_vec(),
        });
        let mut screen = Screen::new(Vec::new(), (54, 16));
        screen.set_color_profile(Profile::TrueColor);
        let mut state = State {
            reference: None,
            prepared: None,
            shown: true,
            moved: false,
            symbols: 0,
        };
        let mut paint = |screen: &mut Screen<Vec<u8>>, state: &mut State| {
            paint(screen, &source, &caps, state)?;
            let output = String::from_utf8_lossy(screen.writer()).into_owned();
            screen.writer_mut().clear();
            io::Result::Ok((
                output.matches("\x1b_Ga=t,").count(),
                output.matches("\x1b_Ga=d,d=I,").count(),
            ))
        };
        let row = |screen: &Screen<Vec<u8>>, x: u16, y: u16| {
            (x..x + BLOCK.width)
                .map(|x| screen.cell((x, y).into()).unwrap().content())
                .collect::<String>()
        };
        let blank = |text: String| text.trim().is_empty();

        assert_eq!(paint(&mut screen, &mut state)?, (1, 0));
        let half_blocks = row(&screen, 2, 3);

        state.moved = true;
        assert_eq!(paint(&mut screen, &mut state)?, (0, 0));
        assert!(blank(row(&screen, 28, 4)) && blank(row(&screen, 28, 5)));
        assert!(!blank(row(&screen, 28, 6)));

        state.shown = false;
        assert_eq!(paint(&mut screen, &mut state)?, (0, 1));
        assert!((4..14).all(|y| blank(row(&screen, 28, y))));
        state.shown = true;
        assert_eq!(paint(&mut screen, &mut state)?, (1, 0));
        assert!(!blank(row(&screen, 28, 6)));

        // A new symbol set rebuilds the reference and the selected image.
        state.symbols = 3;
        assert_eq!(paint(&mut screen, &mut state)?, (1, 1));
        assert!(row(&screen, 2, 3).is_ascii());
        assert_ne!(row(&screen, 2, 3), half_blocks);
        assert_eq!(paint(&mut screen, &mut state)?, (0, 0));
        Ok(())
    }
}
