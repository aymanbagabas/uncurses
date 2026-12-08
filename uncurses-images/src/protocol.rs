//! Image protocols and the renderer that manages images on one screen.

use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::atomic::{AtomicU32, Ordering};

use ::image::DynamicImage;
use uncurses::buffer::{Surface, SurfaceMut};
use uncurses::layout::{Position, Rect, Size};
use uncurses::screen::Screen;
use uncurses::text::TextSurface;

use crate::image::Source;
use crate::protocols::symbols::SymbolImage;
use crate::{Capabilities, ImageOptions};

/// A protocol for rendering images.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// Text glyphs and colors. Any terminal can show symbols.
    Symbols,
}

/// The identity of one image placement owned by a renderer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageId(u32);

#[derive(Clone, Copy, Debug)]
struct Placement {
    at: Position,
    size: Size,
}

/// Manage images on one screen.
///
/// `draw` places an image in the screen buffer. `delete` clears one placement.
/// `Screen::render` sends the resulting frame.
///
/// ```
/// use image::{DynamicImage, Rgb, RgbImage};
/// use uncurses::screen::Screen;
/// use uncurses_images::{Capabilities, ImageOptions, Renderer};
///
/// let pixels = DynamicImage::ImageRgb8(RgbImage::from_pixel(1, 1, Rgb([255, 0, 0])));
/// let mut renderer = Renderer::new(&Capabilities::default());
/// let mut screen = Screen::new(Vec::new(), (8, 4));
/// let id = renderer.draw(&mut screen, &pixels, (2, 1).into(), (1, 1), &ImageOptions::default())?;
/// screen.render()?;
/// renderer.delete(&mut screen, id)?;
/// screen.render()?;
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Debug)]
pub struct Renderer {
    protocol: Protocol,
    placements: HashMap<ImageId, Placement>,
}

impl Renderer {
    /// Select a protocol from the queried terminal capabilities.
    pub fn new(_caps: &Capabilities) -> Self {
        Self::with_protocol(Protocol::Symbols)
    }

    /// Use `protocol` for images drawn by this renderer.
    pub fn with_protocol(protocol: Protocol) -> Self {
        Self {
            protocol,
            placements: HashMap::new(),
        }
    }

    /// The protocol used by this renderer.
    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// Draw `pixels` in an area of `size` cells, with its top-left cell at `at`.
    ///
    /// The cell pixel size comes from `options`. Color and text-width settings
    /// come from `screen`. The screen clips cells outside its bounds.
    pub fn draw<W: Write>(
        &mut self,
        screen: &mut Screen<W>,
        pixels: &DynamicImage,
        size: Size,
        at: impl Into<Position>,
        options: &ImageOptions,
    ) -> io::Result<ImageId> {
        let source = Source::from_dynamic(pixels)?;
        let image = match self.protocol {
            Protocol::Symbols => SymbolImage::new(
                &source,
                size,
                options,
                options.cell_pixels,
                screen.color_profile(),
                screen.width_policy(),
            )?,
        };
        let at = at.into();
        let id = next_image_id()?;
        image.cells().draw(screen, at);
        self.placements.insert(
            id,
            Placement {
                at,
                size: Size::new(image.cells().width(), image.cells().height()),
            },
        );
        Ok(id)
    }

    /// Delete one image placement and clear its cells.
    ///
    /// An ID that this renderer does not own has no effect.
    pub fn delete<W: Write>(&mut self, screen: &mut Screen<W>, id: ImageId) -> io::Result<()> {
        if let Some(placement) = self.placements.remove(&id) {
            screen.clear_rect(Rect::new(
                placement.at.x,
                placement.at.y,
                placement.size.width,
                placement.size.height,
            ));
        }
        Ok(())
    }

    /// Delete every image placement owned by this renderer.
    pub fn delete_all<W: Write>(&mut self, screen: &mut Screen<W>) -> io::Result<()> {
        for (_, placement) in self.placements.drain() {
            screen.clear_rect(Rect::new(
                placement.at.x,
                placement.at.y,
                placement.size.width,
                placement.size.height,
            ));
        }
        Ok(())
    }
}

