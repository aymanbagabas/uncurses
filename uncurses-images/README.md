# uncurses-images

Image processing and cell-based terminal images for [`uncurses`](../uncurses/).

`Image` decodes PNG and JPEG files, plus GIF and WebP with their features. It
crops, fits, scales, and rasterizes the pixels for a block of cells. Options
stay unchanged when you pass them to an image method.

Two outputs draw an image as ordinary cells, so normal composition, clipping,
and diffing apply:

- `Image::symbols` approximates the pixels with text glyphs and colors. Any
  terminal can show it. `SymbolSet` selects the glyph families, such as half
  blocks, quadrants, Braille, or ASCII.
- `Image::kitty_placeholder` makes Kitty Unicode placeholder cells for an image
  ID that the application supplies. `PlaceholderImages` uploads the pixels
  before the frame that shows the cells, deletes them on request, and sends
  all uploads again after the terminal loses its graphics state. Kitty
  placeholders need a true-color profile.

`Probe` queries Kitty graphics support and the cell size in pixels. It follows
the core probe pattern: write it after the core probe, append one Primary DA
terminator, flush once, and pass each reply to its `Capabilities` record. In
tmux, the Kitty query passes through to the outer terminal.

The `dither` and `quant` modules map pixels to palettes. They include ordered
and error-diffusion dithering, plus Wu and k-means palette generation.

Run `cargo run -p examples --example images -- [image]` to show an image both
ways.
