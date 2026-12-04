//! Kitty Unicode placeholders as ordinary cells with app-owned image IDs.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::Arc;

use uncurses::ansi::graphics::KITTY_PLACEHOLDER_DIACRITICS as DIACRITICS;
use uncurses::buffer::{Buffer, Surface, SurfaceMut};
use uncurses::cell::Cell;
use uncurses::color::Color;
use uncurses::layout::{Position, Size};
use uncurses::screen::Screen;
use uncurses::style::Style;

use crate::{Capabilities, Image, ImageOptions, invalid};

use super::kitty;

pub(crate) mod compression;

/// Kitty placeholder cells and the commands that upload their pixels.
///
/// Draw [`cells`](Self::cells) through the ordinary buffer API, for example
/// with [`Surface::draw`]. The terminal shows the pixels only after it
/// receives the upload. Use [`PlaceholderImages`] to send the upload before
/// the frame that shows the cells, and to delete the image later.
///
/// Kitty placeholders require [`uncurses::color::Profile::TrueColor`] and
/// underline-color support. Clones share the cells and the upload bytes.
/// This value performs no terminal I/O.
#[derive(Clone, Debug)]
pub struct PlaceholderImage {
    id: u32,
    cells: Arc<Buffer>,
    upload: Arc<[u8]>,
}

impl PlaceholderImage {
    /// The image ID that the application supplied.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// The size of the placeholder block in cells.
    pub fn size(&self) -> Size {
        Size::new(self.cells.width(), self.cells.height())
    }

    /// Borrow the ordinary cells for composition or clipped copies.
    pub fn cells(&self) -> &Buffer {
        &self.cells
    }

    /// Raw commands that upload the pixels and create the virtual placement.
    ///
    /// [`PlaceholderImages::upload`] writes these bytes and records the image.
    pub fn upload(&self) -> &[u8] {
        &self.upload
    }

    /// Raw command that deletes this image and its placements.
    pub fn delete(&self) -> Vec<u8> {
        kitty::delete_resource(self.id)
    }
}

impl Image {
    /// Prepare Kitty placeholder cells and the commands for one image ID.
    ///
    /// The application supplies `id`, a nonzero Kitty image ID. A new upload
    /// with the same ID replaces the image in the terminal. `size` is the
    /// cell footprint and must contain 1 through 297 cells on each axis.
    /// `cell_pixels` is the physical cell size in pixels.
    ///
    /// Each cell encodes the complete image ID, row, and column, so ordinary
    /// clipping and partial overlays keep the visible cells correct. The
    /// high byte of the ID uses a fourth diacritic only when it is nonzero.
    /// Caller options remain unchanged.
    ///
    /// ```
    /// use uncurses::{buffer::Surface, color::Profile, screen::Screen};
    /// use uncurses_images::{Image, ImageOptions, PlaceholderImages};
    ///
    /// let source = Image::from_rgb(1, 1, vec![255, 0, 0])?;
    /// let image = source.kitty_placeholder(
    ///     7, (2, 1).into(), (8, 16).into(), &ImageOptions::default(),
    /// )?;
    /// let mut screen = Screen::new(Vec::new(), (8, 4));
    /// screen.set_color_profile(Profile::TrueColor);
    /// let mut images = PlaceholderImages::new();
    /// images.upload(&mut screen, &image)?;
    /// image.cells().draw(&mut screen, (1, 1).into());
    /// images.render(&mut screen)?;
    /// let output = String::from_utf8_lossy(screen.writer());
    /// assert!(output.contains("a=t,"));
    /// assert!(output.contains('\u{10eeee}'));
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn kitty_placeholder(
        &self,
        id: u32,
        size: Size,
        cell_pixels: Size,
        options: &ImageOptions,
    ) -> io::Result<PlaceholderImage> {
        if id == 0 {
            return Err(invalid("Kitty image IDs must be nonzero"));
        }
        if size.width == 0
            || size.height == 0
            || usize::from(size.width) > DIACRITICS.len()
            || usize::from(size.height) > DIACRITICS.len()
        {
            return Err(invalid(
                "placeholder dimensions must be between 1 and 297 cells",
            ));
        }
        let pixels = self.rasterize(size, cell_pixels, options)?;
        let mut upload = kitty::encode(&pixels, id)?;
        write!(
            upload,
            "\x1b_Ga=p,U=1,i={id},p={},c={},r={},C=1,q=2\x1b\\",
            placement_id(id),
            size.width,
            size.height,
        )?;
        Ok(PlaceholderImage {
            id,
            cells: Arc::new(placeholder_cells(size, id)),
            upload: upload.into(),
        })
    }
}

