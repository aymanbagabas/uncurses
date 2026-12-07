//! Prepared images and shared cell placement.

use std::io::{self, Write};

use ::image::DynamicImage;
use uncurses::buffer::{Buffer, Surface};
use uncurses::cell::Cell;
use uncurses::layout::{Position, Size};
use uncurses::screen::Screen;

use crate::image::Source;
use crate::protocols::symbols::SymbolImage;
use crate::{Capabilities, ImageOptions};

/// An image protocol and a snapshot of its output settings.
///
/// [`Protocol::from`] selects symbols. [`symbols`](Self::symbols) selects
/// symbols directly. Create a new protocol after the destination settings
/// change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Protocol {
    caps: Capabilities,
}

impl From<&Capabilities> for Protocol {
    fn from(caps: &Capabilities) -> Self {
        Self::symbols(caps)
    }
}

/// A prepared image.
///
/// [`Protocol::new_image`] encodes the pixels once. One image shows at
/// one position on a [`Screen`]. [`draw`](Self::draw) shows the image, and
/// [`clear`](Self::clear) removes its cells.
///
/// Both methods stage their commands in the screen. The next
/// [`Screen::render`] writes the commands before the cell changes. A move or
/// a clear blanks only the cells that still hold the image, so the
/// application's later changes to those cells stay. After the terminal loses
/// its graphics state, such as after a resume, clear the image and draw it
/// again.
#[derive(Debug)]
pub struct Image {
    protocol: Protocol,
    symbols: SymbolImage,
}

impl Image {
    /// The image size in cells.
    pub fn size(&self) -> Size {
        let cells = self.cells();
        Size::new(cells.width(), cells.height())
    }

    /// The protocol and output settings that prepared this image.
    pub fn protocol(&self) -> &Protocol {
        &self.protocol
    }

    /// Borrow the ordinary cells for composition or clipped copies.
    pub fn cells(&self) -> &Buffer {
        self.symbols.cells()
    }

    /// Show the image with its top-left cell at `at`.
    ///
    /// The screen clips cells outside its bounds.
    pub fn draw<W: Write>(
        &mut self,
        screen: &mut Screen<W>,
        at: impl Into<Position>,
    ) -> io::Result<()> {
        self.symbols.draw(screen, at)
    }

    /// Remove the image from the screen.
    ///
    /// An image that is not on the screen stays unchanged.
    pub fn clear<W: Write>(&mut self, screen: &mut Screen<W>) -> io::Result<()> {
        self.symbols.clear(screen)
    }
}

impl Protocol {
    /// Select text glyphs and colors with the output settings from `caps`.
    ///
    /// Any terminal can show symbols. [`ImageOptions::symbols`] selects the
    /// glyph families.
    pub fn symbols(caps: &Capabilities) -> Self {
        Self { caps: caps.clone() }
    }

    /// Prepare `image` as a block of `size` cells with this protocol.
    ///
    /// The image uses the captured cell size, color profile, and width policy.
    /// `image` and `options` stay unchanged. The application supplies decoded
    /// pixels and applies any file metadata. Supported CICP color spaces
    /// convert to sRGB before alpha compositing. Sources accept at most
    /// 16,777,216 pixels and 16,384 pixels per axis. Conversion and raster
    /// buffers share a 256 MiB budget.
    ///
    /// ```
    /// use image::{DynamicImage, Rgb, RgbImage};
    /// use uncurses::screen::Screen;
    /// use uncurses_images::{Capabilities, ImageOptions, Protocol};
    ///
    /// let pixels = DynamicImage::ImageRgb8(RgbImage::from_pixel(1, 1, Rgb([255, 0, 0])));
    /// let caps = Capabilities::default();
    /// let options = ImageOptions::default();
    /// let protocol = Protocol::from(&caps);
    /// let mut image = protocol.new_image(&pixels, (2, 1).into(), &options)?;
    ///
    /// let mut screen = Screen::new(Vec::new(), (8, 4));
    /// image.draw(&mut screen, (1, 1))?;
    /// screen.render()?;
    /// image.clear(&mut screen)?;
    /// screen.render()?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn new_image(
        &self,
        image: &DynamicImage,
        size: Size,
        options: &ImageOptions,
    ) -> io::Result<Image> {
        let source = Source::from_dynamic(image)?;
        Ok(Image {
            protocol: self.clone(),
            symbols: SymbolImage::new(&source, size, options, &self.caps)?,
        })
    }
}

/// Copy `cells` to `screen` at `at`, and blank the cells of the previous
/// position that still hold the image.
pub(crate) fn place<W: Write>(
    cells: &Buffer,
    screen: &mut Screen<W>,
    shown: &mut Option<Position>,
    at: Position,
) {
    if let Some(old) = shown.replace(at)
        && old != at
    {
        erase(cells, screen, old);
    }
    cells.draw(screen, at);
}

