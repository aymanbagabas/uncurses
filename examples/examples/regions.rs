//! Place a Kitty image and a block of sized text as screen regions.
//!
//! Run in Kitty with `cargo run --example regions`.
//!
//! Controls:
//! - Arrow keys: move the image.
//! - Space: show or hide a text box over the image.
//! - `q`: quit.
//!
//! The screen calls each region when its area changes, so an idle frame
//! writes no image data. Other terminals show blank areas.

use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use base64::Engine;
use uncurses::ansi::text_sizing::{TextSizing, write_sized_text};
use uncurses::buffer::SurfaceMut;
use uncurses::event::{Event, KeyCode};
use uncurses::layout::{Position, Size};
use uncurses::program::Program;
use uncurses::region::{ClearContext, DrawContext, Region};
use uncurses::style::Style;
use uncurses::terminal::{Stdin, Stdout};
use uncurses::text::TextSurface;

const IMAGE_PIXELS: u32 = 64;

/// A gradient that Kitty stores once and places on each draw.
#[derive(Debug)]
struct Image {
    id: u32,
    size: Size,
    sent: AtomicBool,
}

impl Region for Image {
    fn id(&self) -> u64 {
        self.id.into()
    }

    fn size(&self) -> Size {
        self.size
    }

    fn draw(&self, out: &mut dyn Write, ctx: &DrawContext) -> io::Result<Option<Position>> {
        out.write_all(b"\x1b7")?;
        if !self.sent.swap(true, Ordering::Relaxed) {
            let mut pixels = Vec::with_capacity((IMAGE_PIXELS * IMAGE_PIXELS * 4) as usize);
            for y in 0..IMAGE_PIXELS {
                for x in 0..IMAGE_PIXELS {
                    pixels.extend([(x * 4) as u8, (y * 4) as u8, 160, 255]);
                }
            }
            let data = base64::engine::general_purpose::STANDARD.encode(pixels);
            let chunks: Vec<_> = data.as_bytes().chunks(4096).collect();
            for (index, chunk) in chunks.iter().enumerate() {
                let more = u8::from(index + 1 < chunks.len());
                if index == 0 {
                    write!(
                        out,
                        "\x1b_Ga=t,f=32,s={IMAGE_PIXELS},v={IMAGE_PIXELS},i={},q=2,m={more};",
                        self.id
                    )?;
                } else {
                    write!(out, "\x1b_Gm={more};")?;
                }
                out.write_all(chunk)?;
                out.write_all(b"\x1b\\")?;
            }
        }
        write!(
            out,
            "\x1b_Ga=p,i={},p=1,c={},r={},C=1,z=-1073741825,q=2\x1b\\",
            self.id, self.size.width, self.size.height
        )?;
        out.write_all(b"\x1b8")?;
        Ok(Some(ctx.origin))
    }

    fn clear(&self, out: &mut dyn Write, ctx: &ClearContext) -> io::Result<Option<Position>> {
        out.write_all(b"\x1b7")?;
        write!(out, "\x1b_Ga=d,d=i,i={},p=1,q=2\x1b\\", self.id)?;
        out.write_all(b"\x1b8")?;
        Ok(ctx.cursor)
    }
}

/// Text that Kitty draws at twice the normal size.
#[derive(Debug)]
struct SizedText {
    text: &'static str,
    sizing: TextSizing,
}

impl Region for SizedText {
    fn id(&self) -> u64 {
        1 << 32
    }

    fn size(&self) -> Size {
        let scale = u16::from(self.sizing.scale);
        Size::new(scale * u16::from(self.sizing.width), scale)
    }

    fn draw(&self, out: &mut dyn Write, ctx: &DrawContext) -> io::Result<Option<Position>> {
        // Sized text cannot share its cells with other text.
        if !ctx.complete {
            return Ok(Some(ctx.origin));
        }
        out.write_all(b"\x1b7")?;
        write_sized_text(out, self.text, self.sizing).and_then(|()| out.write_all(b"\x1b8"))?;
        Ok(Some(ctx.origin))
    }

    fn clear(&self, out: &mut dyn Write, ctx: &ClearContext) -> io::Result<Option<Position>> {
        // An erase at the top-left cell removes the whole block. Away from
        // that cell, the erase would remove other text.
        if ctx.at_origin {
            out.write_all(b"\x1b[X")?;
        }
        Ok(ctx.cursor)
    }
}

fn main() -> io::Result<()> {
    let mut program = Program::stdio()?;
    let result = run(&mut program);
    let finish = program.finish();
    result.and(finish)
}

fn run(program: &mut Program<Stdin, Stdout>) -> io::Result<()> {
    program.init()?;
    program.enter_alt_screen()?;

    let image = Arc::new(Image {
        id: 7,
        size: Size::new(16, 8),
        sent: AtomicBool::new(false),
    });
    let title = Arc::new(SizedText {
        text: "Regions",
        sizing: TextSizing {
            scale: 2,
            width: 7,
            ..TextSizing::default()
        },
    });
    let mut at = Position::new(4, 4);
    let mut overlay = false;

    loop {
        let screen = program.screen_mut();
        screen.clear();
        screen.place(Position::new(2, 0), title.clone());
        screen.place(at, image.clone());
        screen.set_str(
            (2, 2),
            "Arrows move the image. Space toggles the box. q quits.",
            Style::new(),
        );
        if overlay {
            let box_at = (at.x + 2, at.y + 3);
            screen.set_str(box_at, " text over the image ", Style::new().reverse());
        }
        screen.render()?;

        match program.read_event()? {
            Event::KeyPress(key) => match key.code {
                KeyCode::Char('q') => return Ok(()),
                KeyCode::Space => overlay = !overlay,
                KeyCode::Up => at.y = at.y.saturating_sub(1),
                KeyCode::Down => at.y = at.y.saturating_add(1),
                KeyCode::Left => at.x = at.x.saturating_sub(1),
                KeyCode::Right => at.x = at.x.saturating_add(1),
                _ => {}
            },
            Event::Resize(_) => program.autoresize()?,
            _ => {}
        }
    }
}
