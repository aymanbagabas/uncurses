//! Drag a native image region with the mouse or the arrow keys.
//!
//! The example prepares Kitty, Sixel, and iTerm2 regions from one image and
//! places the selected region each frame. A move places the same region at a
//! new origin: Kitty keeps the uploaded pixels and sends only a placement.
//!
//! ```sh
//! cargo run -p examples --example images_drag -- [image]
//! ```
//!
//! Drag the image or press the arrow keys to move it. Tab selects the next
//! protocol. `q` quits. Use a terminal that supports the selected protocol.

use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use uncurses::{
    buffer::SurfaceMut,
    event::Event,
    layout::{Position, Size},
    program::{MouseTracking, Program, ProgramOptions},
    region::Region,
    style::Style,
    terminal::{Stdin, Stdout, Terminal},
    text::TextSurface,
};
use uncurses_images::{Image, ImageOptions, KittyImage};

type StdProgram = Program<Stdin, Stdout>;

const IMAGE_ID: u32 = 1;
const SIZE: Size = Size::new(16, 6);
const PROTOCOLS: [&str; 3] = ["Kitty", "Sixel", "iTerm2"];

fn main() -> io::Result<()> {
    let source = match std::env::args().nth(1) {
        Some(path) => Image::open(path)?,
        None => Image::from_rgb(
            32,
            32,
            (0..32)
                .flat_map(|y| (0..32).flat_map(move |x| [x * 8, 255 - y * 8, 160]))
                .collect(),
        )?,
    };
    let mut program = Program::with_options(
        Terminal::stdio(),
        ProgramOptions {
            mouse: Some(MouseTracking::MOTION),
            ..ProgramOptions::default()
        },
    )?;
    let result = run(&mut program, &source);
    let finish = program.finish();
    result.and(finish)
}

/// The prepared regions for the current cell size.
struct Regions {
    kitty: Arc<KittyImage>,
    others: [Arc<dyn Region>; 2],
}

impl Regions {
    fn new(source: &Image, cell_pixels: Size) -> io::Result<Self> {
        let options = ImageOptions::default();
        // A distinct placement ID gives each protocol its own region
        // identity, so a protocol change at the same place draws again.
        let sixel = source.sixel(IMAGE_ID, SIZE, cell_pixels, &options)?;
        let iterm2 = source.iterm2(IMAGE_ID, SIZE, cell_pixels, &options)?;
        Ok(Self {
            kitty: Arc::new(source.kitty(IMAGE_ID, SIZE, cell_pixels, &options)?),
            others: [
                Arc::new(sixel.with_placement(2)?),
                Arc::new(iterm2.with_placement(3)?),
            ],
        })
    }

    fn get(&self, protocol: usize) -> Arc<dyn Region> {
        match protocol {
            0 => self.kitty.clone(),
            n => self.others[n - 1].clone(),
        }
    }
}

fn cell_pixels(program: &mut StdProgram) -> io::Result<Size> {
    program.request_cell_pixel_size()?;
    let mut size = program.get_window_size()?.estimated_cell_pixel_size();
    let deadline = Instant::now() + Duration::from_millis(300);
    'wait: while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if !program.poll_event(Some(remaining))? {
            break;
        }
        while let Some(event) = program.try_read_event()? {
            if let Event::CellPixelSize(pixels) = event {
                size = Some(pixels);
                break 'wait;
            }
        }
    }
    Ok(size.unwrap_or(Size::new(8, 16)))
}

fn run(program: &mut StdProgram, source: &Image) -> io::Result<()> {
    program.init()?;
    program.enter_alt_screen()?;
    program.hide_cursor()?;
    let mut regions = Regions::new(source, cell_pixels(program)?)?;
    let mut protocol = 0;
    let mut origin = Position::new(2, 2);
    let mut grab: Option<(u16, u16)> = None;
    loop {
        let screen = program.screen_mut();
        let size = screen.size();
        // A spare row below the image keeps Sixel and iTerm2 output from scrolling.
        let max = Position::new(
            size.width.saturating_sub(SIZE.width),
            size.height.saturating_sub(SIZE.height + 1).max(1),
        );
        origin = Position::new(origin.x.min(max.x), origin.y.clamp(1, max.y));
        screen.clear();
        let help = format!(
            "{}: drag or arrows to move, Tab: protocol, q: quit",
            PROTOCOLS[protocol]
        );
        screen.set_str((0, 0), &help, Style::EMPTY);
        // Without the spare row, a Sixel or iTerm2 image can scroll the screen.
        if size.height >= SIZE.height + 2 {
            screen.place(origin, regions.get(protocol));
        } else {
            screen.set_str(
                (0, 1),
                "Enlarge the window to show the image.",
                Style::EMPTY,
            );
        }
        screen.render()?;

        let event = program.read_event()?;
        match event {
            Event::KeyPress(key) if key.matches_any(["q", "esc", "ctrl+c"]) => break,
            Event::KeyPress(key) if key.matches("tab") => protocol = (protocol + 1) % 3,
            Event::KeyPress(key) => {
                let (x, y) = (origin.x, origin.y);
                origin = match key {
                    _ if key.matches("left") => Position::new(x.saturating_sub(1), y),
                    _ if key.matches("right") => Position::new(x + 1, y),
                    _ if key.matches("up") => Position::new(x, y.saturating_sub(1)),
                    _ if key.matches("down") => Position::new(x, y + 1),
                    _ => origin,
                };
            }
            Event::MouseClick(mouse) => {
                let inside = (origin.x..origin.x + SIZE.width).contains(&mouse.x)
                    && (origin.y..origin.y + SIZE.height).contains(&mouse.y);
                grab = inside.then(|| (mouse.x - origin.x, mouse.y - origin.y));
            }
            Event::MouseMove(mouse) => {
                if let Some((dx, dy)) = grab {
                    origin = Position::new(mouse.x.saturating_sub(dx), mouse.y.saturating_sub(dy));
                }
            }
            Event::MouseRelease(_) => grab = None,
            Event::Resize(_) => {
                program.autoresize()?;
                program.request_cell_pixel_size()?;
            }
            Event::CellPixelSize(pixels) => {
                regions = Regions::new(source, pixels)?;
                // The renderer knows a region by its ID, origin, and size, so
                // a full redraw shows the new pixels under the same ID.
                program.screen_mut().invalidate();
            }
            _ => {}
        }
    }
    let screen = program.screen_mut();
    screen.clear();
    screen.render()?;
    // Clearing the frame deletes the placement. The pixels stay until removed.
    regions.kitty.remove(screen.writer_mut())
}
