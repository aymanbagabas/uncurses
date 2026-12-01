//! Keypad aliases and exact key identity, without a terminal.
//!
//! Run with `cargo run -p examples --example keypad_bindings`.

use uncurses::event::{Key, KeyCode, KeyModifiers};

fn main() {
    for (code, modifiers, pattern) in [
        (KeyCode::Enter, KeyModifiers::empty(), "enter"),
        (KeyCode::KpEnter, KeyModifiers::empty(), "enter"),
        (KeyCode::KpLeft, KeyModifiers::empty(), "left"),
        (KeyCode::Kp1, KeyModifiers::CTRL, "ctrl+1"),
        (KeyCode::KpAdd, KeyModifiers::empty(), "plus"),
    ] {
        let key = Key::new(code, modifiers).normalized();
        println!(
            "{key}: matches {pattern:?}={}, matches \"kpenter\"={}, equals pattern={}",
            key.matches(pattern),
            key.matches("kpenter"),
            key == pattern.parse::<Key>().unwrap(),
        );
    }
}
