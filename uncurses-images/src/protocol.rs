//! Image protocols and the renderer that manages images on one screen.

use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::atomic::{AtomicU32, Ordering};

use ::image::DynamicImage;
use uncurses::buffer::{Buffer, Surface, SurfaceMut};
use uncurses::color::Profile;
use uncurses::layout::{Position, Rect, Size};
use uncurses::screen::Screen;
use uncurses::text::TextSurface;

use crate::image::Source;
use crate::protocols::kitty::{self, Passthrough};
use crate::protocols::kitty_placeholders::{self, PlaceholderImage};
use crate::protocols::symbols::SymbolImage;
use crate::{Capabilities, ImageOptions, invalid};

/// A protocol for rendering images.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Protocol {
    /// Text glyphs and colors. Any terminal can show symbols.
    Symbols,
    /// Kitty Unicode placeholders in ordinary cells.
    KittyPlaceholders(KittyPlaceholders),
}

/// Kitty placeholder settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KittyPlaceholders {
    passthrough: Passthrough,
}

impl KittyPlaceholders {
    /// Use `passthrough` to reach Kitty through a multiplexer.
    pub fn new(passthrough: Passthrough) -> Self {
        Self { passthrough }
    }
}

/// The identity of one image placement owned by a renderer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageId(u32);

#[derive(Clone, Debug)]
struct Placement {
    at: Position,
    cells: Buffer,
    kitty: Option<(u32, Passthrough)>,
}

/// Manage images on one screen.
///
/// `draw` places an image in the screen buffer and returns its identity.
/// `delete` clears that placement. `Screen::render` sends the resulting frame.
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
    automatic: bool,
    placements: HashMap<ImageId, Placement>,
}

impl Renderer {
    /// Select a protocol from the queried terminal capabilities.
    ///
    /// Kitty placeholders are selected after a `U=1` reply, except inside
    /// GNU Screen, which does not keep placeholder cells intact. Each draw
    /// uses symbols when placeholders cannot show that image: the screen
    /// output is not true color, or the size exceeds 297 cells on an axis.
    pub fn new(caps: &Capabilities) -> Self {
        let protocol = if caps.kitty_placeholders() && caps.passthrough() != Passthrough::Screen {
            Protocol::KittyPlaceholders(KittyPlaceholders::new(caps.passthrough()))
        } else {
            Protocol::Symbols
        };
        Self {
            automatic: true,
            ..Self::with_protocol(protocol)
        }
    }

    /// Use `protocol` for every image drawn by this renderer.
    ///
    /// A draw that `protocol` cannot show returns an error.
    pub fn with_protocol(protocol: Protocol) -> Self {
        Self {
            protocol,
            automatic: false,
            placements: HashMap::new(),
        }
    }

    /// The protocol used by this renderer.
    pub fn protocol(&self) -> &Protocol {
        &self.protocol
    }

    /// Draw `pixels` in an area of `size` cells, with its top-left cell at `at`.
    ///
    /// The cell pixel size comes from `options`. Color and text-width settings
    /// come from `screen`. The screen clips cells outside its bounds.
    ///
    /// Kitty uploads are staged before the placeholder cells. All terminal
    /// output is committed by [`Screen::render`]. Kitty placeholders need
    /// true-color screen output and at most 297 cells on each axis. A
    /// renderer from [`Renderer::new`] uses symbols for other draws. A
    /// renderer from [`Renderer::with_protocol`] returns an input error.
    pub fn draw<W: Write>(
        &mut self,
        screen: &mut Screen<W>,
        pixels: &DynamicImage,
        size: Size,
        at: impl Into<Position>,
        options: &ImageOptions,
    ) -> io::Result<ImageId> {
        let source = Source::from_dynamic(pixels)?;
        let at = at.into();
        let id = next_image_id()?;
        let protocol = match &self.protocol {
            Protocol::KittyPlaceholders(_)
                if self.automatic
                    && (screen.color_profile() != Profile::TrueColor
                        || !kitty_placeholders::fits(size)) =>
            {
                &Protocol::Symbols
            }
            protocol => protocol,
        };
        let (cells, kitty) = match protocol {
            Protocol::Symbols => {
                let image = SymbolImage::new(
                    &source,
                    size,
                    options,
                    options.cell_pixels,
                    screen.color_profile(),
                    screen.width_policy(),
                )?;
                image.cells().draw(screen, at);
                (image.cells().clone(), None)
            }
            Protocol::KittyPlaceholders(settings) => {
                if screen.color_profile() != Profile::TrueColor {
                    return Err(invalid("Kitty placeholders need true-color screen output"));
                }
                let image = PlaceholderImage::new(&source, size, options, settings.passthrough)?;
                screen.write_all(image.upload())?;
                image.cells().draw(screen, at);
                (
                    image.cells().clone(),
                    Some((image.id(), image.passthrough())),
                )
            }
        };

        self.placements.insert(id, Placement { at, cells, kitty });
        Ok(id)
    }

