//! Inspect mouse coordinates and modifiers without a terminal session.
//!
//! Run with `cargo run -p examples --example mouse_positions`.

use uncurses::event::{KeyModifiers, Mouse, MouseButton, mouse_pixel_to_cell};

fn main() {
    let modifiers = KeyModifiers::SHIFT | KeyModifiers::CTRL;
    let original = Mouse::new(12, 34, MouseButton::Left, modifiers);
    let moved = original.with_position((100, 200));
    let cell = mouse_pixel_to_cell(moved, 800, 600, 80, 24);

    for (label, mouse) in [("original", original), ("moved", moved), ("cell", cell)] {
        let (x, y) = mouse.position();
        println!(
            "{label}: position=({x}, {y}) button={:?} modifiers={:?}",
            mouse.button(),
            mouse.modifiers()
        );
    }
}
