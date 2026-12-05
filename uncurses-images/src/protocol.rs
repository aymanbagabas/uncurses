//! The image trait and shared cell placement.

use std::io::{self, Write};

use uncurses::buffer::{Buffer, Surface};
use uncurses::cell::Cell;
use uncurses::layout::{Position, Size};
use uncurses::screen::Screen;

/// A prepared terminal image with an application-supplied ID.
///
/// Each image type encodes its pixels once, when the application prepares
/// it. One handle shows the image at one position on a [`Screen`]:
///
/// - [`draw`](Self::draw) sends the pixels to the terminal on first use,
///   then copies the image cells to the screen. Call it for each frame that
///   shows the image. A draw at a new position moves the image.
/// - [`clear`](Self::clear) blanks the image cells on the screen and releases
///   the terminal resource. A later draw sends the pixels again.
///
/// Both methods stage their commands in the screen. The next
/// [`Screen::render`] writes the commands before the cell changes. A move or
/// a clear blanks only the cells that still hold the image, so the
/// application's later changes to those cells stay. After the terminal loses
/// its graphics state, such as after a resume, clear the image and draw it
/// again. Image types do no terminal I/O when they drop.
pub trait Image {
    /// The image ID that the application supplied.
    fn id(&self) -> u32;

    /// The image size in cells.
    fn size(&self) -> Size;

    /// Show the image with its top-left cell at `at`.
    ///
    /// The screen clips cells outside its bounds.
    fn draw<W: Write>(&mut self, screen: &mut Screen<W>, at: impl Into<Position>)
    -> io::Result<()>;

    /// Remove the image from the screen and release its terminal resource.
    ///
    /// An image that is not on the screen stays unchanged.
    fn clear<W: Write>(&mut self, screen: &mut Screen<W>) -> io::Result<()>;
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
    use uncurses::color::Profile;
    use uncurses::style::Style;
    use uncurses::text::TextSurface;

    use super::*;
    use crate::{ImageOptions, SymbolImage};

    #[test]
    fn move_and_clear_blank_only_cells_that_hold_the_image() {
        let source = DynamicImage::ImageRgb8(RgbImage::from_pixel(1, 1, Rgb([255, 0, 0])));
        let mut screen = Screen::new(Vec::new(), (8, 2));
        screen.set_color_profile(Profile::TrueColor);
        let options = ImageOptions::default();
        let mut image = SymbolImage::new(1, &source, (2, 1).into(), &options, &screen).unwrap();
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