/// Blank the glyphs at `at` that still equal the glyphs of the image.
///
/// A wide glyph matches only when all of its visible columns match, and a
/// match blanks all of them. A resize can cut off the other columns.
pub(crate) fn erase<W: Write>(cells: &Buffer, screen: &mut Screen<W>, at: Position) {
    for y in 0..cells.height() {
        for x in 0..cells.width() {
            let Some(cell) = cells.cell(Position::new(x, y)) else {
                continue;
            };
            if cell.is_continuation() {
                continue;
            }
            let width = u16::from(cell.width());
            let (Some(sx), Some(sy)) = (at.x.checked_add(x), at.y.checked_add(y)) else {
                continue;
            };
            if sx.checked_add(width - 1).is_none() || x.checked_add(width - 1).is_none() {
                continue;
            }
            let matches = (0..width).all(|dx| {
                screen
                    .cell(Position::new(sx + dx, sy))
                    .is_none_or(|shown| Some(shown) == cells.cell(Position::new(x + dx, y)))
            });
            if matches {
                for dx in 0..width {
                    screen.set_cell(Position::new(sx + dx, sy), &Cell::BLANK);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ::image::{DynamicImage, Rgb, RgbImage};
    use uncurses::buffer::SurfaceMut;
    use uncurses::style::Style;
    use uncurses::text::TextSurface;

    use super::*;
    use crate::ImageOptions;

    #[test]
    fn symbols_capture_the_cell_size_color_profile_and_width_policy() {
        use uncurses::color::{Color, Profile};
        use uncurses::event::Event;
        use uncurses::text::{WidthMode, WidthPolicy};

        let pixels = DynamicImage::ImageRgb8(RgbImage::from_pixel(1, 1, Rgb([255, 0, 0])));
        let original = pixels.clone();
        let options = ImageOptions {
            symbols: "u2580-wide".parse().unwrap(),
            ..ImageOptions::default()
        };
        let mut caps = Capabilities::default();
        caps.record(&Event::CellPixelSize((8, 8).into()));
        let saved = caps.clone();
        let protocol = Protocol::from(&caps);
        assert_eq!(caps, saved);

        caps.record(&Event::CellPixelSize((8, 16).into()));
        caps.set_color_profile(Profile::Disabled);
        caps.set_width_policy(WidthPolicy::new(WidthMode::Wc, true));

        let image = protocol
            .new_image(&pixels, (1, 1).into(), &options)
            .unwrap();
        let cell = image.cells().cell((0, 0).into()).unwrap();
        assert_eq!(cell.style().fg, Some(Color::Rgb(255, 0, 0)));
        assert_eq!(cell.style().bg, Some(Color::Rgb(255, 0, 0)));
        assert_eq!(image.protocol(), &protocol);
        assert_eq!(pixels, original);
        assert!(
            Protocol::from(&caps)
                .new_image(&pixels, (1, 1).into(), &options)
                .is_err()
        );
    }

    #[test]
    fn move_and_clear_blank_only_cells_that_hold_the_image() {
        let source = DynamicImage::ImageRgb8(RgbImage::from_pixel(1, 1, Rgb([255, 0, 0])));
        let mut screen = Screen::new(Vec::new(), (8, 2));
        let options = ImageOptions::default();
        let caps = Capabilities::default();
        let mut image = Protocol::from(&caps)
            .new_image(&source, (2, 1).into(), &options)
            .unwrap();
        let blank = |screen: &Screen<Vec<u8>>, x| screen.cell((x, 0).into()) == Some(&Cell::BLANK);

        image.draw(&mut screen, (0, 0)).unwrap();
        screen.set_str((0, 0), "X", Style::default());
        image.draw(&mut screen, (4, 0)).unwrap();
        assert_eq!(screen.cell((0, 0).into()).unwrap().content(), "X");
        assert!(blank(&screen, 1));
        assert!(!blank(&screen, 4) && !blank(&screen, 5));

        screen.set_str((5, 0), "Y", Style::default());
        image.clear(&mut screen).unwrap();
        assert!(blank(&screen, 4));
        assert_eq!(screen.cell((5, 0).into()).unwrap().content(), "Y");
    }
    #[test]
    fn erase_compares_and_blanks_every_column_of_a_wide_glyph() {
        let red = Style::default().bg(uncurses::color::Color::Indexed(1));
        let mut cells = Buffer::new(2, 1);
        cells.set_cell(Position::new(0, 0), &Cell::new("中", 2).with_style(red));
        cells.set_cell(Position::new(1, 0), &Cell::CONTINUATION.with_style(red));
        let mut screen = Screen::new(Vec::new(), (4, 1));

        cells.draw(&mut screen, Position::new(0, 0));
        erase(&cells, &mut screen, Position::new(0, 0));
        assert_eq!(screen.cell((0, 0).into()), Some(&Cell::BLANK));
        assert_eq!(screen.cell((1, 0).into()), Some(&Cell::BLANK));

        // A replacement glyph with the same continuation stays intact.
        cells.draw(&mut screen, Position::new(0, 0));
        screen.set_str((0, 0), "日", red);
        let replaced = (
            screen.cell((0, 0).into()).cloned(),
            screen.cell((1, 0).into()).cloned(),
        );
        erase(&cells, &mut screen, Position::new(0, 0));
        assert_eq!(
            (
                screen.cell((0, 0).into()).cloned(),
                screen.cell((1, 0).into()).cloned()
            ),
            replaced
        );

        // A shrink that cuts the glyph leaves only its visible column to compare.
        cells.draw(&mut screen, Position::new(2, 0));
        screen.resize((3, 1));
        assert_eq!(screen.cell((2, 0).into()), cells.cell((0, 0).into()));
        erase(&cells, &mut screen, Position::new(2, 0));
        assert_eq!(screen.cell((2, 0).into()), Some(&Cell::BLANK));
    }
}
