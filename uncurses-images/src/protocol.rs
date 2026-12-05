//! The image trait and capability-based protocol selection.

use std::io::{self, Write};

use ::image::DynamicImage;
use uncurses::buffer::{Buffer, Surface};
use uncurses::cell::Cell;
use uncurses::color::Profile;
use uncurses::layout::{Position, Size};
use uncurses::screen::Screen;
use uncurses::text::{TextSurface, WidthMode};

use crate::image::Source;
use crate::protocols::kitty_placeholders::{self, PlaceholderImage};
use crate::{Capabilities, ImageOptions, SymbolImage};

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

/// An image that [`Protocol::image`] prepared with the selected type.
#[derive(Debug)]
#[non_exhaustive]
pub enum AnyImage {
    /// Text symbols. Any terminal can show them.
    Symbols(SymbolImage),
    /// Kitty Unicode placeholders.
    KittyPlaceholders(PlaceholderImage),
}

impl Image for AnyImage {
    fn id(&self) -> u32 {
        match self {
            Self::Symbols(image) => image.id(),
            Self::KittyPlaceholders(image) => image.id(),
        }
    }

    fn size(&self) -> Size {
        match self {
            Self::Symbols(image) => image.size(),
            Self::KittyPlaceholders(image) => image.size(),
        }
    }

    fn draw<W: Write>(
        &mut self,
        screen: &mut Screen<W>,
        at: impl Into<Position>,
    ) -> io::Result<()> {
        match self {
            Self::Symbols(image) => image.draw(screen, at),
            Self::KittyPlaceholders(image) => image.draw(screen, at),
        }
    }

    fn clear<W: Write>(&mut self, screen: &mut Screen<W>) -> io::Result<()> {
        match self {
            Self::Symbols(image) => image.clear(screen),
            Self::KittyPlaceholders(image) => image.clear(screen),
        }
    }
}

/// Image output for one terminal, selected from its capabilities.
///
/// One protocol prepares any number of images. It selects the image type
/// for each image from the terminal capabilities, the color profile, and
/// the image size. Create a new protocol after the capabilities or the
/// color and width settings change, for example after a new cell size
/// report.
///
/// ```
/// use image::{DynamicImage, Rgb, RgbImage};
/// use uncurses::{color::Profile, screen::Screen};
/// use uncurses_images::{AnyImage, Capabilities, Image, ImageOptions, Protocol};
///
/// let source = DynamicImage::ImageRgb8(RgbImage::from_pixel(1, 1, Rgb([255, 0, 0])));
/// let mut screen = Screen::new(Vec::new(), (8, 4));
/// screen.set_color_profile(Profile::TrueColor);
/// let protocol = Protocol::from_screen(&Capabilities::default(), &screen);
/// let mut image = protocol.image(1, &source, (2, 1).into(), &ImageOptions::default())?;
/// assert!(matches!(image, AnyImage::Symbols(_)));
/// image.draw(&mut screen, (1, 1))?;
/// screen.render()?;
/// image.clear(&mut screen)?;
/// screen.render()?;
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Protocol {
    kitty_graphics: bool,
    tmux: bool,
    cell_pixels: Size,
    profile: Profile,
    width_mode: WidthMode,
    eaw_wide: bool,
}

impl Protocol {
    /// Snapshot the terminal settings that select and encode images.
    ///
    /// The protocol keeps the Kitty graphics reply, the cell size, and the
    /// multiplexer from `caps`. `profile` is the output color profile.
    /// `width_mode` and `eaw_wide` are the text-width policy of the
    /// destination. Obtain them from its
    /// [`TextSurface`](uncurses::text::TextSurface) implementation.
    pub fn new(
        caps: &Capabilities,
        profile: Profile,
        width_mode: WidthMode,
        eaw_wide: bool,
    ) -> Self {
        Self {
            kitty_graphics: caps.kitty_graphics(),
            tmux: caps.tmux(),
            cell_pixels: caps.cell_pixels(),
            profile,
            width_mode,
            eaw_wide,
        }
    }

