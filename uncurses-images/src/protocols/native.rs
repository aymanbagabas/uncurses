//! Native terminal images as screen regions.
//!
//! Each type implements [`Region`]. The renderer moves the cursor to the
//! top-left cell before [`Region::draw`], and each payload leaves the cursor
//! one column to the right of that cell. [`Region::clear`] keeps the cursor
//! where the renderer left it.

use std::fmt;
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use uncurses::layout::Size;
use uncurses::region::{ClearContext, DrawContext, Region};

use crate::{Image, ImageOptions, invalid};

use super::{iterm2, kitty, sixel};

/// The number of `z` values below the cell layer that has a non-default
/// background. Text with a background color hides the image.
const KITTY_Z_SPAN: u32 = 1 << 30;

/// The draw count that sets the next `z`.
///
/// Kitty stacks equal `z` values by image ID. The renderer draws
/// overlapping regions from the bottom, so a higher `z` for each draw keeps
/// the last draw on top. The order starts again after 2^30 draws.
static KITTY_DRAWS: AtomicU32 = AtomicU32::new(0);

fn next_kitty_z() -> i32 {
    i32::MIN + (KITTY_DRAWS.fetch_add(1, Ordering::Relaxed) % KITTY_Z_SPAN) as i32
}

/// The placement ID of the virtual placement that keeps an upload alive.
///
/// Kitty frees an image when a full erase of the screen deletes its last
/// placement. A virtual placement shows nothing and survives the erase.
const KITTY_ANCHOR: u32 = u32::MAX;

fn validate(id: u32, placement: u32, size: Size) -> io::Result<()> {
    if id == 0 || placement == 0 {
        return Err(invalid("image and placement IDs must be nonzero"));
    }
    if placement == KITTY_ANCHOR {
        return Err(invalid("placement ID u32::MAX is reserved"));
    }
    if size.width == 0 || size.height == 0 {
        return Err(invalid("image size must be at least one cell"));
    }
    Ok(())
}

fn kitty_upload(pixels: &image::RgbImage, id: u32) -> io::Result<Vec<u8>> {
    let mut bytes = kitty::encode(pixels, id)?;
    write!(
        bytes,
        "\x1b_Ga=p,U=1,i={id},p={KITTY_ANCHOR},c=1,r=1,C=1,q=2\x1b\\"
    )?;
    Ok(bytes)
}

fn region_id(id: u32, placement: u32) -> u64 {
    (u64::from(placement) << 32) | u64::from(id)
}

/// A native Kitty graphics image for [`SurfaceMut::place`].
///
/// The first [`draw`](Region::draw) uploads the pixels and places the
/// image. Later draws only place it, also after a move. Clones and
/// [`with_placement`](Self::with_placement) copies share one upload.
/// [`Region::clear`] deletes only the placement, so the terminal keeps the
/// pixels until [`remove`](Self::remove).
///
/// The image sits below text that has a background color. The upload also
/// adds a virtual placement with ID `u32::MAX`, so the pixels stay after a
/// full erase of the screen. After
/// [`Program::resume`](uncurses::program::Program::resume) or another
/// loss of terminal graphics state, call [`invalidate`](Self::invalidate).
///
/// [`SurfaceMut::place`]: uncurses::buffer::SurfaceMut::place
#[derive(Clone)]
pub struct KittyImage {
    id: u32,
    placement: u32,
    size: Size,
    upload: Arc<KittyUpload>,
}

struct KittyUpload {
    bytes: Vec<u8>,
    uploaded: AtomicBool,
}

impl fmt::Debug for KittyImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KittyImage")
            .field("id", &self.id)
            .field("placement", &self.placement)
            .field("size", &self.size)
            .field("uploaded", &self.uploaded())
            .finish_non_exhaustive()
    }
}

impl KittyImage {
    /// The image ID that the application supplied.
    pub fn image_id(&self) -> u32 {
        self.id
    }

    /// The Kitty placement ID. It is 1 unless
    /// [`with_placement`](Self::with_placement) set another value.
    pub fn placement_id(&self) -> u32 {
        self.placement
    }

    /// The size of the image in cells.
    pub fn size(&self) -> Size {
        self.size
    }

    /// Return a copy with another nonzero placement ID below `u32::MAX`.
    ///
    /// The copy shares the upload, so several placements of one image
    /// upload the pixels one time. Each placement has its own
    /// [`Region::id`], so the copies can be on the screen together.
    pub fn with_placement(&self, placement: u32) -> io::Result<Self> {
        validate(self.id, placement, self.size)?;
        Ok(Self {
            placement,
            ..self.clone()
        })
    }

