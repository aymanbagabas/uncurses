//! Convert SGR parameters from a setting report into a style.
//!
//! Run with `cargo run --example sgr_report`. This example uses a recorded
//! parameter list, so it works without a terminal.

use uncurses::ansi::sgr::{Sgr, write_sgr};

fn main() -> std::io::Result<()> {
    // A reply with body "0;1;4:3;38:2::10:20:30m" supplies these parameters.
    let sgr = Sgr {
        params: vec![vec![0], vec![1], vec![4, 3], vec![38, 2, 0, 10, 20, 30]],
    };
    println!("parameters: {:?}", sgr.params);
    println!("style: {:?}", sgr.style());

    let groups: Vec<&[u16]> = sgr.params.iter().map(Vec::as_slice).collect();
    let mut bytes = Vec::new();
    write_sgr(&mut bytes, &groups)?;
    println!("SGR bytes: {bytes:?}");
    Ok(())
}