    /// Snapshot the terminal settings with the color profile and the
    /// text-width policy of `screen`.
    ///
    /// The protocol retains neither argument.
    pub fn from_screen<W: Write>(caps: &Capabilities, screen: &Screen<W>) -> Self {
        Self::new(
            caps,
            screen.color_profile(),
            screen.width_mode(),
            screen.eaw_wide(),
        )
    }

    /// Prepare `image` with the most suitable type for the terminal.
    ///
    /// Kitty placeholders need a Kitty graphics reply, a true-color screen,
    /// and at most 297 cells on each axis. They use the probed cell size
    /// and a nonzero `id`. Otherwise, this method prepares symbols.
    /// In tmux, Kitty commands use passthrough. Enable `allow-passthrough`.
    /// `image` and `options` stay unchanged.
    pub fn image(
        &self,
        id: u32,
        image: &DynamicImage,
        size: Size,
        options: &ImageOptions,
    ) -> io::Result<AnyImage> {
        let source = Source::from_dynamic(image)?;
        if self.placeholders(self.profile, size) {
            PlaceholderImage::from_source(id, &source, size, self.cell_pixels, options, self.tmux)
                .map(AnyImage::KittyPlaceholders)
        } else {
            SymbolImage::from_source(
                id,
                &source,
                size,
                options,
                self.profile,
                self.width_mode,
                self.eaw_wide,
            )
            .map(AnyImage::Symbols)
        }
    }

