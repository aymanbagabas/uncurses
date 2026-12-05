//! Kitty Unicode placeholders as ordinary cells with app-owned image IDs.

use std::io::{self, Write};

use ::image::DynamicImage;
use uncurses::ansi::graphics::KITTY_PLACEHOLDER_DIACRITICS as DIACRITICS;
use uncurses::buffer::{Buffer, SurfaceMut};
use uncurses::cell::Cell;
use uncurses::color::Color;
use uncurses::layout::{Position, Size};
use uncurses::screen::Screen;
use uncurses::style::Style;

use crate::protocol::{erase, place};
use crate::{Image, ImageOptions, image::Source, invalid};

use super::kitty;

/// Kitty Unicode placeholder cells and the commands that upload their pixels.
///
/// The first [`draw`](Image::draw) sends the pixels and a virtual placement.
/// Each draw copies ordinary cells that the terminal replaces with the
/// pixels. Each cell encodes the complete image ID, row, and column, so
/// clipping and partial overlays keep the visible cells correct.
/// [`clear`](Image::clear) deletes the pixels of this image ID.
///
/// Kitty placeholders require [`uncurses::color::Profile::TrueColor`] and
/// underline-color support.
#[derive(Debug)]
pub struct PlaceholderImage {
    id: u32,
    cells: Buffer,
    upload: Vec<u8>,
    tmux: bool,
    uploaded: bool,
    shown: Option<Position>,
}

impl PlaceholderImage {
    /// Prepare placeholder cells and upload commands for one image ID.
    ///
    /// The application supplies `id`, a nonzero Kitty image ID. A new upload
    /// with the same ID replaces the image in the terminal. `size` is the
    /// cell footprint and must contain 1 through 297 cells on each axis.
    /// `cell_pixels` is the physical cell size in pixels.
    /// The high byte of the ID uses a fourth diacritic only when it is nonzero.
    /// Caller options remain unchanged.
    ///
    /// [`Protocol::image`](crate::Protocol::image) also prepares this type,
    /// and adds tmux passthrough when the probe ran inside tmux.
    ///
    /// ```
    /// use image::{DynamicImage, Rgb, RgbImage};
    /// use uncurses::{color::Profile, screen::Screen};
    /// use uncurses_images::{Image, ImageOptions, PlaceholderImage, Protocol};
    ///
    /// let source = DynamicImage::ImageRgb8(RgbImage::from_pixel(1, 1, Rgb([255, 0, 0])));
    /// let mut image = PlaceholderImage::new(
    ///     7, &source, (2, 1).into(), (8, 16).into(), &ImageOptions::default(),
    /// )?;
    /// let mut screen = Screen::new(Vec::new(), (8, 4));
    /// screen.set_color_profile(Profile::TrueColor);
    /// image.draw(&mut screen, (1, 1))?;
    /// screen.render()?;
    /// let output = String::from_utf8_lossy(screen.writer());
    /// assert!(output.contains("a=t,"));
    /// assert!(output.contains('\u{10eeee}'));
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn new(
        id: u32,
        image: &DynamicImage,
        size: Size,
        cell_pixels: Size,
        options: &ImageOptions,
    ) -> io::Result<Self> {
        Self::from_source(
            id,
            &Source::from_dynamic(image)?,
            size,
            cell_pixels,
            options,
            false,
        )
    }

    pub(crate) fn from_source(
        id: u32,
        source: &Source,
        size: Size,
        cell_pixels: Size,
        options: &ImageOptions,
        tmux: bool,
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
        if tmux {
            upload = kitty::wrap_tmux(&upload)?;
        }
        Ok(Self {
            id,
            cells: placeholder_cells(size, id),
            upload,
            tmux,
            uploaded: false,
            shown: None,
        })
    }

    /// Borrow the ordinary cells for composition or clipped copies.
    pub fn cells(&self) -> &Buffer {
        &self.cells
    }
}

impl Image for PlaceholderImage {
    fn id(&self) -> u32 {
        self.id
    }

    fn size(&self) -> Size {
        Size::new(self.cells.width(), self.cells.height())
    }

    /// Send the pixels on first use, then copy the placeholder cells.
    ///
    /// An upload with the same ID replaces the pixels in the terminal.
    fn draw<W: Write>(
        &mut self,
        screen: &mut Screen<W>,
        at: impl Into<Position>,
    ) -> io::Result<()> {
        if !self.uploaded {
            screen.write_all(&self.upload)?;
            self.uploaded = true;
        }
        place(&self.cells, screen, &mut self.shown, at.into());
        Ok(())
    }

    /// Blank the placeholder cells and delete the pixels of this image ID.
    fn clear<W: Write>(&mut self, screen: &mut Screen<W>) -> io::Result<()> {
        if let Some(at) = self.shown.take() {
            erase(&self.cells, screen, at);
        }
        if self.uploaded {
            let mut delete = kitty::delete_resource(self.id);
            if self.tmux {
                delete = kitty::wrap_tmux(&delete)?;
            }
            screen.write_all(&delete)?;
            self.uploaded = false;
        }
        Ok(())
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
    use uncurses::color::Profile;
    use uncurses::screen::Optimizations;

    fn placeholder(id: u32, size: (u16, u16)) -> io::Result<PlaceholderImage> {
        placeholder_in(id, size, false)
    }

    fn placeholder_in(id: u32, size: (u16, u16), tmux: bool) -> io::Result<PlaceholderImage> {
        let source = Source::from_rgb(1, 1, vec![255, 0, 0]).unwrap();
        let options = ImageOptions::default();
        PlaceholderImage::from_source(id, &source, size.into(), (1, 1).into(), &options, tmux)
    }

    fn screen() -> Screen<Vec<u8>> {
        let mut screen = Screen::new(Vec::new(), (8, 4));
        screen.set_color_profile(Profile::TrueColor);
        screen.set_grapheme_clusters(true);
        screen.set_optimizations(Optimizations::empty());
        screen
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
    fn uploads_precede_cells_that_encode_the_supplied_id() {
        let id = 0x0102_0304;
        let mut image = placeholder(id, (3, 2)).unwrap();
        assert_eq!((image.id(), image.size()), (id, Size::new(3, 2)));
        let mut screen = screen();
        image.draw(&mut screen, (1, 1)).unwrap();
        screen.render().unwrap();
        let output = String::from_utf8_lossy(screen.writer());
        assert_eq!(output.matches("a=t,").count(), 1);
        assert_eq!(output.matches("U=1,").count(), 1);
        assert!(output.contains(&format!("i={id},p={},c=3,r=2,", placement_id(id))));
        assert!(output.find("a=t,").unwrap() < output.find("U=1,").unwrap());
        assert!(output.find("U=1,").unwrap() < output.find('\u{10eeee}').unwrap());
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
    fn tmux_passthrough_wraps_each_command() {
        let plain = placeholder(9, (2, 1)).unwrap();
        let mut image = placeholder_in(9, (2, 1), true).unwrap();
        assert_eq!(image.upload, kitty::wrap_tmux(&plain.upload).unwrap());
        assert!(image.upload.starts_with(b"\x1bPtmux;\x1b\x1b_G"));
        let mut screen = screen();
        image.draw(&mut screen, (0, 0)).unwrap();
        screen.render().unwrap();
        screen.writer_mut().clear();
        image.clear(&mut screen).unwrap();
        screen.flush().unwrap();
        let delete = kitty::wrap_tmux(&kitty::delete_resource(9)).unwrap();
        assert_eq!(screen.writer().as_slice(), delete.as_slice());
    }
}
