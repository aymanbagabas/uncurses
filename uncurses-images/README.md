# uncurses-images

Image processing and cell-based terminal images for [`uncurses`](../uncurses/).

Pass decoded `image::DynamicImage` pixels to the renderer. It fits and
rasterizes each image for a cell area. Supported CICP color spaces convert to
sRGB before alpha compositing. Input pixels and options stay unchanged.

The renderer manages placements on one screen. `draw` returns an `ImageId`;
use it to delete that placement. `screen.render()` commits the frame:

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

`Probe::new(env, size)` captures the current window size and queries cell and
window dimensions. Compose it with the core probe under one Primary DA
terminator. Pass replies and resize events to `Capabilities::record`.
Cell-size reports take priority over window estimates. The default estimate
is 8 by 16 pixels. Copy the latest estimate to `ImageOptions::cell_pixels`
before each draw.

The screen supplies the color profile and width policy. The renderer draws
ordinary cells, so composition, clipping, and diff rendering apply. Call
`delete` before you draw a replacement or move an image.

Run `cargo run -p examples --example images -- [image]` to show an image
with each symbol set.
