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
position. `draw` sends the pixels to the terminal on first use, then copies
the image cells to the screen. Call it in each frame that shows the image.
A draw at a new position moves the image. `clear` blanks the image cells and
releases the terminal resource, so a later draw sends the pixels again. A
move or a clear blanks only the cells that still hold the image. Both
methods stage their commands in the `Screen`, and `screen.render()` writes
them before the cell changes. After the terminal loses its graphics state,
such as after a resume, clear the image and draw it again. Both image types
draw ordinary cells, so normal composition, clipping, and diffing apply:

- `SymbolImage` approximates the pixels with text glyphs and colors. Any
  terminal can show it. `ImageOptions::symbols` selects the glyph families,
  such as half blocks, quadrants, Braille, or ASCII. It changes only cells.
- `PlaceholderImage` makes Kitty Unicode placeholder cells. Its first draw
  sends the pixels and a virtual placement. Its clear releases them. Kitty
  placeholders need a true-color profile.

`Probe::new(env, size)` takes the environment and the current window size,
such as `program.get_window_size()?`. The probe queries Kitty graphics support,
the cell size in pixels, and the window size in pixels and in cells. Its
`Capabilities` record starts with the cell size estimate from `size`.
It follows the core probe pattern: write
it after the core probe, append one Primary DA terminator, flush once, and pass
each reply to its `Capabilities` record. Pass `Event::Resize` events too.
Cell size reports take priority. Otherwise, the record divides window pixels
by window cells, with the latest resize estimate as a fallback. If no size is
known, it uses 8 by 16 pixels.

`Protocol::from_screen(&caps, &screen)` prepares any number of images for the
probed terminal. It keeps the probed capabilities, the screen's color profile,
and the screen's text-width policy. `Protocol::new(&caps, profile, width_mode,
eaw_wide)` takes the color profile and the text-width policy directly:

```rust
let protocol = Protocol::from_screen(&caps, &screen);
let mut image = protocol.image(id, &source, size, &options)?;
image.draw(&mut screen, (4, 2))?;
screen.render()?;
image.clear(&mut screen)?;
screen.render()?;
```

`Protocol::image` returns an `AnyImage`. It selects Kitty placeholders when the
Kitty graphics query succeeds, the screen uses true color, and the size fits
the diacritic table: 297 rows and 297 columns. Otherwise, it selects symbols.
The screen's color profile stays unchanged. In tmux, the protocol forwards
image commands through passthrough, and each cell keeps its complete
coordinates for pane overlays. In GNU Screen, the probe selects symbols.
Create a new protocol after the capabilities or the screen's color and width
settings change.

On an indexed color profile, symbols use Floyd-Steinberg dithering in Oklab.
Set `ImageOptions::dither` to `false` to turn it off.

Run `cargo run -p examples --example images -- [image]` to compare symbols
with the selected protocol.
