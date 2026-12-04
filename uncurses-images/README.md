# uncurses-images

Image processing and cell-based terminal images for [`uncurses`](../uncurses/).

`Image` decodes PNG and JPEG files, plus GIF and WebP with their features. It
crops, fits, scales, and rasterizes the pixels for a block of cells. Options
stay unchanged when you pass them to an image method.

Embedded RGB and grayscale ICC profiles are converted to sRGB. Profiles can
be at most 1 MiB. The decoded pixels must match the profile's color space.
For PNG, a CICP tag takes priority over an ICC profile.

Two outputs draw an image as ordinary cells, so normal composition, clipping,
and diffing apply:

- `Image::symbols` approximates the pixels with text glyphs and colors. Any
  terminal can show it. `SymbolSet` selects the glyph families, such as half
  blocks, quadrants, Braille, or ASCII.
- `Image::kitty_placeholder` makes Kitty Unicode placeholder cells for an image
  ID that the application supplies. `PlaceholderImages` uploads the pixels
  before the frame that shows the cells, deletes them on request, and sends
  all uploads again after the terminal loses its graphics state. Kitty
  placeholders need a true-color profile. After a partial write error,
  complete an image operation on the same stream before writing other bytes.
  If the terminal resets or the stream changes, call `reset_pending` before
  `upload_all`.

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

`Capabilities::protocol(screen.color_profile())` selects Kitty placeholders
when the Kitty graphics and placeholder queries succeed and the screen uses
true color. Kitty versions from 0.28 and known Ghostty and Rio identities
support the placeholder protocol before feature queries were added. It selects
symbols otherwise.
`PlaceholderImages::from_capabilities(&caps)` forwards image commands through
tmux and keeps complete coordinates in each cell for pane overlays. In GNU
Screen, the probe selects symbols.

On an indexed color profile, symbols use Floyd-Steinberg dithering in Oklab.
Set `ImageOptions::dither` to `false` to turn it off.

Run `cargo run -p examples --example images -- [image]` to compare symbols
with the selected protocol.
