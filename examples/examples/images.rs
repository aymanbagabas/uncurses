//! Show one image as text symbols and with automatic protocol selection.
//!
//! Both outputs are ordinary cells. Symbols approximate the pixels with glyphs
//! and colors, so they work in any terminal. Kitty placeholders show the real
//! pixels in terminals that support the Kitty graphics protocol. A
//! `PlaceholderImages` map uploads the pixels before the frame that shows the
//! cells, and deletes them when the application removes the image.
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
    cell::Cell,
    color::Profile,
    event::Event,
    layout::{Rect, Size},
    program::{Probe, Program},
    screen::{Optimizations, Screen},
    style::Style,
    terminal::{Stdin, Stdout},
    text::TextSurface,
};
use uncurses_images::{
    Capabilities, Image, ImageOptions, PlaceholderImage, PlaceholderImages, Protocol, SymbolSet,
};

type StdProgram = Program<Stdin, Stdout>;

const IMAGE_ID: u32 = 1;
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
        Some(path) => Image::open(path)?,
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

fn gradient() -> io::Result<Image> {
    Image::from_rgb(
        16,
        16,
        (0..16)
            .flat_map(|y| (0..16).flat_map(move |x| [x * 16, y * 16, 128]))
            .collect(),
    )
}

struct State {
    cell_pixels: Size,
    prepared: Option<PlaceholderImage>,
    shown: bool,
    moved: bool,
    symbols: usize,
}