/// Uploaded Kitty placeholder images for one terminal session.
///
/// The map records each upload by image ID. It writes commands through a
/// writer that the caller supplies, such as a [`Screen`], which orders them
/// before the next frame. Share one map with all widgets that use the same
/// terminal session.
///
/// After [`Program::resume`](uncurses::program::Program::resume) or another
/// loss of terminal graphics state, call [`upload_all`](Self::upload_all)
/// before the next frame.
#[derive(Debug, Default)]
pub struct PlaceholderImages {
    uploads: BTreeMap<u32, Arc<[u8]>>,
    tmux: bool,
    pending: Option<Pending>,
}

#[derive(Debug)]
struct Pending {
    bytes: Arc<[u8]>,
    offset: usize,
    delete: Option<u32>,
}

impl PlaceholderImages {
    /// Create an empty map that writes commands directly.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create an empty map for the probed terminal.
    ///
    /// In tmux, enable `allow-passthrough` so image commands reach the outer
    /// terminal. The cells stay ordinary pane text.
    pub fn from_capabilities(caps: &Capabilities) -> Self {
        Self {
            tmux: caps.tmux(),
            ..Self::new()
        }
    }

    /// Write the upload commands of `image` and record its ID.
    ///
    /// Call this before the frame that first shows the cells. A recorded ID
    /// takes the new pixels. The map records the image before the write,
    /// so [`upload_all`](Self::upload_all) sends it again after an error.
    /// Continue with the same stream and do not write other bytes until the
    /// next image operation completes.
    pub fn upload<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        image: &PlaceholderImage,
    ) -> io::Result<()> {
        self.resume(writer)?;
        self.uploads.insert(image.id, image.upload.clone());
        self.write(writer, image.upload.clone(), None)
    }

    /// Write the delete command for `id` and forget it.
    ///
    /// Clear the cells of the image before or in the same frame. Returns
    /// `false` when the map does not contain `id`.
    /// After a write error, the map keeps `id` so a retry can delete it.
    pub fn remove<W: Write + ?Sized>(&mut self, writer: &mut W, id: u32) -> io::Result<bool> {
        if self.resume(writer)? == Some(id) {
            return Ok(true);
        }
        if !self.uploads.contains_key(&id) {
            return Ok(false);
        }
        self.write(writer, kitty::delete_resource(id).into(), Some(id))?;
        Ok(true)
    }

    /// Write the upload commands of every recorded image again.
    ///
    /// Use this after the terminal loses its graphics state, for example
    /// after a resume or a full reset.
    pub fn upload_all<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        self.resume(writer)?;
        let uploads: Vec<_> = self.uploads.values().cloned().collect();
        for upload in uploads {
            self.write(writer, upload, None)?;
        }
        Ok(())
    }

    /// Forget an interrupted command after replacing or resetting the terminal.
    ///
    /// Call this only when the old stream cannot receive its remaining bytes.
    pub fn reset_pending(&mut self) {
        self.pending = None;
    }

    /// Report whether the map contains `id`.
    pub fn contains(&self, id: u32) -> bool {
        self.uploads.contains_key(&id)
    }

    /// Iterate over the recorded image IDs in ascending order.
    pub fn ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.uploads.keys().copied()
    }

    /// Render `screen` with compact placeholder output.
    ///
    /// A placeholder cell that continues the cell on its left omits its
    /// diacritics on the wire. The terminal infers them from that neighbor.
    /// In tmux, cells keep their coordinates so pane overlays can clip them.
    /// Only cells of recorded images change. The desired screen keeps the
    /// complete cells after the call, also after an error. Use this in place
    /// of [`Screen::render`].
    pub fn render<W: Write>(&mut self, screen: &mut Screen<W>) -> io::Result<()> {
        self.resume(screen)?;
        if self.tmux {
            return screen.render();
        }
        let originals = self.compress(screen);
        let result = screen.render();
        for (position, cell) in originals {
            screen.set_cell(position, &cell);
        }
        result
    }

    fn compress<W: Write>(&self, screen: &mut Screen<W>) -> Vec<(Position, Cell)> {
        if self.uploads.is_empty() {
            return Vec::new();
        }
        let size = screen.size();
        let mut replacements = Vec::new();
        for y in 0..size.height {
            for x in 1..size.width {
                let position = Position::new(x, y);
                let (Some(previous), Some(current)) =
                    (screen.cell(Position::new(x - 1, y)), screen.cell(position))
                else {
                    continue;
                };
                if image_id(current).is_some_and(|id| self.uploads.contains_key(&id))
                    && let Some(cell) = compression::compressed(previous, current)
                {
                    replacements.push((position, current.clone(), cell));
                }
            }
        }
        replacements
            .into_iter()
            .map(|(position, original, compressed)| {
                screen.set_cell(position, &compressed);
                (position, original)
            })
            .collect()
    }

    fn write<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        bytes: Arc<[u8]>,
        delete: Option<u32>,
    ) -> io::Result<()> {
        let bytes = if self.tmux {
            kitty::wrap_tmux(&bytes)?.into()
        } else {
            bytes
        };
        self.pending = Some(Pending {
            bytes,
            offset: 0,
            delete,
        });
        self.resume(writer).map(|_| ())
    }

    fn resume<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<Option<u32>> {
        while let Some(pending) = &mut self.pending {
            match writer.write(&pending.bytes[pending.offset..]) {
                Ok(0) => {
                    if pending.offset == 0 {
                        self.pending = None;
                    }
                    return Err(io::Error::from(io::ErrorKind::WriteZero));
                }
                Ok(written) => {
                    pending.offset += written;
                    if pending.offset == pending.bytes.len() {
                        let deleted = pending.delete;
                        self.pending = None;
                        if let Some(id) = deleted {
                            self.uploads.remove(&id);
                        }
                        return Ok(deleted);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    if pending.offset == 0 {
                        self.pending = None;
                    }
                    return Err(error);
                }
            }
        }
        Ok(None)
    }
}