    /// Delete one image placement and clear its visible cells.
    ///
    /// Only glyphs whose visible cells still match the drawn image are cleared.
    /// Text or images drawn over the placement stay on the screen. An ID that
    /// this renderer does not own has no effect.
    pub fn delete<W: Write>(&mut self, screen: &mut Screen<W>, id: ImageId) -> io::Result<()> {
        let Some(placement) = self.placements.get(&id) else {
            return Ok(());
        };
        if let Some((kitty_id, passthrough)) = placement.kitty {
            screen.stage_after_diff(&passthrough.wrap(&kitty::delete_resource(kitty_id))?);
        }
        placement.erase(screen);
        self.placements.remove(&id);
        Ok(())
    }

    /// Delete every image placement owned by this renderer.
    ///
    /// Each placement is cleared as [`Renderer::delete`] describes.
    pub fn delete_all<W: Write>(&mut self, screen: &mut Screen<W>) -> io::Result<()> {
        let mut commands = Vec::new();
        for placement in self.placements.values() {
            if let Some((kitty_id, passthrough)) = placement.kitty {
                commands.extend_from_slice(&passthrough.wrap(&kitty::delete_resource(kitty_id))?);
            }
        }
        screen.stage_after_diff(&commands);
        for (_, placement) in self.placements.drain() {
            placement.erase(screen);
        }
        Ok(())
    }
}