    fn placeholders(&self, profile: Profile, size: Size) -> bool {
        self.kitty_graphics && profile == Profile::TrueColor && kitty_placeholders::fits(size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uncurses::buffer::SurfaceMut;
    use uncurses::event::Event;
    use uncurses::style::Style;
    use uncurses::terminal::{EnvList, Winsize};

    fn kitty(env: &[(&str, &str)]) -> Capabilities {
        let probe = crate::Probe::new(
            &EnvList::from_pairs(env.iter().copied()),
            Winsize::default(),
        );
        let mut caps = probe.query_capabilities(&mut Vec::new(), false).unwrap();
        caps.record(&Event::KittyGraphics {
            options: vec![("i".into(), "31".into())],
            payload: b"OK".to_vec(),
        });
        caps
    }

    fn source() -> DynamicImage {
        DynamicImage::ImageRgb8(::image::RgbImage::from_pixel(
            1,
            1,
            ::image::Rgb([255, 0, 0]),
        ))
    }

    fn screen(profile: Profile) -> Screen<Vec<u8>> {
        let mut screen = Screen::new(Vec::new(), (8, 4));
        screen.set_color_profile(profile);
        screen
    }

    #[test]
    fn selection_needs_a_kitty_reply_true_color_and_a_fitting_size() {
        let screen = screen(Profile::Ansi256);
        let kitty = Protocol::from_screen(&kitty(&[]), &screen);
        let none = Protocol::new(
            &Capabilities::default(),
            Profile::Ansi256,
            WidthMode::default(),
            false,
        );
        assert_eq!(
            none,
            Protocol::from_screen(&Capabilities::default(), &screen)
        );
        let true_color = Profile::TrueColor;
        assert!(kitty.placeholders(true_color, Size::new(297, 297)));
        assert!(!none.placeholders(true_color, Size::new(1, 1)));
        assert!(!kitty.placeholders(true_color, Size::new(298, 1)));
        assert!(!kitty.placeholders(true_color, Size::new(1, 298)));
        for profile in [
            Profile::Disabled,
            Profile::Ascii,
            Profile::Ansi,
            Profile::Ansi256,
        ] {
            assert!(!kitty.placeholders(profile, Size::new(1, 1)));
        }
        let image = kitty.image(1, &source(), (2, 1).into(), &ImageOptions::default());
        assert!(matches!(image, Ok(AnyImage::Symbols(_))));
    }

    #[test]
    fn one_protocol_prepares_several_images_with_their_own_ids() {
        let mut screen = screen(Profile::TrueColor);
        let protocol = Protocol::from_screen(&kitty(&[]), &screen);
        let options = ImageOptions::default();
        let mut small = protocol
            .image(1, &source(), (2, 1).into(), &options)
            .unwrap();
        let mut large = protocol
            .image(2, &source(), (298, 1).into(), &options)
            .unwrap();
        assert!(matches!(small, AnyImage::KittyPlaceholders(_)));
        assert!(matches!(large, AnyImage::Symbols(_)));
        assert_eq!((small.id(), small.size()), (1, Size::new(2, 1)));
        assert_eq!((large.id(), large.size()), (2, Size::new(298, 1)));

        small.draw(&mut screen, (0, 0)).unwrap();
        large.draw(&mut screen, (0, 1)).unwrap();
        screen.render().unwrap();
        let output = String::from_utf8_lossy(screen.writer()).into_owned();
        assert_eq!(output.matches("a=t,").count(), 1);
        assert!(output.find("a=t,").unwrap() < output.find('\u{10eeee}').unwrap());
        assert!(output.contains('\u{10eeee}'));

        screen.writer_mut().clear();
        small.clear(&mut screen).unwrap();
        large.clear(&mut screen).unwrap();
        screen.flush().unwrap();
        assert_eq!(screen.writer().as_slice(), b"\x1b_Ga=d,d=I,i=1,q=2\x1b\\");
    }

    #[test]
    fn move_and_clear_blank_only_cells_that_hold_the_image() {
        let mut screen = screen(Profile::TrueColor);
        let options = ImageOptions::default();
        let mut image = SymbolImage::new(1, &source(), (2, 1).into(), &options, &screen).unwrap();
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
    fn draw_uploads_once_and_clear_releases_only_image_cells() {
        let mut screen = screen(Profile::TrueColor);
        let protocol = Protocol::from_screen(&kitty(&[]), &screen);
        let mut image = protocol
            .image(3, &source(), (2, 1).into(), &ImageOptions::default())
            .unwrap();
        let uploads = |screen: &mut Screen<Vec<u8>>| {
            screen.render().unwrap();
            let output = String::from_utf8_lossy(screen.writer()).into_owned();
            screen.writer_mut().clear();
            (
                output.matches("a=t,").count(),
                output.matches("a=d,").count(),
            )
        };
        let blank = |screen: &Screen<Vec<u8>>, x| screen.cell((x, 0).into()) == Some(&Cell::BLANK);

        image.draw(&mut screen, (0, 0)).unwrap();
        image.draw(&mut screen, (0, 0)).unwrap();
        assert_eq!(uploads(&mut screen), (1, 0));

        // The move keeps the application's change at the old position.
        screen.set_str((0, 0), "X", Style::default());
        image.draw(&mut screen, (4, 0)).unwrap();
        assert_eq!(uploads(&mut screen), (0, 0));
        assert_eq!(screen.cell((0, 0).into()).unwrap().content(), "X");
        assert!(blank(&screen, 1));
        assert!(!blank(&screen, 4));

        image.clear(&mut screen).unwrap();
        image.clear(&mut screen).unwrap();
        assert_eq!(uploads(&mut screen), (0, 1));
        assert!(blank(&screen, 4) && blank(&screen, 5));

        image.draw(&mut screen, (4, 0)).unwrap();
        assert_eq!(uploads(&mut screen), (1, 0));
    }

    #[test]
    fn tmux_wraps_commands_and_keeps_coordinates() {
        let mut screen = screen(Profile::TrueColor);
        screen.set_grapheme_clusters(true);
        let protocol = Protocol::from_screen(&kitty(&[("TMUX", "session")]), &screen);
        let mut image = protocol
            .image(5, &source(), (3, 1).into(), &ImageOptions::default())
            .unwrap();
        let AnyImage::KittyPlaceholders(placeholders) = &image else {
            panic!("expected Kitty placeholders");
        };
        let expected = (0..3)
            .map(|x| placeholders.cells().cell((x, 0).into()).unwrap().content())
            .collect::<String>();
        image.draw(&mut screen, (1, 1)).unwrap();
        screen.render().unwrap();
        assert!(screen.writer().starts_with(b"\x1bPtmux;\x1b\x1b_G"));
        assert!(String::from_utf8_lossy(screen.writer()).contains(&expected));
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