fn placement_id(id: u32) -> u8 {
    // Separate zero and nonzero high bytes so omitted zero cannot inherit a neighboring image's nonzero byte.
    1 + u8::from(id >> 24 == 0)
}

fn image_id(cell: &Cell) -> Option<u32> {
    let (_, _, high) = compression::coordinates(cell)?;
    let high = DIACRITICS[..256].binary_search(&high).ok()? as u8;
    let Some(Color::Rgb(red, green, blue)) = cell.style().fg else {
        return None;
    };
    let id = u32::from_be_bytes([high, red, green, blue]);
    (cell.style().underline_color == Some(Color::Rgb(0, 0, placement_id(id)))).then_some(id)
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
    use uncurses::color::Profile;
    use uncurses::screen::Optimizations;
    use uncurses::text::TextSurface;

    fn image() -> Image {
        Image::from_rgb(1, 1, vec![255, 0, 0]).unwrap()
    }

    fn placeholder(id: u32, size: (u16, u16)) -> io::Result<PlaceholderImage> {
        image().kitty_placeholder(id, size.into(), (1, 1).into(), &ImageOptions::default())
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
        assert_eq!(image_id(cell), Some(u32::MAX));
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
        assert_eq!(
            (image_id(low), image_id(high)),
            (Some(1), Some(0x0100_0001))
        );
    }

    #[test]
    fn uploads_precede_cells_that_encode_the_supplied_id() {
        let id = 0x0102_0304;
        let image = placeholder(id, (3, 2)).unwrap();
        assert_eq!((image.id(), image.size()), (id, Size::new(3, 2)));
        let mut screen = screen();
        let mut images = PlaceholderImages::new();
        images.upload(&mut screen, &image).unwrap();
        image.cells().draw(&mut screen, (1, 1).into());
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
                assert_eq!(image_id(cell), Some(id));
            }
        }
    }

    #[test]
    fn invalid_ids_and_dimensions_are_errors_and_clones_share_data() {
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
        let image = placeholder(1, (297, 1)).unwrap();
        let copy = image.clone();
        assert!(Arc::ptr_eq(&copy.cells, &image.cells));
        assert!(Arc::ptr_eq(&copy.upload, &image.upload));
    }

    struct Failing;

    impl Write for Failing {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("closed"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct PartialFailure {
        bytes: Vec<u8>,
        remaining: usize,
        failed: bool,
    }

    impl Write for PartialFailure {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if !self.failed && self.remaining == 0 {
                self.failed = true;
                return Err(io::Error::other("interrupted output"));
            }
            let count = if self.failed {
                bytes.len()
            } else {
                bytes.len().min(self.remaining)
            };
            self.bytes.extend_from_slice(&bytes[..count]);
            if !self.failed {
                self.remaining -= count;
            }
            Ok(count)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn interrupted_uploads_resume_before_replay() {
        let image = placeholder(9, (50, 50)).unwrap();
        for tmux in [false, true] {
            let upload = if tmux {
                kitty::wrap_tmux(image.upload()).unwrap()
            } else {
                image.upload().to_vec()
            };
            for remaining in [3, upload.len() / 2] {
                let mut images = PlaceholderImages {
                    tmux,
                    ..PlaceholderImages::new()
                };
                let mut out = PartialFailure {
                    bytes: Vec::new(),
                    remaining,
                    failed: false,
                };
                assert!(images.upload(&mut out, &image).is_err());
                images.upload_all(&mut out).unwrap();
                assert_eq!(out.bytes, [&upload[..], &upload].concat());
            }
        }
    }

    #[test]
    fn interrupted_deletion_finishes_before_the_next_operation() {
        let image = placeholder(9, (2, 1)).unwrap();
        for tmux in [false, true] {
            for retry_remove in [false, true] {
                let mut images = PlaceholderImages {
                    tmux,
                    ..PlaceholderImages::new()
                };
                images.upload(&mut Vec::new(), &image).unwrap();
                let mut out = PartialFailure {
                    bytes: Vec::new(),
                    remaining: 3,
                    failed: false,
                };
                assert!(images.remove(&mut out, 9).is_err());
                assert!(images.contains(9));
                if retry_remove {
                    assert!(images.remove(&mut out, 9).unwrap());
                } else {
                    images.upload_all(&mut out).unwrap();
                }
                assert!(!images.contains(9));
                let delete = image.delete();
                assert_eq!(
                    out.bytes,
                    if tmux {
                        kitty::wrap_tmux(&delete).unwrap()
                    } else {
                        delete
                    }
                );
            }
        }
    }

    #[test]
    fn terminal_reset_discards_an_interrupted_command() {
        let image = placeholder(9, (2, 1)).unwrap();
        let mut images = PlaceholderImages::new();
        let mut out = PartialFailure {
            bytes: Vec::new(),
            remaining: 3,
            failed: false,
        };
        assert!(images.upload(&mut out, &image).is_err());
        images.reset_pending();
        let mut new_stream = Vec::new();
        images.upload_all(&mut new_stream).unwrap();
        assert_eq!(new_stream, image.upload());
    }

    #[test]
    fn map_uploads_resends_and_deletes_by_id() {
        let first = placeholder(1, (2, 1)).unwrap();
        let second = placeholder(2, (2, 1)).unwrap();
        let mut images = PlaceholderImages::from_capabilities(&Capabilities::default());
        let mut out = Vec::new();
        images.upload(&mut out, &first).unwrap();
        images.upload(&mut out, &second).unwrap();
        assert_eq!(out, [first.upload(), second.upload()].concat());
        assert_eq!(images.ids().collect::<Vec<_>>(), [1, 2]);

        out.clear();
        images.upload_all(&mut out).unwrap();
        assert_eq!(out, [first.upload(), second.upload()].concat());

        assert!(images.remove(&mut Failing, 1).is_err());
        assert!(images.contains(1));
        out.clear();
        assert!(images.remove(&mut out, 1).unwrap());
        assert_eq!(out, first.delete());
        out.clear();
        assert!(!images.remove(&mut out, 1).unwrap());
        assert!(out.is_empty());
        images.upload_all(&mut out).unwrap();
        assert_eq!(out, second.upload());
    }

    #[test]
    fn tmux_passthrough_wraps_each_command() {
        let image = placeholder(9, (2, 1)).unwrap();
        let env = uncurses::terminal::EnvList::from_pairs([("TMUX", "session")]);
        let probe = crate::Probe::new(&env, uncurses::terminal::Winsize::default());
        let caps = probe.query_capabilities(&mut Vec::new(), false).unwrap();
        let mut images = PlaceholderImages::from_capabilities(&caps);
        let mut out = Vec::new();
        images.upload(&mut out, &image).unwrap();
        images.remove(&mut out, 9).unwrap();
        let commands = [image.upload(), &image.delete()].concat();
        assert_eq!(out, kitty::wrap_tmux(&commands).unwrap());
        assert!(out.starts_with(b"\x1bPtmux;\x1b\x1b_G"));
    }

    #[test]
    fn tmux_render_keeps_coordinates_for_downstream_overlays() {
        let env = uncurses::terminal::EnvList::from_pairs([("TMUX", "session")]);
        let caps = crate::Probe::new(&env, uncurses::terminal::Winsize::default())
            .query_capabilities(&mut Vec::new(), false)
            .unwrap();
        let mut images = PlaceholderImages::from_capabilities(&caps);
        let image = placeholder(5, (3, 1)).unwrap();
        let mut screen = screen();
        images.upload(&mut Vec::new(), &image).unwrap();
        image.cells().draw(&mut screen, (1, 1).into());
        images.render(&mut screen).unwrap();

        let expected = (0..3)
            .map(|x| image.cells().cell((x, 0).into()).unwrap().content())
            .collect::<String>();
        assert!(String::from_utf8_lossy(screen.writer()).contains(&expected));
    }

    #[test]
    fn render_compresses_runs_and_keeps_complete_cells() {
        let image = placeholder(5, (4, 2)).unwrap();
        let mut plain = screen();
        image.cells().draw(&mut plain, (1, 1).into());
        plain.render().unwrap();

        let mut screen = screen();
        let mut images = PlaceholderImages::new();
        images.upload(&mut Vec::new(), &image).unwrap();
        image.cells().draw(&mut screen, (1, 1).into());
        images.render(&mut screen).unwrap();
        let output = String::from_utf8_lossy(screen.writer()).into_owned();
        let mut saved = 0;
        for y in 0..2 {
            let anchor = image.cells().cell((0, y).into()).unwrap().content();
            assert!(output.contains(&format!("{anchor}{}", "\u{10eeee}".repeat(3))));
            for x in 0..4 {
                let cell = image.cells().cell((x, y).into()).unwrap();
                assert_eq!(screen.cell((1 + x, 1 + y).into()), Some(cell));
                if x > 0 {
                    saved += cell.content().len() - "\u{10eeee}".len();
                }
            }
        }
        assert_eq!(plain.writer().len(), screen.writer().len() + saved);

        screen.writer_mut().clear();
        images.render(&mut screen).unwrap();
        assert!(screen.writer().is_empty());

        // An overlay breaks the run, so the next cell carries its coordinates.
        screen.set_str((2, 1), "X", Style::default());
        images.render(&mut screen).unwrap();
        let next = image
            .cells()
            .cell((2, 0).into())
            .unwrap()
            .content()
            .to_owned();
        let output = String::from_utf8_lossy(screen.writer());
        let after = &output[output.find('X').unwrap()..];
        assert!(after[after.find('\u{10eeee}').unwrap()..].starts_with(&next));
    }

    #[test]
    fn render_leaves_unrecorded_images_complete() {
        let image = placeholder(5, (3, 1)).unwrap();
        let mut plain = screen();
        image.cells().draw(&mut plain, (0, 0).into());
        plain.render().unwrap();
        let mut screen = screen();
        image.cells().draw(&mut screen, (0, 0).into());
        PlaceholderImages::new().render(&mut screen).unwrap();
        assert_eq!(screen.writer(), plain.writer());
    }
}
