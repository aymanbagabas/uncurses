//! Palette mapping for symbol output on indexed color profiles.

use std::io;

use image::RgbImage;
use quantette::{
    ImageRef, PaletteBuf, color_map::NearestNeighborColorMap, color_space::srgb8_to_oklab,
    deps::palette::Srgb, dither::FloydSteinberg,
};

use crate::invalid;

/// Replace each pixel with a palette color through Floyd-Steinberg
/// diffusion in Oklab.
pub(crate) fn dither(pixels: &mut RgbImage, palette: &[[u8; 3]]) -> io::Result<()> {
    let oklab = |colors: &mut dyn Iterator<Item = [u8; 3]>| {
        srgb8_to_oklab(
            &colors
                .map(|[r, g, b]| Srgb::new(r, g, b))
                .collect::<Vec<_>>(),
        )
    };
    let map = NearestNeighborColorMap::new(
        PaletteBuf::new(oklab(&mut palette.iter().copied()))
            .map_err(|error| invalid(&error.to_string()))?,
    );
    let colors = oklab(&mut pixels.pixels().map(|pixel| pixel.0));
    let image = ImageRef::new(pixels.width(), pixels.height(), &colors)
        .map_err(|error| invalid(&error.to_string()))?;
    let (_, indices) = FloydSteinberg::default()
        .dither_image_to_indexed(image, &map)
        .into_parts();
    for (pixel, index) in pixels.pixels_mut().zip(indices) {
        pixel.0 = palette[usize::from(index)];
    }
    Ok(())
}