fn run(program: &mut StdProgram, source: &Image) -> io::Result<()> {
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

    let mut images = PlaceholderImages::from_capabilities(&image_caps);
    let mut state = State {
        cell_pixels: image_caps.cell_pixels(),
        prepared: None,
        shown: true,
        moved: false,
        symbols: 0,
    };
    paint(
        program.screen_mut(),
        &mut images,
        source,
        &image_caps,
        &mut state,
    )?;
    loop {
        let event = program.read_event()?;
        image_caps.record(&event);
        match event {
            Event::KeyPress(key) if key.matches_any(["q", "esc", "ctrl+c"]) => break,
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
        let size = image_caps.cell_pixels();
        if size != state.cell_pixels {
            state.cell_pixels = size;
            state.prepared = None;
        }
        paint(
            program.screen_mut(),
            &mut images,
            source,
            &image_caps,
            &mut state,
        )?;
    }
    let screen = program.screen_mut();
    screen.clear();
    images.remove(screen, IMAGE_ID)?;
    images.render(screen)
}

fn paint<W: Write>(
    screen: &mut Screen<W>,
    images: &mut PlaceholderImages,
    source: &Image,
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
    let size = screen.size();
    if size.width < 54 || size.height < 14 {
        images.remove(screen, IMAGE_ID)?;
        screen.set_str((0, 1), "Resize to at least 54x14.", Style::EMPTY);
        return images.render(screen);
    }
    screen.set_str((2, 2), &format!("Symbols ({name})"), Style::EMPTY);
    let options = ImageOptions {
        cell_pixels: (state.cell_pixels.width, state.cell_pixels.height),
        ..ImageOptions::default()
    };
    let cells = source.symbols(BLOCK, &options, symbols.clone(), screen)?;
    cells.draw(screen, (2, 3).into());

    let x = 28;
    let y = if state.moved { 5 } else { 3 };
    if !state.shown {
        images.remove(screen, IMAGE_ID)?;
        screen.set_str((x, 2), "Automatic: removed", Style::EMPTY);
    } else if caps.protocol(screen.color_profile()) == Protocol::KittyPlaceholders {
        screen.set_str((x, 2), "Automatic: Kitty", Style::EMPTY);
        if state.prepared.is_none() || !images.contains(IMAGE_ID) {
            let image = source.kitty_placeholder(
                IMAGE_ID,
                BLOCK,
                state.cell_pixels,
                &ImageOptions::default(),
            )?;
            images.upload(screen, &image)?;
            state.prepared = Some(image);
        }
        if let Some(image) = &state.prepared {
            image.cells().draw(screen, (x, y + 1).into());
        }
    } else {
        images.remove(screen, IMAGE_ID)?;
        screen.set_str((x, 2), "Automatic: symbols", Style::EMPTY);
        cells.draw(screen, (x, y + 1).into());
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

/// Write the frames that `images_placeholders_native.py` replays.
fn dump_placeholders(source: &Image) -> io::Result<()> {
    let mut screen = Screen::new(Vec::new(), (40, 12));
    screen.set_fullscreen(true);
    screen.set_synchronized_output(true);
    screen.set_color_profile(Profile::TrueColor);
    screen.set_optimizations(screen.optimizations() | Optimizations::REP);
    let options = ImageOptions::default();
    let cell_pixels = Size::new(8, 16);
    let mut images = PlaceholderImages::new();
    let first = source.kitty_placeholder(1, Size::new(12, 4), cell_pixels, &options)?;
    let second = source.kitty_placeholder(2, Size::new(4, 2), cell_pixels, &options)?;
    let area = Rect::new(2, 3, 12, 4);

    images.upload(&mut screen, &first)?;
    first.cells().draw(&mut screen, (2, 3).into());
    images.render(&mut screen)?;
    record(&mut screen, "shown");
    images.render(&mut screen)?;
    record(&mut screen, "unchanged");

    screen.set_str((2, 4), "XX", Style::EMPTY);
    images.render(&mut screen)?;
    record(&mut screen, "origin covered");
    screen.set_str((6, 5), "TOP", Style::EMPTY);
    images.render(&mut screen)?;
    record(&mut screen, "middle covered");
    images.upload(&mut screen, &second)?;
    second.cells().draw(&mut screen, (8, 4).into());
    images.render(&mut screen)?;
    record(&mut screen, "second image");
    screen.fill_rect(Rect::new(8, 4, 4, 2), &Cell::BLANK);
    images.remove(&mut screen, 2)?;
    images.render(&mut screen)?;
    record(&mut screen, "second removed");
    first.cells().draw(&mut screen, (2, 3).into());
    images.render(&mut screen)?;
    record(&mut screen, "restored");

    // A copied cell keeps its complete coordinates.
    let copied = screen.cell((7, 4).into()).unwrap().clone();
    screen.set_cell((2, 4), &copied);
    images.render(&mut screen)?;
    record(&mut screen, "source offset");
    first.cells().draw(&mut screen, (2, 3).into());
    images.render(&mut screen)?;
    record(&mut screen, "offset restored");
    screen.fill_rect(area, &Cell::BLANK);
    first.cells().draw(&mut screen, (2, 5).into());
    images.render(&mut screen)?;
    record(&mut screen, "vertical");
    screen.fill_rect(Rect::new(2, 5, 12, 4), &Cell::BLANK);
    first.cells().draw(&mut screen, (28, 8).into());
    images.render(&mut screen)?;
    record(&mut screen, "bottom right");

    // A new terminal state needs every upload again.
    screen.resize((40, 10));
    screen.clear();
    screen.invalidate();
    images.reset_pending();
    images.upload_all(&mut screen)?;
    first.cells().draw(&mut screen, (26, 5).into());
    images.render(&mut screen)?;
    record(&mut screen, "resized");

    screen.set_color_profile(Profile::Ansi256);
    screen.fill_rect(Rect::new(26, 5, 12, 4), &Cell::BLANK);
    images.remove(&mut screen, 1)?;
    let symbols = source.symbols(Size::new(12, 4), &options, SymbolSet::UPPER_LOWER, &screen)?;
    symbols.draw(&mut screen, (26, 5).into());
    images.render(&mut screen)?;
    record(&mut screen, "symbols");
    screen.set_color_profile(Profile::TrueColor);
    images.upload(&mut screen, &first)?;
    first.cells().draw(&mut screen, (26, 5).into());
    images.render(&mut screen)?;
    record(&mut screen, "placeholders restored");
    screen.clear();
    images.remove(&mut screen, 1)?;
    images.render(&mut screen)?;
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
        let mut images = PlaceholderImages::from_capabilities(&caps);
        let mut screen = Screen::new(Vec::new(), (54, 14));
        screen.set_color_profile(Profile::TrueColor);
        let mut state = State {
            cell_pixels: caps.cell_pixels(),
            prepared: None,
            shown: true,
            moved: false,
            symbols: 0,
        };

        paint(&mut screen, &mut images, &source, &caps, &mut state)?;
        assert_eq!(label(&screen), "Automatic: symbols");
        assert_symbol_copy(&screen);

        caps.record(&Event::KittyGraphics {
            options: vec![("i".into(), "31".into())],
            payload: b"OK".to_vec(),
        });
        caps.record(&Event::KittyGraphics {
            options: vec![
                ("i".into(), "32".into()),
                ("e".into(), "T".into()),
                ("U".into(), "1".into()),
            ],
            payload: b"OK".to_vec(),
        });
        screen.writer_mut().clear();
        paint(&mut screen, &mut images, &source, &caps, &mut state)?;
        assert_eq!(label(&screen), "Automatic: Kitty");
        assert!(images.contains(IMAGE_ID));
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
        paint(&mut screen, &mut images, &source, &caps, &mut state)?;
        assert_eq!(label(&screen), "Automatic: symbols");
        assert_symbol_copy(&screen);
        assert!(!images.contains(IMAGE_ID));
        assert!(
            String::from_utf8_lossy(screen.writer()).contains("\x1b_Ga=d,d=I,i=1,"),
            "the old Kitty pixels must be deleted"
        );
        Ok(())
    }
}