fn next_image_id() -> io::Result<ImageId> {
    static NEXT_ID: AtomicU32 = AtomicU32::new(1);
    loop {
        let id = NEXT_ID.load(Ordering::Relaxed);
        let next = id
            .checked_add(1)
            .ok_or_else(|| io::Error::other("image ID space exhausted"))?;
        if NEXT_ID
            .compare_exchange_weak(id, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            return Ok(ImageId(id));
        }
    }
}

#[cfg(test)]
mod tests {
    use ::image::{DynamicImage, Rgb, RgbImage};
    use uncurses::buffer::Surface;
    use uncurses::cell::Cell;
    use uncurses::color::Profile;

    use super::*;

    fn pixels() -> DynamicImage {
        DynamicImage::ImageRgb8(RgbImage::from_pixel(1, 1, Rgb([255, 0, 0])))
    }

    #[test]
    fn draw_uses_current_screen_settings_and_option_cell_size() {
        let mut screen = Screen::new(Vec::new(), (8, 1));
        screen.set_color_profile(Profile::TrueColor);
        let mut renderer = Renderer::new(&Capabilities::default());
        let options = ImageOptions {
            cell_pixels: (8, 8).into(),
            symbols: "u2580-wide".parse().unwrap(),
            ..ImageOptions::default()
        };

        let id = renderer
            .draw(&mut screen, &pixels(), (1, 1).into(), (0, 0), &options)
            .unwrap();
        let cell = screen.cell((0, 0).into()).unwrap();
        assert_eq!(cell.style().fg, cell.style().bg);
        assert!(renderer.placements.contains_key(&id));
    }

    #[test]
    fn delete_clears_only_the_owned_placement() {
        let mut screen = Screen::new(Vec::new(), (8, 1));
        let mut renderer = Renderer::new(&Capabilities::default());
        let id = renderer
            .draw(
                &mut screen,
                &pixels(),
                (2, 1).into(),
                (1, 0),
                &ImageOptions::default(),
            )
            .unwrap();
        assert_ne!(screen.cell((1, 0).into()), Some(&Cell::BLANK));

        renderer.delete(&mut screen, id).unwrap();
        assert_eq!(screen.cell((1, 0).into()), Some(&Cell::BLANK));
        assert_eq!(screen.cell((0, 0).into()), Some(&Cell::BLANK));
        assert!(renderer.delete(&mut screen, id).is_ok());
    }

    #[test]
    fn delete_all_clears_every_placement() {
        let mut screen = Screen::new(Vec::new(), (8, 1));
        let mut renderer = Renderer::new(&Capabilities::default());
        for x in [0, 4] {
            renderer
                .draw(
                    &mut screen,
                    &pixels(),
                    (2, 1).into(),
                    (x, 0),
                    &ImageOptions::default(),
                )
                .unwrap();
        }

        renderer.delete_all(&mut screen).unwrap();
        for x in [0, 1, 4, 5] {
            assert_eq!(screen.cell((x, 0).into()), Some(&Cell::BLANK));
        }
    }

    #[test]
    fn image_ids_are_unique_across_renderers() {
        let mut screen = Screen::new(Vec::new(), (8, 1));
        let mut first = Renderer::new(&Capabilities::default());
        let mut second = Renderer::new(&Capabilities::default());
        let first_id = first
            .draw(
                &mut screen,
                &pixels(),
                (1, 1).into(),
                (0, 0),
                &ImageOptions::default(),
            )
            .unwrap();
        let second_id = second
            .draw(
                &mut screen,
                &pixels(),
                (1, 1).into(),
                (2, 0),
                &ImageOptions::default(),
            )
            .unwrap();
        assert_ne!(first_id, second_id);

        first.delete(&mut screen, second_id).unwrap();
        assert_ne!(screen.cell((2, 0).into()), Some(&Cell::BLANK));
    }
}
