# uncurses-images

Image processing and cell-based terminal images for [`uncurses`](../uncurses/).

Applications supply decoded `image::DynamicImage` pixels and apply file
metadata before drawing. The renderer fits and rasterizes each image for a
block of cells. Supported CICP color spaces convert to sRGB before alpha
compositing. Input pixels and options stay unchanged.

`Renderer::new(&caps)` selects the best confirmed protocol. The renderer
manages image placements on one screen. `draw` returns an `ImageId`; use it to
delete that placement. `screen.render()` commits the frame:

```rust
use image::{DynamicImage, Rgb, RgbImage};
use uncurses::{layout::Size, screen::Screen};
use uncurses_images::{Capabilities, ImageOptions, Renderer};

fn main() -> std::io::Result<()> {
    let pixels = DynamicImage::ImageRgb8(RgbImage::from_pixel(1, 1, Rgb([255, 0, 0])));
    let mut screen = Screen::new(Vec::new(), (40, 12));
    let caps = Capabilities::default();
    let mut renderer = Renderer::new(&caps);
    let options = ImageOptions {
        cell_pixels: caps.cell_pixels(),
        ..ImageOptions::default()
    };
    let id = renderer.draw(&mut screen, &pixels, Size::new(24, 8), (4, 2), &options)?;
    screen.render()?;
    renderer.delete(&mut screen, id)?;
    screen.render()?;
    Ok(())
}
```

Symbols approximate pixels with text glyphs and colors. Any terminal can show
them. `ImageOptions::symbols` selects glyph families, such as half blocks,
quadrants, Braille, or ASCII. Indexed profiles use Floyd-Steinberg dithering in
Oklab. Set `ImageOptions::dither` to `false` to turn it off.

Kitty placeholders work when a Kitty feature query returns `U=1` and the
screen uses true-color output. Placeholder images accept 1 through 297 cells
on each axis. `Renderer::new` selects placeholders directly or through tmux.
It uses symbols in GNU Screen, which does not keep placeholder cells intact.
It also uses symbols for each draw that placeholders cannot show. To force
placeholders, pass `Protocol::KittyPlaceholders(KittyPlaceholders::new(passthrough))`
to `Renderer::with_protocol`. A forced draw that placeholders cannot show
returns an error.

`Probe::new(env, size)` captures the environment and current window size. It
queries Kitty graphics features and cell and window dimensions. Compose it
with the core probe under one Primary DA terminator. Pass replies and resize
events to `Capabilities::record`. A reply with `U=1` confirms placeholders.
Any other reply to the Kitty query confirms native Kitty graphics. Cell-size
reports take priority over window estimates; the default estimate is 8 by 16
pixels. Copy the latest estimate to `ImageOptions::cell_pixels` before each
draw.

The screen supplies the color profile and width policy. The renderer draws
ordinary cells for symbols and placeholders, so composition, clipping, and
diff rendering apply. `delete` releases the Kitty image and clears glyphs whose
visible cells still show the placement. Cells drawn over it stay. `delete_all`
removes every placement that this renderer owns.

Run `cargo run -p examples --example images -- [image]` to compare symbols
with the selected protocol.
