//! Automatic protocol selection for one terminal session.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Write};
use std::sync::Arc;

use uncurses::buffer::{Buffer, Surface, SurfaceMut};
use uncurses::color::Profile;
use uncurses::layout::{Position, Rect, Size};
use uncurses::region::Region;
use uncurses::screen::Screen;
use uncurses::text::{TextSurface, WidthMode};

use crate::{
    Capabilities, Image, ImageOptions, KittyImage, PlaceholderImage, PlaceholderImages, SymbolSet,
    invalid,
};

/// Image protocols and the cell size of one terminal.
///
/// Set a flag only for a protocol that the terminal supports. Unknown
/// support selects symbols.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImageCapabilities {
    /// Kitty Unicode placeholders with underline colors.
    pub kitty_placeholders: bool,
    /// Native Kitty graphics placements.
    pub kitty: bool,
    /// iTerm2 inline images.
    pub iterm2: bool,
    /// Sixel images that the terminal erases with its cells.
    pub sixel: bool,
    /// The physical cell size in pixels. Pixel output needs a size with
    /// nonzero width and height.
    pub cell_pixels: Option<Size>,
}

impl ImageCapabilities {
    /// Derive the support from an image capability record.
    ///
    /// Compose [`Probe`](crate::Probe) with the core probe, and pass every
    /// reply to the record. The core probe supplies the terminal name and
    /// Primary DA. The cell size comes from the record.
    ///
    /// The terminal identity is the reported name, a nonempty
    /// `TERM_PROGRAM`, or an exact `TERM` value of `xterm-kitty`,
    /// `xterm-ghostty`, `xterm-rio`, `rio`, or `wezterm`, in that order.
    ///
    /// - Kitty graphics needs a reply to the Kitty graphics query or a
    ///   Kitty, Rio, or Ghostty identity.
    /// - Placeholders also need Rio, Ghostty, or a reported Kitty version of
    ///   0.28 or later.
    /// - iTerm2 images need an iTerm2, Rio, WezTerm, mintty, or Konsole
    ///   identity.
    /// - Sixel needs capability 4 after the first Primary DA parameter.
    ///
    /// In tmux (`TMUX`), only placeholders can show pixels, and they need a
    /// reply to the Kitty graphics query. In GNU Screen (`STY`), only
    /// symbols show. Set the fields directly when the application knows
    /// more about the outer terminal.
    pub fn from_capabilities(caps: &Capabilities) -> Self {
        let (tmux, screen) = (caps.tmux, caps.screen);
        let multiplexed = tmux || screen;
        let name = caps.terminal_name.as_deref().unwrap_or("");
        let identity = terminal_identity(name, caps.term_program.as_deref(), caps.term.as_deref());
        let kitty = caps.kitty_graphics() || kitty(identity);
        let placeholders = if screen {
            false
        } else if tmux {
            // tmux answers the identity queries itself, so only a reply that
            // passed through to the outer terminal shows Kitty support.
            caps.kitty_graphics()
        } else {
            kitty && kitty_placeholders(if name.is_empty() { identity } else { name })
        };
        Self {
            kitty_placeholders: placeholders,
            kitty: !multiplexed && kitty,
            iterm2: !multiplexed && iterm2(identity),
            sixel: !multiplexed && sixel(caps.primary_da.as_deref()),
            cell_pixels: caps.cell_pixels(),
        }
    }

    fn pixels(self) -> Option<Size> {
        self.cell_pixels
            .filter(|size| size.width > 0 && size.height > 0)
    }

    /// Select the protocol for `area` on a screen of `screen` size.
    ///
    /// The order is placeholders, native Kitty, iTerm2, Sixel, then symbols.
    /// Pixel output needs a valid cell size. Placeholders also need
    /// [`Profile::TrueColor`] and at most 297 cells on each axis. iTerm2 and
    /// Sixel need one free row below the area.
    pub fn select(self, area: Rect, screen: Size, profile: Profile) -> ImageProtocol {
        if self.pixels().is_some() {
            if self.kitty_placeholders
                && profile == Profile::TrueColor
                && area.width <= 297
                && area.height <= 297
            {
                return ImageProtocol::KittyPlaceholders;
            }
            if self.kitty {
                return ImageProtocol::Kitty;
            }
            if u32::from(area.y) + u32::from(area.height) < u32::from(screen.height) {
                if self.iterm2 {
                    return ImageProtocol::Iterm2;
                }
                if self.sixel {
                    return ImageProtocol::Sixel;
                }
            }
        }
        ImageProtocol::Symbols
    }
}

