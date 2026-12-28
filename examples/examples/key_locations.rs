//! Show logical key codes, reported locations, and exact binding identities.
//!
//! Run with `cargo run -p examples --example key_locations`.

use uncurses::event::{Key, KeyCode, KeyLocation, KeyModifiers};

fn main() -> Result<(), uncurses::event::ParseKeyError> {
    for spelling in ["enter", "kpenter", "leftctrl", "rightctrl", "kpf1"] {
        let key: Key = spelling.parse()?;
        println!(
            "{spelling}: code={:?}, location={:?}, display={key}, matches_display={}",
            key.code,
            key.location,
            key.matches(&key.to_string())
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
    let decimal = Key {
        location: KeyLocation::Keypad,
        text: Some(",".into()),
        ..Key::new(KeyCode::Char('.'), KeyModifiers::NUM_LOCK)
    }
    .normalized();
    println!(
        "{decimal}: text={:?}, modifiers={:?}",
        decimal.text, decimal.modifiers,
    );
    Ok(())
}