    /// Report whether a draw sent the pixels and no removal followed.
    pub fn uploaded(&self) -> bool {
        self.upload.uploaded.load(Ordering::Relaxed)
    }

    /// Write the command that deletes the pixels and every placement.
    ///
    /// Stop placing the image in the same frame. A later draw uploads the
    /// pixels again. The image counts as not uploaded also after a write
    /// error.
    pub fn remove<W: Write + ?Sized>(&self, writer: &mut W) -> io::Result<()> {
        self.upload.uploaded.store(false, Ordering::Relaxed);
        writer.write_all(&kitty::delete_resource(self.id))
    }

    /// Make the next draw upload the pixels again.
    ///
    /// Use this after the terminal loses its graphics state, for example
    /// after a resume or a reset, and after a render that failed to write.
    pub fn invalidate(&self) {
        self.upload.uploaded.store(false, Ordering::Relaxed);
    }

    fn place(&self, out: &mut dyn Write) -> io::Result<()> {
        write!(
            out,
            "\x1b_Ga=p,i={},p={},c={},r={},C=1,z={},q=2\x1b\\\x1b[C",
            self.id,
            self.placement,
            self.size.width,
            self.size.height,
            next_kitty_z(),
        )
    }
}

impl Region for KittyImage {
    fn id(&self) -> u64 {
        region_id(self.id, self.placement)
    }

    fn size(&self) -> Size {
        self.size
    }

    fn draw(&self, out: &mut dyn Write, _ctx: &DrawContext) -> io::Result<()> {
        if !self.upload.uploaded.swap(true, Ordering::Relaxed) {
            out.write_all(&self.upload.bytes)?;
        }
        self.place(out)
    }

    fn clear(&self, out: &mut dyn Write, _ctx: &ClearContext) -> io::Result<()> {
        // A delete by ID works without the cursor, also off the screen.
        write!(
            out,
            "\x1b_Ga=d,d=i,i={},p={},q=2\x1b\\",
            self.id, self.placement
        )
    }
}

/// Encoded pixels that a cell-erasing terminal shows at the cursor.
#[derive(Clone)]
struct Raster {
    id: u32,
    placement: u32,
    size: Size,
    bytes: Arc<[u8]>,
}

impl Raster {
    fn draw(&self, out: &mut dyn Write) -> io::Result<()> {
        out.write_all(b"\x1b7")?;
        out.write_all(&self.bytes)?;
        out.write_all(b"\x1b8\x1b[C")
    }

    fn clear(&self, out: &mut dyn Write, ctx: &ClearContext) -> io::Result<()> {
        // Away from the origin the renderer still writes the old cells,
        // which covers the pixels in terminals that tie them to cells.
        if !ctx.at_origin {
            return Ok(());
        }
        out.write_all(b"\x1b7")?;
        for row in 0..self.size.height {
            if row > 0 {
                out.write_all(b"\x1b[B")?;
            }
            write!(out, "\x1b[{}X", self.size.width)?;
        }
        out.write_all(b"\x1b8")
    }
}

macro_rules! raster_region {
    ($name:ident, $label:literal) => {
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct($label)
                    .field("id", &self.0.id)
                    .field("placement", &self.0.placement)
                    .field("size", &self.0.size)
                    .finish_non_exhaustive()
            }
        }

        impl $name {
            /// The image ID that the application supplied.
            pub fn image_id(&self) -> u32 {
                self.0.id
            }

            /// The placement ID. It is 1 unless
            /// [`with_placement`](Self::with_placement) set another value.
            pub fn placement_id(&self) -> u32 {
                self.0.placement
            }

            /// The size of the image in cells.
            pub fn size(&self) -> Size {
                self.0.size
            }

            /// Return a copy with another nonzero placement ID.
            ///
            /// The copy shares the encoded pixels. Each placement has its
            /// own [`Region::id`], so the copies can be on the screen together.
            pub fn with_placement(&self, placement: u32) -> io::Result<Self> {
                validate(self.0.id, placement, self.0.size)?;
                Ok(Self(Raster {
                    placement,
                    ..self.0.clone()
                }))
            }

            /// Borrow the encoded escape sequence.
            pub fn bytes(&self) -> &[u8] {
                &self.0.bytes
            }
        }

        impl Region for $name {
            fn id(&self) -> u64 {
                region_id(self.0.id, self.0.placement)
            }

            fn size(&self) -> Size {
                self.0.size
            }

            fn draw(&self, out: &mut dyn Write, _ctx: &DrawContext) -> io::Result<()> {
                self.0.draw(out)
            }

            fn clear(&self, out: &mut dyn Write, ctx: &ClearContext) -> io::Result<()> {
                self.0.clear(out, ctx)
            }
        }
    };
}

