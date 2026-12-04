# uncurses-images

Image processing, cell-based images, and native terminal images for
[`uncurses`](../uncurses/).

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

Three outputs draw an image as a region. The application places a region on a
surface with `place`, and the renderer draws, moves, and clears it with the
other cells:

- `Image::kitty` makes a `KittyImage`. Clones share one upload, so a move sends
  only a new placement. Clearing a region deletes its placement. The pixels
  stay in the terminal until `KittyImage::remove`.
- `Image::sixel` makes a `SixelImage`, and `Image::iterm2` makes an
  `Iterm2Image`. Each one encodes its pixels once.

The application supplies every image ID. Native regions need the cell size in
pixels, which `Program::request_cell_pixel_size` reports.

`Images` selects a protocol for each image and caches the output. Selection
prefers Kitty placeholders, native Kitty, iTerm2, Sixel, and then symbols.
`ImageCapabilities` derives the support from the capability reports, the
terminal name, and the environment. Add `ImageCapabilities::query` to the
capability probe to detect Kitty graphics. Unknown support selects symbols.
Inside tmux, selection permits only placeholders and symbols. Placeholders
need a Kitty graphics reply through tmux, which needs `allow-passthrough`.
Inside GNU Screen, selection uses symbols.

`Probe` queries Kitty graphics support and the cell size in pixels. It follows
the core probe pattern: write it after the core probe, append one Primary DA
terminator, flush once, and pass each reply to its `Capabilities` record. In
tmux, the Kitty query passes through to the outer terminal.

The `dither` and `quant` modules map pixels to palettes. They include ordered
and error-diffusion dithering, plus Wu and k-means palette generation.

Run these examples to see each path:

- `cargo run -p examples --example images -- [image]` shows symbols and
  placeholders.
- `cargo run -p examples --example images_auto -- [image]` selects a protocol
  automatically.
- `cargo run -p examples --example images_drag -- [image]` moves a native
  region.
