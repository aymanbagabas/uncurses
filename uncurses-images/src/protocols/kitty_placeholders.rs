//! Kitty Unicode placeholders as ordinary cells.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Write};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

use uncurses::ansi::graphics::KITTY_PLACEHOLDER_DIACRITICS as DIACRITICS;
use uncurses::buffer::{Buffer, SurfaceMut};
use uncurses::cell::Cell;
use uncurses::color::Color;
use uncurses::layout::{Position, Size};
use uncurses::style::Style;

use crate::{ImageOptions, image::Source, invalid};

use super::kitty::{self, Passthrough};

/// Kitty Unicode placeholder cells and the commands that upload their pixels.
///
/// The upload sends the pixels and a virtual placement. The terminal replaces
/// the ordinary cells with the pixels. Each cell encodes the complete image
/// ID, row, and column, so clipping and partial overlays keep the visible
/// cells correct. The renderer tracks which IDs it uploaded.
#[derive(Debug)]
pub(crate) struct PlaceholderImage {
    id: u32,
    cells: Buffer,
    upload: Vec<u8>,
    passthrough: Passthrough,
}

/// Return the next Kitty image ID for this process.
///
/// Every program in one terminal window shares the Kitty ID space, so the
/// sequence starts at a random 24-bit value. IDs below 2^24 need no
/// high-byte diacritic. The sequence skips zero when it wraps.
fn next_id() -> u32 {
    static NEXT: OnceLock<AtomicU32> = OnceLock::new();
    let next = NEXT.get_or_init(|| {
        let seed = RandomState::new().build_hasher().finish();
        AtomicU32::new((seed % 0xff_ffff) as u32 + 1)
    });
    loop {
        let id = next.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

impl PlaceholderImage {
    /// Prepare placeholder cells and upload commands with a new image ID.
    pub(crate) fn new(
        source: &Source,
        size: Size,
        options: &ImageOptions,
        passthrough: Passthrough,
    ) -> io::Result<Self> {
        Self::with_id(
            next_id(),
            source,
            size,
            options,
            options.cell_pixels,
            passthrough,
        )
    }

    /// Prepare placeholder cells and upload commands for one image ID.
    ///
    /// `id` is a nonzero Kitty image ID. `size` must contain 1 through 297
    /// cells on each axis. The high byte of the ID uses a fourth diacritic
    /// only when it is nonzero.
    pub(crate) fn with_id(
        id: u32,
        source: &Source,
        size: Size,
        options: &ImageOptions,
        cell_pixels: Size,
        passthrough: Passthrough,
    ) -> io::Result<Self> {
        if id == 0 {
            return Err(invalid("Kitty image IDs must be nonzero"));
        }
        if !fits(size) || size.width == 0 || size.height == 0 {
            return Err(invalid(
                "placeholder dimensions must be between 1 and 297 cells",
            ));
        }
        let pixels = source.rasterize(size, cell_pixels, options)?;
        let mut upload = kitty::encode(&pixels, id)?;
        write!(
            upload,
            "\x1b_Ga=p,U=1,i={id},p={},c={},r={},C=1,q=2\x1b\\",
            placement_id(id),
            size.width,
            size.height,
        )?;
        let upload = passthrough.wrap(&upload)?;
        Ok(Self {
            id,
            cells: placeholder_cells(size, id),
            upload,
            passthrough,
        })
    }

    /// Borrow the ordinary cells for composition or clipped copies.
    pub(crate) fn cells(&self) -> &Buffer {
        &self.cells
    }

    /// The Kitty image ID.
    pub(crate) fn id(&self) -> u32 {
        self.id
    }

    /// The commands that send the pixels and the virtual placement.
    pub(crate) fn upload(&self) -> &[u8] {
        &self.upload
    }

    /// The multiplexer that wraps the commands of this image.
    pub(crate) fn passthrough(&self) -> Passthrough {
        self.passthrough
    }
}

/// Report whether each axis of `size` fits the placeholder diacritic table.
pub(crate) fn fits(size: Size) -> bool {
    usize::from(size.width) <= DIACRITICS.len() && usize::from(size.height) <= DIACRITICS.len()
}

fn placement_id(id: u32) -> u8 {
    // Keep zero and nonzero high bytes distinct in the underline color.
    1 + u8::from(id >> 24 == 0)
}

fn placeholder_cells(size: Size, id: u32) -> Buffer {
    let mut cells = Buffer::new(size.width, size.height);
    let [high, red, green, blue] = id.to_be_bytes();
    let style = Style::default()
        .fg(Color::Rgb(red, green, blue))
        .underline_color(Color::Rgb(0, 0, placement_id(id)));
    for y in 0..size.height {
        for x in 0..size.width {
            let mut text: String = [
                '\u{10eeee}',
                DIACRITICS[usize::from(y)],
                DIACRITICS[usize::from(x)],
            ]
            .into_iter()
            .collect();
            if high != 0 {
                text.push(DIACRITICS[usize::from(high)]);
            }
            cells.set_cell(Position::new(x, y), &Cell::new(text, 1).with_style(style));
        }
    }
    cells
}

#[cfg(test)]
mod tests {
    use super::*;
    use uncurses::buffer::Surface;

    fn placeholder(id: u32, size: (u16, u16)) -> io::Result<PlaceholderImage> {
        placeholder_in(id, size, &[])
    }

    fn placeholder_in(
        id: u32,
        size: (u16, u16),
        env: &[(&str, &str)],
    ) -> io::Result<PlaceholderImage> {
        let source = Source::from_rgb(1, 1, vec![255, 0, 0]).unwrap();
        let passthrough = if env.iter().any(|(name, _)| *name == "TMUX") {
            Passthrough::Tmux
        } else if env.iter().any(|(name, _)| *name == "STY") {
            Passthrough::Screen
        } else {
            Passthrough::None
        };
        PlaceholderImage::with_id(
            id,
            &source,
            size.into(),
            &ImageOptions::default(),
            (1, 1).into(),
            passthrough,
        )
    }

    #[test]
    fn largest_image_id_and_coordinates_keep_all_bits() {
        let cells = placeholder_cells((297, 297).into(), u32::MAX);
        let cell = cells.cell((296, 296).into()).unwrap();
        assert_eq!(
            cell.content().chars().collect::<Vec<_>>(),
            [
                '\u{10eeee}',
                DIACRITICS[296],
                DIACRITICS[296],
                DIACRITICS[255]
            ],
        );
        assert_eq!(cell.style().fg, Some(Color::Rgb(255, 255, 255)));
        assert_eq!(cell.style().underline_color, Some(Color::Rgb(0, 0, 1)));
        assert_eq!(cell.style().fg, Some(Color::Rgb(255, 255, 255)));
    }

    #[test]
    fn zero_high_bytes_are_omitted_without_cross_image_inheritance() {
        let low = placeholder_cells((2, 1).into(), 1);
        let high = placeholder_cells((2, 1).into(), 0x0100_0001);
        let low = low.cell((1, 0).into()).unwrap();
        let high = high.cell((0, 0).into()).unwrap();
        assert_eq!(
            low.content().chars().collect::<Vec<_>>(),
            ['\u{10eeee}', DIACRITICS[0], DIACRITICS[1]],
        );
        assert_eq!(low.style().fg, high.style().fg);
        assert_ne!(low.style().underline_color, high.style().underline_color);
        assert_eq!(
            high.content().chars().collect::<Vec<_>>(),
            ['\u{10eeee}', DIACRITICS[0], DIACRITICS[0], DIACRITICS[1]],
        );
        assert_eq!(low.style().underline_color, Some(Color::Rgb(0, 0, 2)));
        assert_eq!(high.style().underline_color, Some(Color::Rgb(0, 0, 1)));
    }

    #[test]
    fn upload_and_cells_encode_the_supplied_id() {
        let id = 0x0102_0304;
        let image = placeholder(id, (3, 2)).unwrap();
        assert_eq!(image.id(), id);
        assert_eq!((image.cells().width(), image.cells().height()), (3, 2));
        let output = String::from_utf8_lossy(image.upload());
        assert_eq!(output.matches("a=t,").count(), 1);
        assert_eq!(output.matches("U=1,").count(), 1);
        assert!(output.contains(&format!("i={id},p={},c=3,r=2,", placement_id(id))));
        assert!(output.find("a=t,").unwrap() < output.find("U=1,").unwrap());
        for y in 0..2 {
            for x in 0..3 {
                let cell = image.cells().cell((x, y).into()).unwrap();
                let chars: Vec<_> = cell.content().chars().collect();
                assert_eq!(cell.width(), 1);
                assert_eq!(
                    chars[1..3],
                    [DIACRITICS[usize::from(y)], DIACRITICS[usize::from(x)]]
                );
                assert_eq!(cell.style().fg, Some(Color::Rgb(2, 3, 4)));
                assert_eq!(
                    cell.style().underline_color,
                    Some(Color::Rgb(0, 0, placement_id(id)))
                );
            }
        }
    }

    #[test]
    fn invalid_ids_and_dimensions_are_errors() {
        for (id, size) in [
            (0, (1, 1)),
            (1, (0, 1)),
            (1, (1, 0)),
            (1, (298, 1)),
            (1, (1, 298)),
        ] {
            assert_eq!(
                placeholder(id, size).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert!(placeholder(1, (297, 1)).is_ok());
    }

    #[test]
    fn multiplexers_wrap_the_upload() {
        let plain = placeholder(9, (2, 1)).unwrap();
        for (env, passthrough, prefix) in [
            (
                ("TMUX", "session"),
                Passthrough::Tmux,
                &b"\x1bPtmux;\x1b\x1b_G"[..],
            ),
            (("STY", "1.pts"), Passthrough::Screen, &b"\x1bP\x1b_G"[..]),
        ] {
            let image = placeholder_in(9, (2, 1), &[env]).unwrap();
            assert_eq!(image.passthrough(), passthrough);
            assert_eq!(image.upload, passthrough.wrap(&plain.upload).unwrap());
            assert!(image.upload.starts_with(prefix));
        }
    }
}