/// A Sixel image for [`SurfaceMut::place`].
///
/// The pixels are encoded one time. Each draw writes them at the top-left
/// cell, and a clear erases the cells of the area.
///
/// A Sixel image moves the cursor below its last row, and a terminal
/// scrolls when that row is the last one. Keep one row free below the image.
/// Clones share the encoded pixels.
///
/// [`SurfaceMut::place`]: uncurses::buffer::SurfaceMut::place
#[derive(Clone)]
pub struct SixelImage(Raster);

raster_region!(SixelImage, "SixelImage");

/// An iTerm2 inline image for [`SurfaceMut::place`].
///
/// The pixels are encoded as PNG one time. Each draw writes them at the
/// top-left cell, and a clear erases the cells of the area.
///
/// Some terminals move the cursor below the last row of the image. Keep one
/// row free below the image. Clones share the encoded pixels.
///
/// [`SurfaceMut::place`]: uncurses::buffer::SurfaceMut::place
#[derive(Clone)]
pub struct Iterm2Image(Raster);

raster_region!(Iterm2Image, "Iterm2Image");

impl Image {
    /// Prepare a native Kitty image with an application-supplied ID.
    ///
    /// `id` is a nonzero Kitty image ID. An upload with the same ID replaces
    /// the pixels in the terminal. `size` is the area in cells, and
    /// `cell_pixels` is the physical cell size in pixels. The placement ID
    /// is 1. Caller options remain unchanged.
    ///
    /// ```
    /// use std::sync::Arc;
    /// use uncurses::{buffer::SurfaceMut, screen::Screen};
    /// use uncurses_images::{Image, ImageOptions};
    ///
    /// let source = Image::from_rgb(1, 1, vec![255, 0, 0])?;
    /// let image = source.kitty(7, (4, 2).into(), (8, 16).into(), &ImageOptions::default())?;
    /// let mut screen = Screen::new(Vec::new(), (8, 4));
    /// screen.place((1, 1).into(), Arc::new(image.clone()));
    /// screen.render()?;
    /// assert!(String::from_utf8_lossy(screen.writer()).contains("a=p,i=7,p=1,"));
    /// assert!(image.uploaded());
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn kitty(
        &self,
        id: u32,
        size: Size,
        cell_pixels: Size,
        options: &ImageOptions,
    ) -> io::Result<KittyImage> {
        validate(id, 1, size)?;
        let pixels = self.rasterize(size, cell_pixels, options)?;
        Ok(KittyImage {
            id,
            placement: 1,
            size,
            upload: Arc::new(KittyUpload {
                bytes: kitty_upload(&pixels, id)?,
                uploaded: AtomicBool::new(false),
            }),
        })
    }

    /// Prepare a Sixel image with an application-supplied ID.
    ///
    /// `id` is a nonzero ID for [`Region::id`]. The palette follows the
    /// quantizer, dithering, and color limit of `options`. Other arguments
    /// follow [`kitty`](Self::kitty).
    pub fn sixel(
        &self,
        id: u32,
        size: Size,
        cell_pixels: Size,
        options: &ImageOptions,
    ) -> io::Result<SixelImage> {
        validate(id, 1, size)?;
        let pixels = self.rasterize(size, cell_pixels, options)?;
        let indexed = crate::quant::sixel(&pixels, options)?;
        Ok(SixelImage(Raster {
            id,
            placement: 1,
            size,
            bytes: sixel::encode(&indexed)?.into(),
        }))
    }

    /// Prepare an iTerm2 inline image with an application-supplied ID.
    ///
    /// `id` is a nonzero ID for [`Region::id`]. Other arguments follow
    /// [`kitty`](Self::kitty).
    pub fn iterm2(
        &self,
        id: u32,
        size: Size,
        cell_pixels: Size,
        options: &ImageOptions,
    ) -> io::Result<Iterm2Image> {
        validate(id, 1, size)?;
        let pixels = self.rasterize(size, cell_pixels, options)?;
        Ok(Iterm2Image(Raster {
            id,
            placement: 1,
            size,
            bytes: iterm2::encode(&pixels, size)?.into(),
        }))
    }
}

#[cfg(test)]
mod tests;