impl Placement {
    /// Clear each visible glyph footprint that still shows this placement.
    fn erase<W: Write>(&self, screen: &mut Screen<W>) {
        for y in 0..self.cells.height() {
            let mut x = 0;
            while x < self.cells.width() {
                let width = self
                    .cells
                    .cell(Position::new(x, y))
                    .map_or(1, |cell| u16::from(cell.width().max(1)));
                let at = self
                    .at
                    .x
                    .checked_add(x)
                    .zip(self.at.y.checked_add(y))
                    .map(|(x, y)| Position::new(x, y));
                if let Some(at) = at
                    && at.x < screen.size().width
                    && at.y < screen.size().height
                    && (0..width.min(screen.size().width - at.x)).all(|dx| {
                        let drawn = self.cells.cell(Position::new(x + dx, y));
                        drawn.is_some()
                            && at
                                .x
                                .checked_add(dx)
                                .is_some_and(|sx| screen.cell(Position::new(sx, at.y)) == drawn)
                    })
                {
                    screen.clear_rect(Rect::new(at.x, at.y, width, 1));
                }
                x = x.saturating_add(width);
            }
        }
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
    use super::*;
    use ::image::{Rgb, RgbImage};
    use uncurses::buffer::Surface;
    use uncurses::cell::Cell;
    use uncurses::color::{Color, Profile};
    use uncurses::event::Event;
    use uncurses::terminal::{EnvList, Winsize};

    fn source() -> DynamicImage {
        DynamicImage::ImageRgb8(RgbImage::from_pixel(1, 1, Rgb([255, 0, 0])))
    }

    fn capabilities(env: &[(&str, &str)], reply: &[(&str, &str)]) -> Capabilities {
        let probe = crate::Probe::new(
            &EnvList::from_pairs(env.iter().copied()),
            Winsize::default(),
        );
        let mut caps = probe.query_capabilities(&mut Vec::new(), false).unwrap();
        caps.record(&Event::KittyGraphics {
            options: std::iter::once(("i".to_owned(), "31".to_owned()))
                .chain(
                    reply
                        .iter()
                        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned())),
                )
                .collect(),
            payload: b"OK".to_vec(),
        });
        caps
    }

    fn screen() -> Screen<Vec<u8>> {
        let mut screen = Screen::new(Vec::new(), (8, 4));
        screen.set_color_profile(Profile::TrueColor);
        screen
    }

    fn command_counts(screen: &mut Screen<Vec<u8>>) -> (usize, usize) {
        screen.render().unwrap();
        let output = String::from_utf8_lossy(screen.writer()).into_owned();
        screen.writer_mut().clear();
        (
            output.matches("a=t,").count(),
            output.matches("a=d,").count(),
        )
    }

    #[test]
    fn draw_uses_current_screen_settings_and_option_cell_size() {
        let mut screen = screen();
        let mut renderer = Renderer::new(&Capabilities::default());
        let options = ImageOptions {
            cell_pixels: (8, 8).into(),
            symbols: "u2580-wide".parse().unwrap(),
            ..ImageOptions::default()
        };
        renderer
            .draw(&mut screen, &source(), (1, 1).into(), (0, 0), &options)
            .unwrap();
        let style = screen.cell((0, 0).into()).unwrap().style();
        let red = Some(Color::Rgb(255, 0, 0));
        assert_eq!((style.fg, style.bg), (red, red));
    }

    #[test]
    fn renderer_selects_placeholders_only_when_the_query_returns_u_one() {
        let no_kitty = Capabilities::default();
        assert_eq!(Renderer::new(&no_kitty).protocol(), &Protocol::Symbols);
        let native_only = capabilities(&[], &[("e", "T")]);
        assert!(native_only.kitty_graphics());
        assert!(!native_only.kitty_placeholders());
        assert_eq!(Renderer::new(&native_only).protocol(), &Protocol::Symbols);
        let placeholders = capabilities(&[], &[("e", "T"), ("U", "1")]);
        assert!(placeholders.kitty_graphics());
        assert!(placeholders.kitty_placeholders());
        assert!(matches!(
            Renderer::new(&placeholders).protocol(),
            Protocol::KittyPlaceholders(_)
        ));
        let tmux = capabilities(&[("TMUX", "session")], &[("e", "T"), ("U", "1")]);
        assert_eq!(
            Renderer::new(&tmux).protocol(),
            &Protocol::KittyPlaceholders(KittyPlaceholders::new(Passthrough::Tmux))
        );
        let gnu_screen = capabilities(&[("STY", "1.pts")], &[("e", "T"), ("U", "1")]);
        assert!(gnu_screen.kitty_placeholders());
        assert_eq!(Renderer::new(&gnu_screen).protocol(), &Protocol::Symbols);
    }

    #[test]
    fn delete_keeps_cells_drawn_over_the_placement() {
        let mut screen = Screen::new(Vec::new(), (8, 1));
        let mut renderer = Renderer::new(&Capabilities::default());
        let id = renderer
            .draw(
                &mut screen,
                &source(),
                (3, 1).into(),
                (0, 0),
                &ImageOptions::default(),
            )
            .unwrap();
        let text = Cell::new("X", 1);
        screen.set_cell((1, 0), &text);

        renderer.delete(&mut screen, id).unwrap();
        assert_eq!(screen.cell((0, 0).into()), Some(&Cell::BLANK));
        assert_eq!(screen.cell((1, 0).into()), Some(&text));
        assert_eq!(screen.cell((2, 0).into()), Some(&Cell::BLANK));
    }

    #[test]
    fn delete_clears_a_wide_image_glyph_after_screen_resize() {
        for delete_all in [false, true] {
            for (grow, replaced) in [(false, false), (false, true), (true, false), (true, true)] {
                let mut screen = Screen::new(Vec::new(), (2, 1));
                screen.set_color_profile(Profile::TrueColor);
                let mut renderer = Renderer::new(&Capabilities::default());
                let options = ImageOptions {
                    symbols: crate::SymbolSet::WIDE,
                    ..ImageOptions::default()
                };
                let id = renderer
                    .draw(&mut screen, &source(), (2, 1).into(), (0, 0), &options)
                    .unwrap();
                assert_eq!(screen.cell((0, 0).into()).unwrap().width(), 2);
                assert!(screen.cell((1, 0).into()).unwrap().is_continuation());

                screen.resize((1, 1));
                assert_eq!(screen.cell((0, 0).into()).unwrap().width(), 2);
                if grow {
                    screen.resize((2, 1));
                    assert!(screen.cell((1, 0).into()).unwrap().is_continuation());
                }
                let text = Cell::new("X", 1);
                let edge = (u16::from(grow), 0);
                if replaced {
                    screen.set_cell(edge, &text);
                }
                if delete_all {
                    renderer.delete_all(&mut screen).unwrap();
                } else {
                    renderer.delete(&mut screen, id).unwrap();
                }
                let expected = if replaced { &text } else { &Cell::BLANK };
                assert_eq!(screen.cell(edge.into()), Some(expected));
                if grow {
                    let primary = screen.cell((0, 0).into()).unwrap();
                    if replaced {
                        assert!(primary.is_blank());
                    } else {
                        assert_eq!(primary, &Cell::BLANK);
                    }
                }
            }
        }
    }

    #[test]
    fn delete_all_clears_every_placement() {
        let mut screen = Screen::new(Vec::new(), (8, 1));
        let mut renderer = Renderer::new(&Capabilities::default());
        for x in [0, 4] {
            renderer
                .draw(
                    &mut screen,
                    &source(),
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
    fn automatic_placeholders_use_symbols_when_they_cannot_show_the_image() {
        let caps = capabilities(&[], &[("e", "T"), ("U", "1")]);
        let mut ansi = Screen::new(Vec::new(), (8, 4));
        ansi.set_color_profile(Profile::Ansi256);
        let mut wide = screen();
        for (screen, size) in [(&mut ansi, (2, 1)), (&mut wide, (298, 1))] {
            let mut renderer = Renderer::new(&caps);
            let id = renderer
                .draw(
                    screen,
                    &source(),
                    size.into(),
                    (0, 0),
                    &ImageOptions::default(),
                )
                .unwrap();
            assert_eq!(command_counts(screen), (0, 0));
            assert_ne!(screen.cell((0, 0).into()), Some(&Cell::BLANK));
            renderer.delete(screen, id).unwrap();
            assert_eq!(command_counts(screen), (0, 0));
        }
    }

    #[test]
    fn drawing_and_deleting_a_placeholder_queues_owned_commands() {
        let mut screen = screen();
        let mut renderer = Renderer::new(&capabilities(&[], &[("e", "T"), ("U", "1")]));
        let id = renderer
            .draw(
                &mut screen,
                &source(),
                (2, 1).into(),
                (1, 1),
                &ImageOptions::default(),
            )
            .unwrap();
        assert_ne!(screen.cell((1, 1).into()), Some(&Cell::BLANK));
        assert_eq!(command_counts(&mut screen), (1, 0));

        renderer.delete(&mut screen, id).unwrap();
        assert_eq!(screen.cell((1, 1).into()), Some(&Cell::BLANK));
        assert_eq!(command_counts(&mut screen), (0, 1));
        renderer.delete(&mut screen, id).unwrap();
        assert_eq!(command_counts(&mut screen), (0, 0));
    }

    #[test]
    fn placeholder_deletion_follows_the_cell_diff_inside_the_sync_frame() {
        let caps = capabilities(&[], &[("U", "1")]);
        let mut screen = screen();
        screen.set_synchronized_output(true);
        let mut renderer = Renderer::new(&caps);
        let mut replacement = Renderer::new(&caps);
        let draw = |renderer: &mut Renderer, screen: &mut Screen<Vec<u8>>| {
            renderer
                .draw(
                    screen,
                    &source(),
                    (2, 1).into(),
                    (1, 1),
                    &ImageOptions::default(),
                )
                .unwrap()
        };
        let first = draw(&mut renderer, &mut screen);
        screen.render().unwrap();
        screen.writer_mut().clear();

        renderer.delete(&mut screen, first).unwrap();
        draw(&mut renderer, &mut screen);
        screen.render().unwrap();
        let output = String::from_utf8_lossy(screen.writer());
        let upload = output.find("\x1b_Ga=t,").unwrap();
        let begin = output.find("\x1b[?2026h").unwrap();
        let glyph = output.find('\u{10eeee}').unwrap();
        let delete = output.find("\x1b_Ga=d,").unwrap();
        let end = output.find("\x1b[?2026l").unwrap();
        assert!(upload < begin && begin < glyph && glyph < delete && delete < end);

        draw(&mut replacement, &mut screen);
        screen.render().unwrap();
        screen.writer_mut().clear();
        renderer.delete_all(&mut screen).unwrap();
        screen.flush().unwrap();
        assert!(screen.writer().is_empty());
        screen.render().unwrap();
        let output = String::from_utf8_lossy(screen.writer());
        assert!(output.starts_with("\x1b[?2026h\x1b_Ga=d,"));
        assert!(output.ends_with("\x1b[?2026l"));
    }

    #[test]
    fn delete_all_removes_only_placements_owned_by_this_renderer() {
        let caps = capabilities(&[], &[("e", "T"), ("U", "1")]);
        let mut screen = screen();
        let mut renderer = Renderer::new(&caps);
        let mut other = Renderer::new(&caps);
        let first_id = renderer
            .draw(
                &mut screen,
                &source(),
                (2, 1).into(),
                (0, 0),
                &ImageOptions::default(),
            )
            .unwrap();
        let other_id = other
            .draw(
                &mut screen,
                &source(),
                (2, 1).into(),
                (4, 0),
                &ImageOptions::default(),
            )
            .unwrap();
        assert_ne!(first_id, other_id);
        renderer.delete(&mut screen, other_id).unwrap();
        assert_eq!(command_counts(&mut screen), (2, 0));

        renderer.delete_all(&mut screen).unwrap();
        assert_eq!(command_counts(&mut screen), (0, 1));
        assert_eq!(screen.cell((0, 0).into()), Some(&Cell::BLANK));
        assert_ne!(screen.cell((4, 0).into()), Some(&Cell::BLANK));
    }

    #[test]
    fn placeholder_uploads_and_deletes_use_detected_passthrough() {
        for (env, prefix) in [
            (("TMUX", "session"), &b"\x1bPtmux;\x1b\x1b_G"[..]),
            (("STY", "1.pts"), &b"\x1bP\x1b_G"[..]),
        ] {
            let mut screen = screen();
            screen.set_grapheme_clusters(true);
            let caps = capabilities(&[env], &[("e", "T"), ("U", "1")]);
            let mut renderer = Renderer::with_protocol(Protocol::KittyPlaceholders(
                KittyPlaceholders::new(caps.passthrough()),
            ));
            let id = renderer
                .draw(
                    &mut screen,
                    &source(),
                    (2, 1).into(),
                    (1, 1),
                    &ImageOptions::default(),
                )
                .unwrap();
            screen.render().unwrap();
            assert!(screen.writer().starts_with(prefix));
            screen.writer_mut().clear();

            renderer.delete(&mut screen, id).unwrap();
            screen.render().unwrap();
            let command = [prefix, b"a=d,d=I,i="].concat();
            assert!(
                screen
                    .writer()
                    .windows(command.len())
                    .any(|part| part == command)
            );
        }
    }

    #[test]
    fn placeholder_dimensions_over_the_limit_return_an_error() {
        let mut screen = screen();
        let mut renderer = Renderer::with_protocol(Protocol::KittyPlaceholders(
            KittyPlaceholders::new(Passthrough::None),
        ));
        for size in [(298, 1), (1, 298)] {
            let error = renderer
                .draw(
                    &mut screen,
                    &source(),
                    size.into(),
                    (0, 0),
                    &ImageOptions::default(),
                )
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn placeholders_require_true_color_screen_output() {
        let mut screen = Screen::new(Vec::new(), (8, 4));
        screen.set_color_profile(Profile::Ansi256);
        let mut renderer = Renderer::with_protocol(Protocol::KittyPlaceholders(
            KittyPlaceholders::new(Passthrough::None),
        ));
        let error = renderer
            .draw(
                &mut screen,
                &source(),
                (2, 1).into(),
                (0, 0),
                &ImageOptions::default(),
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(screen.writer().is_empty());
    }
}