fn terminal_identity<'a>(
    name: &'a str,
    term_program: Option<&'a str>,
    term: Option<&str>,
) -> &'a str {
    if !name.is_empty() {
        return name.split([' ', '(']).next().unwrap_or("");
    }
    if let Some(program) = term_program.filter(|program| !program.is_empty()) {
        return program;
    }
    match term {
        Some("xterm-kitty") => "kitty",
        Some("xterm-ghostty") => "ghostty",
        Some("xterm-rio" | "rio") => "rio",
        Some("wezterm") => "wezterm",
        _ => "",
    }
}

fn kitty(identity: &str) -> bool {
    ["kitty", "Rio", "Ghostty"]
        .iter()
        .any(|supported| identity.eq_ignore_ascii_case(supported))
}

fn iterm2(identity: &str) -> bool {
    ["iTerm2", "iTerm.app", "Rio", "WezTerm", "mintty", "Konsole"]
        .iter()
        .any(|supported| identity.eq_ignore_ascii_case(supported))
}

fn kitty_placeholders(name: &str) -> bool {
    let identity = name.split([' ', '(']).next().unwrap_or("");
    if ["Rio", "Ghostty"]
        .iter()
        .any(|supported| identity.eq_ignore_ascii_case(supported))
    {
        return true;
    }
    let Some(version) = name
        .strip_prefix("kitty(")
        .and_then(|s| s.strip_suffix(')'))
    else {
        return false;
    };
    let mut parts = version.split('.');
    let major = parts.next().and_then(|s| s.parse::<u32>().ok());
    let minor = parts.next().and_then(|s| s.parse::<u32>().ok());
    matches!((major, minor), (Some(1..), Some(_)) | (Some(0), Some(28..)))
}

fn sixel(attributes: Option<&[Option<u32>]>) -> bool {
    matches!(attributes, Some([_, capabilities @ ..]) if capabilities.contains(&Some(4)))
}

/// The output that [`Images::draw`] selected for an image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageProtocol {
    /// Kitty placeholder cells.
    KittyPlaceholders,
    /// A native Kitty graphics region.
    Kitty,
    /// An iTerm2 inline image region.
    Iterm2,
    /// A Sixel region.
    Sixel,
    /// Text symbol cells.
    Symbols,
}

/// Images that select their protocol for one terminal session.
///
/// Call [`draw`](Self::draw) for each visible image in each frame, the same
/// way as text. Symbols and placeholders become ordinary cells, and the
/// other protocols become regions. The map keeps the encoded output of
/// each application ID and reuses it while the inputs stay the same.
///
/// The terminal keeps Kitty pixels until [`remove`](Self::remove), also
/// when the image is not on the screen. After
/// [`Program::resume`](uncurses::program::Program::resume), call
/// [`upload_all`](Self::upload_all) before the next frame. Render with
/// [`render`](Self::render) in place of [`Screen::render`].
///
/// ```
/// use uncurses::{color::Profile, layout::{Rect, Size}, screen::Screen};
/// use uncurses_images::{Image, ImageCapabilities, ImageOptions, ImageProtocol, Images};
///
/// let mut images = Images::new(ImageCapabilities {
///     kitty: true,
///     cell_pixels: Some(Size::new(8, 16)),
///     ..ImageCapabilities::default()
/// });
/// let source = Image::from_rgb(1, 1, vec![255, 0, 0])?;
/// let mut screen = Screen::new(Vec::new(), (8, 4));
/// screen.set_color_profile(Profile::TrueColor);
/// let protocol = images.draw(
///     &mut screen, 7, Rect::new(1, 1, 4, 2), &source, &ImageOptions::default(),
/// )?;
/// assert_eq!(protocol, ImageProtocol::Kitty);
/// images.render(&mut screen)?;
/// assert!(String::from_utf8_lossy(screen.writer()).contains("a=p,i=7,"));
/// # Ok::<(), std::io::Error>(())
/// ```
pub struct Images {
    /// Protocols and cell size for later draws.
    pub capabilities: ImageCapabilities,
    /// Glyph families for later symbol output.
    pub symbols: SymbolSet,
    placeholders: PlaceholderImages,
    cache: BTreeMap<u32, Entry>,
    placement: u32,
}

