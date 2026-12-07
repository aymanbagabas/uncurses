# uncurses-images

Image processing and cell-based terminal images for [`uncurses`](../uncurses/).

Applications supply decoded `image::DynamicImage` pixels and apply file
metadata before image preparation. Each protocol crops, fits, scales, and
rasterizes those pixels for a block of cells. Supported CICP color spaces
convert to sRGB before alpha compositing. Input pixels and options stay
unchanged.

`Protocol::from(&caps)` selects symbols and captures the output settings.
`Protocol::symbols(&caps)` selects symbols directly. The protocol prepares
any number of images:

```rust
use image::{DynamicImage, Rgb, RgbImage};
use uncurses::{screen::Screen, text::TextSurface};
use uncurses_images::{Capabilities, ImageOptions, Protocol};

fn main() -> std::io::Result<()> {
    let pixels = DynamicImage::ImageRgb8(RgbImage::from_pixel(1, 1, Rgb([255, 0, 0])));
    let mut screen = Screen::new(Vec::new(), (40, 12));
    let mut caps = Capabilities::default();
    caps.set_color_profile(screen.color_profile());
    caps.set_width_policy(screen.width_policy());
    let protocol = Protocol::from(&caps);
    let mut image = protocol.new_image(&pixels, (24, 8).into(), &ImageOptions::default())?;
    image.draw(&mut screen, (4, 2))?;
    screen.render()?;
    image.clear(&mut screen)?;
    screen.render()?;
    Ok(())
}
```

Symbols approximate pixels with text glyphs and colors. Any terminal can show
them. `ImageOptions::symbols` selects glyph families, such as half blocks,
quadrants, Braille, or ASCII. Indexed profiles use Floyd-Steinberg dithering in
Oklab. Set `ImageOptions::dither` to `false` to turn it off.

`Probe::new(env, size, profile, policy)` captures the current window size,
color profile, and text-width policy. It queries cell and window dimensions.
Compose it with the core probe under one Primary DA terminator. Pass replies
and resize events to `Capabilities::record`. Cell-size reports take priority
over window estimates. The default estimate is 8 by 16 pixels.

After destination settings change, update the capabilities and create a new
protocol. Existing protocols and images keep their captured settings.

`Image` exposes `size()`, `protocol()`, and `cells()`. `protocol()` borrows the
captured protocol. `draw` shows the image at one position, and a new position
moves it. `clear` removes cells that still hold the image. Both methods stage
output for `screen.render()`. Symbols use ordinary cells, so composition,
clipping, and diff rendering apply.

Run `cargo run -p examples --example images -- [image]` to show an image
with each symbol set.
