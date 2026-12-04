//! Shared palette validation and Oklab mapping.

use std::{any::Any, io};

use image::RgbImage;
use quantette::{
    PaletteBuf,
    color_map::NearestNeighborColorMap,
    color_space::srgb8_to_oklab,
    deps::palette::{Oklab, Srgb},
};

use crate::invalid;

pub(crate) type ColorMap = NearestNeighborColorMap<Oklab, f32, 3>;

pub(crate) fn same<T: Any + PartialEq>(value: &T, other: &dyn Any) -> bool {
    other.downcast_ref::<T>() == Some(value)
}

pub(crate) fn validate_palette(palette: &[[u8; 3]]) -> io::Result<()> {
    if palette.is_empty() || palette.len() > 256 {
        return Err(invalid("palette must contain 1 through 256 colors"));
    }
    Ok(())
}

pub(crate) fn validate_indices(indices: &[u8], count: usize, palette_len: usize) -> io::Result<()> {
    if indices.len() != count || indices.iter().any(|&i| usize::from(i) >= palette_len) {
        return Err(invalid(
            "mapping must return one valid palette index per pixel",
        ));
    }
    Ok(())
}

pub(crate) fn colors(pixels: &RgbImage) -> Vec<Oklab> {
    let rgb: Vec<_> = pixels
        .pixels()
        .map(|c| Srgb::new(c[0], c[1], c[2]))
        .collect();
    srgb8_to_oklab(&rgb)
}

pub(crate) fn color_map(palette: &[[u8; 3]]) -> io::Result<ColorMap> {
    Ok(ColorMap::new(palette_colors(palette)?))
}

fn palette_colors(palette: &[[u8; 3]]) -> io::Result<PaletteBuf<Oklab>> {
    validate_palette(palette)?;
    let rgb: Vec<_> = palette
        .iter()
        .map(|c| Srgb::new(c[0], c[1], c[2]))
        .collect();
    PaletteBuf::new(srgb8_to_oklab(&rgb)).map_err(|error| invalid(error.to_string().as_str()))
}