struct Entry {
    source: Image,
    options: ImageOptions,
    key: Key,
    output: Output,
}

#[derive(Clone, Debug, PartialEq)]
struct Key {
    size: Size,
    protocol: ImageProtocol,
    pixels: Option<Size>,
    profile: Profile,
    width_mode: WidthMode,
    eaw_wide: bool,
    symbols: SymbolSet,
}

enum Output {
    Placeholders(PlaceholderImage),
    Cells(Buffer),
    Kitty(Arc<KittyImage>),
    Region(Arc<dyn Region>),
}

/// The first placement ID for native images. Placeholders use 1 and 2, and
/// a placement delete must not reach them when an image changes protocol.
const FIRST_PLACEMENT: u32 = 3;

impl fmt::Debug for Images {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Images")
            .field("capabilities", &self.capabilities)
            .field("symbols", &self.symbols)
            .field("placeholders", &self.placeholders)
            .field("ids", &self.cache.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl Images {
    /// Use explicit capabilities. Commands use direct output.
    pub fn new(capabilities: ImageCapabilities) -> Self {
        Self {
            capabilities,
            symbols: SymbolSet::default(),
            placeholders: PlaceholderImages::new(),
            cache: BTreeMap::new(),
            placement: FIRST_PLACEMENT,
        }
    }

    /// Derive the capabilities from an image capability record.
    ///
    /// See [`ImageCapabilities::from_capabilities`]. In tmux, placeholder
    /// commands use tmux passthrough.
    pub fn from_capabilities(caps: &Capabilities) -> Self {
        let mut images = Self::new(ImageCapabilities::from_capabilities(caps));
        images.placeholders.set_tmux_passthrough(caps.tmux());
        images
    }

    /// Wrap placeholder commands in tmux passthrough.
    pub fn set_tmux_passthrough(&mut self, enabled: bool) {
        self.placeholders.set_tmux_passthrough(enabled);
    }

    /// Draw `source` into `area` with the selected protocol.
    ///
    /// `id` is a nonzero application ID. It is also the Kitty image ID, so
    /// it must differ from the IDs of other Kitty images of the application. The area
    /// must not be empty and must fit the screen. Selection follows
    /// [`ImageCapabilities::select`]. Symbols sample with the reported cell
    /// size.
    ///
    /// A placeholder upload goes to the screen writer before the frame. A
    /// change of protocol removes the Kitty pixels of the old output. An
    /// error leaves the screen cells unchanged. Caller options remain
    /// unchanged.
    pub fn draw<W: Write>(
        &mut self,
        screen: &mut Screen<W>,
        id: u32,
        area: Rect,
        source: &Image,
        options: &ImageOptions,
    ) -> io::Result<ImageProtocol> {
        let bounds = screen.size();
        if id == 0
            || area.width == 0
            || area.height == 0
            || u32::from(area.x) + u32::from(area.width) > u32::from(bounds.width)
            || u32::from(area.y) + u32::from(area.height) > u32::from(bounds.height)
        {
            return Err(invalid(
                "image ID must be nonzero and its area must fit the screen",
            ));
        }
        let profile = screen.color_profile();
        let protocol = self.capabilities.select(area, bounds, profile);
        let pixels = self.capabilities.pixels();
        let key = Key {
            size: Size::new(area.width, area.height),
            protocol,
            pixels,
            profile,
            width_mode: screen.width_mode(),
            eaw_wide: screen.eaw_wide(),
            symbols: self.symbols.clone(),
        };
        let cached = self.cache.get(&id).is_some_and(|entry| {
            entry.key == key && entry.source.same_source(source) && entry.options == *options
        });
        if !cached {
            let output = self.prepare(screen, id, &key, source, options)?;
            if let Some(old) = self.cache.remove(&id) {
                self.release(screen, id, &old.output, &output)?;
            }
            if let Output::Placeholders(image) = &output {
                self.placeholders.upload(screen, image)?;
            }
            self.cache.insert(
                id,
                Entry {
                    source: source.clone(),
                    options: options.clone(),
                    key,
                    output,
                },
            );
        }
        let at = Position::new(area.x, area.y);
        match &self.cache[&id].output {
            Output::Placeholders(image) => image.cells().draw(screen, at),
            Output::Cells(cells) => cells.draw(screen, at),
            Output::Kitty(image) => screen.place(at, image.clone()),
            Output::Region(region) => screen.place(at, region.clone()),
        }
        Ok(protocol)
    }

    fn prepare<W: Write>(
        &mut self,
        screen: &Screen<W>,
        id: u32,
        key: &Key,
        source: &Image,
        options: &ImageOptions,
    ) -> io::Result<Output> {
        let size = key.size;
        let Some(pixels) = key.pixels else {
            return Ok(Output::Cells(source.symbols(
                size,
                options,
                key.symbols.clone(),
                screen,
            )?));
        };
        // A new placement ID gives changed content a new region identity,
        // so the renderer draws it also at the same place.
        let placement = self.placement;
        let output = match key.protocol {
            ImageProtocol::KittyPlaceholders => {
                return Ok(Output::Placeholders(
                    source.kitty_placeholder(id, size, pixels, options)?,
                ));
            }
            ImageProtocol::Symbols => {
                let mut sampling = options.clone();
                sampling.cell_pixels = (pixels.width, pixels.height);
                return Ok(Output::Cells(source.symbols(
                    size,
                    &sampling,
                    key.symbols.clone(),
                    screen,
                )?));
            }
            ImageProtocol::Kitty => Output::Kitty(Arc::new(
                source
                    .kitty(id, size, pixels, options)?
                    .with_placement(placement)?,
            )),
            ImageProtocol::Iterm2 => Output::Region(Arc::new(
                source
                    .iterm2(id, size, pixels, options)?
                    .with_placement(placement)?,
            )),
            ImageProtocol::Sixel => Output::Region(Arc::new(
                source
                    .sixel(id, size, pixels, options)?
                    .with_placement(placement)?,
            )),
        };
        // Native placement IDs stop below `u32::MAX`, which Kitty images
        // reserve for their upload anchor.
        self.placement = match self.placement + 1 {
            u32::MAX => FIRST_PLACEMENT,
            next => next,
        };
        Ok(output)
    }

    fn release<W: Write>(
        &mut self,
        screen: &mut Screen<W>,
        id: u32,
        old: &Output,
        new: &Output,
    ) -> io::Result<()> {
        match old {
            Output::Placeholders(_) if !matches!(new, Output::Placeholders(_)) => {
                self.placeholders.remove(screen, id)?;
            }
            // A new upload with the same ID replaces the pixels.
            Output::Kitty(image) if !matches!(new, Output::Kitty(_) | Output::Placeholders(_)) => {
                image.remove(screen)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Forget `id` and delete its Kitty pixels from the terminal.
    ///
    /// Stop drawing the image in the same frame. Returns `false` and writes
    /// nothing when the map does not contain `id`. The commands go to the
    /// staging buffer of `screen` and reach the terminal on the next flush.
    pub fn remove<W: Write>(&mut self, screen: &mut Screen<W>, id: u32) -> io::Result<bool> {
        let Some(entry) = self.cache.remove(&id) else {
            return Ok(false);
        };
        match &entry.output {
            Output::Placeholders(_) => {
                self.placeholders.remove(screen, id)?;
            }
            Output::Kitty(image) => image.remove(screen)?,
            Output::Cells(_) | Output::Region(_) => {}
        }
        Ok(true)
    }

    /// Send the Kitty pixels again after the terminal lost them.
    ///
    /// Placeholder uploads go to `writer` now. Native Kitty images upload
    /// again on their next draw.
    pub fn upload_all<W: Write + ?Sized>(&self, writer: &mut W) -> io::Result<()> {
        for entry in self.cache.values() {
            if let Output::Kitty(image) = &entry.output {
                image.invalidate();
            }
        }
        self.placeholders.upload_all(writer)
    }

    /// Render `screen` with compact placeholder output.
    ///
    /// See [`PlaceholderImages::render`].
    pub fn render<W: Write>(&self, screen: &mut Screen<W>) -> io::Result<()> {
        self.placeholders.render(screen)
    }
}

#[cfg(test)]
mod tests;
