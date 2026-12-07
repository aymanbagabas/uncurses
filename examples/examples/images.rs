//! Show one image as text symbols.
//!
//! Symbols approximate the pixels with glyphs and colors, so they work in
//! any terminal. The image draws ordinary cells.
//!
//! ```sh
//! cargo run -p examples --example images -- [image]
//! ```
//!
//! Space moves the image, `r` removes or restores it, `s` changes the symbol
//! set, and `q` quits.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use uncurses::{
    buffer::SurfaceMut,
    event::Event,
    layout::Size,
    program::{Probe, Program},
    screen::Screen,
    style::Style,
    terminal::{Stdin, Stdout},
    text::TextSurface,
};
use uncurses_images::{Capabilities, DynamicImage, Image, ImageOptions, Protocol, SymbolSet};

type StdProgram = Program<Stdin, Stdout>;

const BLOCK: Size = Size::new(48, 16);
const SYMBOL_SETS: [(&str, SymbolSet); 4] = [
    ("upper_lower", SymbolSet::UPPER_LOWER),
    ("block", SymbolSet::BLOCK),
    ("braille", SymbolSet::BRAILLE),
    ("ascii", SymbolSet::ASCII),
];

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let source = match (args.next(), args.next()) {
        (Some(path), None) if !path.starts_with('-') => {
            image::open(path).map_err(io::Error::other)?
        }
        (None, _) => gradient(),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "usage: images [image]",
            ));
        }
    };
    let mut program = Program::stdio()?;
    let result = run(&mut program, &source);
    let finish = program.finish();
    result.and(finish)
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

/// The prepared image and the inputs that produced it.
struct Prepared {
    image: Image,
    symbols: usize,
}

struct State {
    prepared: Option<Prepared>,
    shown: bool,
    moved: bool,
    symbols: usize,
}

fn run(program: &mut StdProgram, source: &DynamicImage) -> io::Result<()> {
    program.init()?;
    program.enter_alt_screen()?;
    let core_probe = Probe::new(program.env());
    let images_probe = uncurses_images::Probe::new(
        program.env(),
        program.get_window_size()?,
        program.screen().color_profile(),
        program.screen().width_policy(),
    );
    let screen = program.screen_mut();
    let mut core = core_probe.query_capabilities(screen, false)?;
    let mut caps = images_probe.query_capabilities(screen, true)?;
    screen.flush()?;
    program.screen_mut().flush()?;
    let mut input = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(300);
    let result = (|| {
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            if !program.poll_event(Some(remaining))? {
                break;
            }
            let Some(event) = program.try_read_event()? else {
                continue;
            };
            core.record(&event);
            caps.record(&event);
            match event {
                Event::PrimaryDeviceAttributes(_) => break,
                Event::TerminalName(_) => {}
                event => input.push(event),
            }
        }
        program.apply_defaults(&core)
    })();
    for event in input.into_iter().rev() {
        program.unread_event(event);
    }
    result?;

    let mut state = State {
        prepared: None,
        shown: true,
        moved: false,
        symbols: 0,
    };
    paint(program.screen_mut(), source, &mut caps, &mut state)?;
    loop {
        let event = program.read_event()?;
        caps.record(&event);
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
        paint(program.screen_mut(), source, &mut caps, &mut state)?;
    }
    Ok(())
}

fn paint<W: Write>(
    screen: &mut Screen<W>,
    source: &DynamicImage,
    caps: &mut Capabilities,
    state: &mut State,
) -> io::Result<()> {
    screen.clear();
    caps.set_color_profile(screen.color_profile());
    caps.set_width_policy(screen.width_policy());
    let (name, symbols) = &SYMBOL_SETS[state.symbols];
    screen.set_str(
        (0, 0),
        "Space: move. R: remove/restore. S: symbols. Q: quit.",
        Style::EMPTY,
    );
    let size = screen.size();
    if size.width < 54 || size.height < 22 {
        screen.set_str((0, 1), "Resize to at least 54x22.", Style::EMPTY);
        return screen.render();
    }
    if !state.shown {
        if let Some(prepared) = &mut state.prepared {
            prepared.image.clear(screen)?;
        }
        screen.set_str((2, 2), "Symbols: removed", Style::EMPTY);
        return screen.render();
    }
    let protocol = Protocol::from(&*caps);
    if state.prepared.as_ref().is_none_or(|prepared| {
        prepared.symbols != state.symbols || prepared.image.protocol() != &protocol
    }) {
        let options = ImageOptions {
            symbols: symbols.clone(),
            ..ImageOptions::default()
        };
        state.prepared = Some(Prepared {
            image: protocol.new_image(source, BLOCK, &options)?,
            symbols: state.symbols,
        });
    }
    screen.set_str((2, 2), &format!("Symbols ({name})"), Style::EMPTY);
    let y = if state.moved { 6 } else { 4 };
    if let Some(prepared) = &mut state.prepared {
        prepared.image.draw(screen, (2, y))?;
    }
    screen.render()
}

#[cfg(test)]
mod tests {
    use super::*;
    use uncurses::{buffer::Surface, color::Profile};

    fn row(screen: &Screen<Vec<u8>>, y: u16) -> String {
        (2..2 + BLOCK.width)
            .map(|x| screen.cell((x, y).into()).unwrap().content())
            .collect()
    }

    #[test]
    fn symbol_sets_move_and_remove_the_image() -> io::Result<()> {
        let source = gradient();
        let mut screen = Screen::new(Vec::new(), (54, 22));
        screen.set_color_profile(Profile::TrueColor);
        let mut caps = Capabilities::default();
        let mut state = State {
            prepared: None,
            shown: true,
            moved: false,
            symbols: 0,
        };
        let blank = |text: &str| text.trim().is_empty();

        paint(&mut screen, &source, &mut caps, &mut state)?;
        let half_blocks = row(&screen, 4);
        assert!(!blank(&half_blocks));

        let center = (2 + BLOCK.width / 2, 4 + BLOCK.height / 2).into();
        assert!(screen.cell(center).unwrap().style().fg.is_some());
        screen.set_color_profile(Profile::Disabled);
        paint(&mut screen, &source, &mut caps, &mut state)?;
        assert!(screen.cell(center).unwrap().style().fg.is_none());
        screen.set_color_profile(Profile::TrueColor);
        paint(&mut screen, &source, &mut caps, &mut state)?;

        state.symbols = 3;
        paint(&mut screen, &source, &mut caps, &mut state)?;
        assert!(row(&screen, 4).is_ascii());
        assert_ne!(row(&screen, 4), half_blocks);

        state.moved = true;
        paint(&mut screen, &source, &mut caps, &mut state)?;
        assert!(blank(&row(&screen, 4)) && blank(&row(&screen, 5)));
        assert!((6..22).any(|y| !blank(&row(&screen, y))));

        state.shown = false;
        paint(&mut screen, &source, &mut caps, &mut state)?;
        assert!((4..22).all(|y| blank(&row(&screen, y))));
        Ok(())
    }
}
