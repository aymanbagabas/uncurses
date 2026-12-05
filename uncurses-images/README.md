# uncurses-images

Image processing and cell-based terminal images for [`uncurses`](../uncurses/).

Sources are `image::DynamicImage` values. `decode` and `open` read PNG and
JPEG files, plus GIF and WebP with their features. They apply EXIF orientation
and convert the pixels to sRGB. Each image type crops, fits, scales, and
rasterizes the source for a block of cells. Options stay unchanged when you
pass them to an image method.

Embedded RGB and grayscale ICC profiles are converted to sRGB. Profiles can
be at most 1 MiB. The decoded pixels must match the profile's color space.
For PNG, a CICP tag takes priority over an ICC profile.

Each image type implements the `Image` trait:

```rust
pub trait Image {
    fn id(&self) -> u32;
    fn size(&self) -> Size;
    fn draw<W: Write>(&mut self, screen: &mut Screen<W>, at: impl Into<Position>)
    -> io::Result<()>;
    fn clear<W: Write>(&mut self, screen: &mut Screen<W>) -> io::Result<()>;
}
```

The application supplies the ID. One image handle shows the image at one
position. `draw` copies the image cells to the screen. Call it in each frame
that shows the image. A draw at a new position moves the image. `clear`
blanks the image cells. A move or a clear blanks only the cells that still
hold the image. Image types that use terminal resources send them on the
first draw and release them on clear. Both methods stage their commands in
the `Screen`, and `screen.render()` writes them before the cell changes.

`SymbolImage` approximates the pixels with text glyphs and colors. Any
terminal can show it. It draws ordinary cells, so normal composition,
clipping, and diffing apply. `ImageOptions::symbols` selects the glyph
families, such as half blocks, quadrants, Braille, or ASCII:

```rust
let mut image = SymbolImage::new(id, &source, size, &options, &screen)?;
image.draw(&mut screen, (4, 2))?;
screen.render()?;
image.clear(&mut screen)?;
screen.render()?;
```

On an indexed color profile, symbols use Floyd-Steinberg dithering in Oklab.
Set `ImageOptions::dither` to `false` to turn it off.

Run `cargo run -p examples --example images -- [image]` to show an image
with each symbol set.
