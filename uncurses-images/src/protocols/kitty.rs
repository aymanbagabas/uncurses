//! Kitty uploads with direct, chunked RGB data.

use std::io;

use base64::{Engine, engine::general_purpose::STANDARD};
use image::RgbImage;
use uncurses::ansi::graphics;

pub(crate) fn encode(pixels: &RgbImage, id: u32) -> io::Result<Vec<u8>> {
    let encoded = STANDARD.encode(pixels.as_raw());
    let chunks = encoded.as_bytes().chunks(4096);
    let count = chunks.len();
    let mut bytes = Vec::new();
    for (index, chunk) in chunks.enumerate() {
        let more = usize::from(index + 1 < count);
        let header = if index == 0 {
            format!(
                "a=t,t=d,f=24,s={},v={},i={id},q=2,m={more}",
                pixels.width(),
                pixels.height()
            )
        } else {
            format!("m={more},q=2")
        };
        graphics::write_kitty_graphics(&mut bytes, &[&header], chunk)?;
    }
    Ok(bytes)
}

pub(crate) fn delete_resource(id: u32) -> Vec<u8> {
    format!("\x1b_Ga=d,d=I,i={id},q=2\x1b\\").into_bytes()
}

/// GNU Screen 4.0.3 stores at most 255 bytes in one control string.
const SCREEN_LIMIT: usize = 255;

/// The multiplexer between the application and the terminal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Passthrough {
    #[default]
    None,
    Tmux,
    Screen,
}

impl Passthrough {
    /// Wrap generated Kitty commands for this multiplexer.
    pub(crate) fn wrap(self, commands: &[u8]) -> io::Result<Vec<u8>> {
        match self {
            Self::None => Ok(commands.to_vec()),
            Self::Tmux => wrap_tmux(commands),
            Self::Screen => wrap_screen(commands),
        }
    }
}

fn wrap_tmux(commands: &[u8]) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    // Generated Kitty commands contain backslashes only in their ST terminators.
    for command in commands.split_inclusive(|byte| *byte == b'\\') {
        uncurses::ansi::passthrough::write_tmux_passthrough(&mut bytes, command)?;
    }
    Ok(bytes)
}

fn wrap_screen(commands: &[u8]) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut start = 0;
    // Screen ends a string at ESC \. A frame can end with the inner ESC,
    // and the next frame can begin with its backslash.
    for (index, pair) in commands.windows(2).enumerate() {
        if pair == b"\x1b\\" {
            write_screen(&mut bytes, &commands[start..=index])?;
            start = index + 1;
        }
    }
    if start < commands.len() {
        write_screen(&mut bytes, &commands[start..])?;
    }
    Ok(bytes)
}

fn write_screen(bytes: &mut Vec<u8>, piece: &[u8]) -> io::Result<()> {
    uncurses::ansi::passthrough::write_screen_passthrough(bytes, piece, SCREEN_LIMIT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_upload_exact_pixels_without_display() {
        let pixels = RgbImage::from_fn(73, 53, |x, y| image::Rgb([x as u8, y as u8, 42]));
        let encoded = encode(&pixels, 123).unwrap();
        let text = std::str::from_utf8(&encoded).unwrap();
        let chunks: Vec<_> = text.split("\x1b\\").filter(|s| !s.is_empty()).collect();
        assert!(chunks.len() > 1);
        let mut payload = String::new();
        for (i, chunk) in chunks.iter().enumerate() {
            let (header, data) = chunk.split_once(';').unwrap();
            assert!(data.len() <= 4096);
            assert_eq!(data.len() % 4, 0);
            assert!(header.contains(if i + 1 == chunks.len() { "m=0" } else { "m=1" }));
            if i == 0 {
                assert_eq!(header, "\x1b_Ga=t,t=d,f=24,s=73,v=53,i=123,q=2,m=1");
            }
            payload.push_str(data);
        }
        assert_eq!(STANDARD.decode(payload).unwrap(), *pixels.as_raw());
        assert!(!text.contains("a=p"));
        assert!(!text.contains("a=T"));
    }

    #[test]
    fn tmux_wraps_each_upload_chunk_and_control_command() {
        let pixels = RgbImage::from_pixel(73, 53, image::Rgb([42, 128, 255]));
        let mut commands = encode(&pixels, 123).unwrap();
        commands.extend_from_slice(
            b"\x1b_Ga=p,U=1,i=123,p=1,c=4,r=2,C=1,q=2\x1b\\\
              \x1b_Ga=d,d=I,i=123,q=2\x1b\\",
        );
        let wrapped = Passthrough::Tmux.wrap(&commands).unwrap();
        let mut rest = wrapped.as_slice();
        let mut recovered = Vec::new();
        let mut count = 0;
        while !rest.is_empty() {
            rest = rest.strip_prefix(b"\x1bPtmux;").unwrap();
            let start = recovered.len();
            loop {
                if rest.starts_with(b"\x1b\x1b") {
                    recovered.push(b'\x1b');
                    rest = &rest[2..];
                } else if rest.starts_with(b"\x1b\\") {
                    rest = &rest[2..];
                    break;
                } else {
                    recovered.push(rest[0]);
                    rest = &rest[1..];
                }
            }
            let command = &recovered[start..];
            assert!(command.starts_with(b"\x1b_G"));
            assert!(command.ends_with(b"\x1b\\"));
            assert_eq!(
                command.windows(2).filter(|pair| *pair == b"\x1b\\").count(),
                1
            );
            count += 1;
        }
        assert_eq!(recovered, commands);
        assert!(count > 3);
    }

    #[test]
    fn screen_frames_restore_each_terminator_within_the_string_limit() {
        let pixels = RgbImage::from_pixel(73, 53, image::Rgb([42, 128, 255]));
        let mut commands = encode(&pixels, 123).unwrap();
        commands.extend_from_slice(&delete_resource(123));
        let wrapped = Passthrough::Screen.wrap(&commands).unwrap();

        // Follow GNU Screen's DCS states and emit each completed string.
        let mut recovered = Vec::new();
        let mut frame = Vec::new();
        let mut state = 0;
        let mut frames = 0;
        for &byte in &wrapped {
            match (state, byte) {
                (0, b'\x1b') => state = 1,
                (1, b'P') => state = 2,
                (2, b'\x1b') => state = 3,
                (2, _) => frame.push(byte),
                (3, b'\\') => {
                    assert!(frame.len() <= SCREEN_LIMIT);
                    recovered.append(&mut frame);
                    frames += 1;
                    state = 0;
                }
                (3, b'\x1b') => frame.push(byte),
                (3, _) => {
                    frame.extend_from_slice(&[b'\x1b', byte]);
                    state = 2;
                }
                _ => panic!("unexpected byte {byte:#x} in state {state}"),
            }
        }
        assert_eq!(state, 0);
        assert_eq!(recovered, commands);
        assert!(frames > commands.len() / SCREEN_LIMIT);
    }
}
