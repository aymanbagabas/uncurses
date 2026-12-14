//! Change several palette colors with one request. Press any key to quit.
//!
//! Run with `cargo run --example palette`. The program shows palette entries
//! 1 to 6, then replaces them with one `OSC 4` sequence. `finish` returns
//! each changed entry to the terminal setting.

use std::io;

use uncurses::buffer::{Bounded, SurfaceMut};
use uncurses::color::{Color, Profile};
use uncurses::event::Event;
use uncurses::program::Program;
use uncurses::style::Style;
use uncurses::terminal::{Stdin, Stdout};
use uncurses::text::TextSurface;

const THEME: [(u8, Color); 6] = [
    (1, Color::Rgb(0xe0, 0x6c, 0x75)),
    (2, Color::Rgb(0x98, 0xc3, 0x79)),
    (3, Color::Rgb(0xe5, 0xc0, 0x7b)),
    (4, Color::Rgb(0x61, 0xaf, 0xef)),
    (5, Color::Rgb(0xc6, 0x78, 0xdd)),
    (6, Color::Rgb(0x56, 0xb6, 0xc2)),
];

fn main() -> io::Result<()> {
    let mut program = Program::stdio()?;
    let result = (|| {
        program.init()?;
        // Keep the swatches on the palette indices that the theme changes.
        program.screen_mut().set_color_profile(Profile::TrueColor);
        let width = program.screen().width();
        program.screen_mut().resize((width, 4));

        draw(
            &mut program,
            "Terminal palette. Press a key to apply the theme.",
        )?;
        wait_for_key(&mut program)?;
        program.set_palette_colors(&THEME)?;
        draw(
            &mut program,
            "Theme applied with one OSC 4. Press a key to quit.",
        )?;
        wait_for_key(&mut program)
    })();
    let finish = program.finish();
    result.and(finish)
}

fn draw(program: &mut Program<Stdin, Stdout>, message: &str) -> io::Result<()> {
    let screen = program.screen_mut();
    screen.clear();
    screen.set_str((0, 0), message, Style::new());
    for (column, &(index, _)) in (0u16..).step_by(6).zip(&THEME) {
        screen.set_str((column, 2), "     ", Style::new().bg(Color::Indexed(index)));
    }
    screen.render()
}

fn wait_for_key(program: &mut Program<Stdin, Stdout>) -> io::Result<()> {
    loop {
        if let Event::KeyPress(_) = program.read_event()? {
            return Ok(());
        }
    }
}
