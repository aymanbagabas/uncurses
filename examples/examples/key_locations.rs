//! Show logical key codes, reported locations, and exact binding identities.
//!
//! Run with `cargo run -p examples --example key_locations`.

use uncurses::event::{Key, KeyCode, KeyLocation, KeyModifiers};

fn main() -> Result<(), uncurses::event::ParseKeyError> {
    for spelling in ["enter", "kpenter", "leftctrl", "right+ctrl", "keypad+f1"] {
        let key: Key = spelling.parse()?;
        let display = key.to_string();
        let parsed: Key = display.parse()?;
        println!(
            "{spelling}: code={:?}, location={:?}, display={display}, round_trip={}",
            key.code(),
            key.location(),
            parsed == key
        );
    }
    let enter: Key = "enter".parse()?;
    let keypad_enter: Key = "kpenter".parse()?;
    println!("Exact Enter distinction: {}", enter != keypad_enter);
    println!(
        "Keypad Enter matches enter: {}",
        keypad_enter.matches("enter")
    );
    println!(
        "Standard Enter matches kpenter: {}",
        enter.matches("kpenter")
    );
    println!(
        "Keypad Enter matches standard+enter: {}",
        keypad_enter.matches("standard+enter")
    );
    let decimal = Key::new(KeyCode::Char('.'), KeyModifiers::NUM_LOCK)
        .with_location(KeyLocation::Keypad)
        .with_repeat(true)
        .with_text(",")
        .with_shifted_key(',')
        .with_base_key('.')
        .normalized();
    println!(
        "{decimal}: text={:?}, shifted={:?}, base={:?}, repeat={}, modifiers={:?}",
        decimal.text(),
        decimal.shifted_key(),
        decimal.base_key(),
        decimal.is_repeat(),
        decimal.modifiers(),
    );
    Ok(())
}
