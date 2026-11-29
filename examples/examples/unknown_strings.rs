//! Decode unknown sequences and stream a long unknown control string.
//!
//! Run with `cargo run --example unknown_strings`. The example writes terminal
//! replies into a pipe and prints the events that an `EventSource` decodes:
//!
//! - A short unknown CSI sequence arrives as one `Event::Unknown`.
//! - A 10 KiB OSC 1337 string streams as `StringStart`, `StringChunk`, and
//!   `StringEnd`.
//! - The key after the string still arrives as a key press.
//! - A long string that loses its terminator ends after the string idle
//!   timeout with `StringEnd { complete: false }`.

#[cfg(unix)]
fn main() -> std::io::Result<()> {
    use std::io::Write;

    use std::time::Duration;

    use uncurses::event::{Event, EventSource};

    let (reader, mut writer) = std::io::pipe()?;
    let mut source =
        EventSource::new(reader)?.with_string_idle_timeout(Some(Duration::from_millis(200)));

    let payload = vec![b'a'; 10 * 1024];
    let wire = [
        b"\x1b[?99z".as_slice(),
        b"\x1b]1337;File=inline=1:",
        &payload,
        b"\x1b\\x",
        b"\x1b]1337;File=inline=1:",
        &payload,
    ]
    .concat();
    // The pipe can hold less than the whole reply, so write from a thread.
    // The thread returns the writer, so the pipe stays open after the write.
    let feeder = std::thread::spawn(move || writer.write_all(&wire).map(|()| writer));

    let mut streamed = 0;
    let mut ends = 0;
    while ends < 2 {
        match source.read()? {
            Event::Unknown { kind, bytes } => {
                println!("Unknown {kind:?}: {:?}", String::from_utf8_lossy(&bytes));
            }
            Event::StringStart { kind } => println!("StringStart {kind:?}"),
            Event::StringChunk(bytes) => streamed += bytes.len(),
            Event::StringEnd { complete } => {
                println!("StringEnd complete={complete}, {streamed} bytes streamed");
                streamed = 0;
                ends += 1;
            }
            Event::KeyPress(key) => println!("KeyPress {key:?}"),
            event => println!("{event:?}"),
        }
    }
    feeder.join().expect("feeder thread")?;
    Ok(())
}

#[cfg(not(unix))]
fn main() {
    println!("This example reads from a Unix pipe.");
}
