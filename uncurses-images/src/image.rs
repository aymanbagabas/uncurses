//! Immutable source pixels and bounded rasterization.

use std::{io, sync::Arc};

use image::{DynamicImage, Rgb, RgbImage, RgbaImage, imageops, metadata::Cicp};
use uncurses::layout::Size;

use crate::{ImageOptions, geometry, invalid};

/// Immutable RGBA source pixels, shared by clones.
///
/// Source images accept at most 16,777,216 pixels and 16,384 pixels per axis.
/// Conversion and rasterization reserve their buffers within a 256 MiB budget.
/// Color conversion working memory remains subject to the image library's limits.
/// Rasterization counts the complete retained source, even with a smaller crop.
/// CICP-tagged decoded pixels use the image library's sRGB conversion.
#[derive(Clone, Debug)]
pub(crate) struct Source {
    pixels: Arc<RgbaImage>,
}

impl Source {
    /// Maximum source pixel count.
    pub(crate) const MAX_PIXELS: u64 = 16 * 1024 * 1024;
    /// Maximum raster pixel count.
    pub(crate) const MAX_RASTER_PIXELS: u64 = 4 * 1024 * 1024;
    /// Budget for explicit decode and raster buffers: 256 MiB.
    pub(crate) const MAX_BUFFER_BYTES: u64 = 256 * 1024 * 1024;
    /// Maximum source or raster dimension in pixels.
    pub(crate) const MAX_DIMENSION: u32 = 16_384;

    /// Adopt decoded pixels and convert them to sRGB RGBA.
    ///
    /// Zero dimensions, oversized dimensions, and excessive conversion buffers
    /// return `InvalidInput` before conversion.
    /// Supported CICP color spaces use color conversion before alpha compositing.
    /// Unsupported color spaces return `Unsupported`.
    /// The budget includes the source and the converted RGBA buffer.
    pub(crate) fn new(image: DynamicImage) -> io::Result<Self> {
        Ok(Self {
            pixels: Arc::new(Self::srgb_pixels(image)?),
        })
    }

    /// Copy and convert a borrowed source.
    ///
    /// The limits apply before the copy.
    pub(crate) fn from_dynamic(image: &DynamicImage) -> io::Result<Self> {
        Self::check_limits(image)?;
        Self::new(image.clone())
    }

    fn check_limits(image: &DynamicImage) -> io::Result<()> {
        let count = pixel_count(image.width(), image.height(), Self::MAX_PIXELS)?;
        check_budget(image.as_bytes().len() as u64 + count * 4)
    }

    fn srgb_pixels(mut image: DynamicImage) -> io::Result<RgbaImage> {
        Self::check_limits(&image)?;
        if image.color_space() != Cicp::SRGB {
            image
                .convert_color_space(Cicp::SRGB, Default::default(), image::ColorType::Rgba8)
                .map_err(|error| io::Error::new(io::ErrorKind::Unsupported, error))?;
        }
        Ok(image.into_rgba8())
    }

    /// Convert tightly packed sRGB bytes in RGB row order.
    ///
    /// The byte count must equal `width * height * 3`.
    #[cfg(test)]
    pub(crate) fn from_rgb(width: u32, height: u32, pixels: Vec<u8>) -> io::Result<Self> {
        let count = pixel_count(width, height, Self::MAX_PIXELS)?;
        if pixels.len() as u64 != count * 3 {
            return Err(invalid("RGB data must match the image dimensions"));
        }
        let pixels = RgbImage::from_raw(width, height, pixels)
            .ok_or_else(|| invalid("invalid RGB buffer"))?;
        Self::new(DynamicImage::ImageRgb8(pixels))
    }

    /// Adopt tightly packed sRGB bytes in RGBA row order.
    ///
    /// The byte count must equal `width * height * 4`.
    #[cfg(test)]
    pub(crate) fn from_rgba(width: u32, height: u32, pixels: Vec<u8>) -> io::Result<Self> {
        let count = pixel_count(width, height, Self::MAX_PIXELS)?;
        if pixels.len() as u64 != count * 4 {
            return Err(invalid("RGBA data must match the image dimensions"));
        }
        let pixels = RgbaImage::from_raw(width, height, pixels)
            .ok_or_else(|| invalid("invalid RGBA buffer"))?;
        Ok(Self {
            pixels: Arc::new(pixels),
        })
    }

    /// Source dimensions in pixels.
    pub(crate) fn dimensions(&self) -> (u32, u32) {
        self.pixels.dimensions()
    }

    /// Borrow the immutable source pixels.
    #[cfg(test)]
    pub(crate) fn pixels(&self) -> &RgbaImage {
        &self.pixels
    }

    /// Rasterize at the supplied physical cell resolution.
    ///
    /// Transparent pixels and unused space use `options.background`.
    /// A canvas larger than [`Self::MAX_RASTER_PIXELS`] pixels or
    /// [`Self::MAX_DIMENSION`] on an axis shrinks to fit and keeps its aspect
    /// ratio. The canvas keeps at least one pixel for each cell, and sizes
    /// still use the physical cell pixels.
    /// The resized image accepts at most [`Self::MAX_RASTER_PIXELS`] pixels.
    /// Cover and zoom resize the source crop before clipping it to the canvas.
    /// The buffer budget includes retained source pixels, the opaque crop,
    /// the destination, the resize result, the float intermediate, and filter weights.
    /// Options remain unchanged.
    pub(crate) fn rasterize(
        &self,
        size: Size,
        cell_pixels: Size,
        options: &ImageOptions,
    ) -> io::Result<RgbImage> {
        let canvas = (
            u32::from(size.width) * u32::from(cell_pixels.width),
            u32::from(size.height) * u32::from(cell_pixels.height),
        );
        let (width, height) = fit_canvas(canvas.0, canvas.1);
        if width < u32::from(size.width) || height < u32::from(size.height) {
            return Err(invalid("image dimensions exceed the supported range"));
        }
        let count = pixel_count(width, height, Self::MAX_RASTER_PIXELS)?;
        let geometry = geometry::resolve_with_canvas(
            self.dimensions(),
            size,
            (width, height),
            canvas,
            options,
        )?;
        self.sample_geometry((width, height), count, geometry, options)
    }

    pub(crate) fn sample(
        &self,
        size: Size,
        cell_pixels: Size,
        options: &ImageOptions,
        samples: (u32, u32),
    ) -> io::Result<RgbImage> {
        let count = pixel_count(samples.0, samples.1, Self::MAX_RASTER_PIXELS)?;
        let canvas = (
            u32::from(size.width) * u32::from(cell_pixels.width),
            u32::from(size.height) * u32::from(cell_pixels.height),
        );
        let geometry =
            geometry::resolve_with_canvas(self.dimensions(), size, samples, canvas, options)?;
        self.sample_geometry(samples, count, geometry, options)
    }

    fn sample_geometry(
        &self,
        (width, height): (u32, u32),
        count: u64,
        geometry: geometry::Geometry,
        options: &ImageOptions,
    ) -> io::Result<RgbImage> {
        let source = geometry.source;
        check_raster_budget(self.pixels.as_raw().len() as u64, count, &geometry)?;
        let mut result = RgbImage::from_pixel(width, height, Rgb(options.background));
        // Composite before filtering so transparent RGB does not create fringes.
        let opaque = RgbImage::from_fn(source.width, source.height, |x, y| {
            let rgba = self.pixels.get_pixel(source.x + x, source.y + y).0;
            let alpha = u32::from(rgba[3]);
            Rgb(std::array::from_fn(|i| {
                ((u32::from(rgba[i]) * alpha
                    + u32::from(options.background[i]) * (255 - alpha)
                    + 127)
                    / 255) as u8
            }))
        });
        let pixels = imageops::resize(&opaque, geometry.width, geometry.height, options.filter);
        imageops::replace(&mut result, &pixels, geometry.x, geometry.y);
        Ok(result)
    }
}

/// Shrink a canvas to the raster limits and keep its aspect ratio.
fn fit_canvas(width: u32, height: u32) -> (u32, u32) {
    let count = u64::from(width) * u64::from(height);
    let max = f64::from(Source::MAX_DIMENSION);
    let scale = (Source::MAX_RASTER_PIXELS as f64 / count as f64)
        .sqrt()
        .min(max / f64::from(width))
        .min(max / f64::from(height));
    if scale >= 1.0 {
        return (width, height);
    }
    (
        (f64::from(width) * scale) as u32,
        (f64::from(height) * scale) as u32,
    )
}

fn pixel_count(width: u32, height: u32, maximum: u64) -> io::Result<u64> {
    let count = u64::from(width) * u64::from(height);
    if width == 0
        || height == 0
        || width > Source::MAX_DIMENSION
        || height > Source::MAX_DIMENSION
        || count > maximum
    {
        return Err(invalid("image dimensions exceed the supported range"));
    }
    Ok(count)
}

fn check_budget(bytes: u64) -> io::Result<()> {
    if bytes > Source::MAX_BUFFER_BYTES {
        return Err(invalid("image buffers exceed the allocation limit"));
    }
    Ok(())
}

fn check_raster_budget(
    retained_bytes: u64,
    canvas_pixels: u64,
    geometry: &geometry::Geometry,
) -> io::Result<()> {
    let resized_count = pixel_count(geometry.width, geometry.height, Source::MAX_RASTER_PIXELS)?;
    let source = geometry.source;
    let source_count = u64::from(source.width) * u64::from(source.height);
    let filter_bytes = u64::from(source.width.max(source.height).next_power_of_two().max(4)) * 4;
    // Resize uses a float intermediate with source width and target height.
    check_budget(
        retained_bytes
            + source_count * 3
            + canvas_pixels * 3
            + resized_count * 3
            + u64::from(source.width) * u64::from(geometry.height) * 16
            + filter_bytes,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Crop, Fit};

    #[test]
    fn raster_budget_includes_retained_source_pixels() {
        for crop in [
            None,
            Some(Crop {
                x: 0,
                y: 0,
                width: 4096,
                height: 2048,
            }),
        ] {
            let geometry = geometry::resolve(
                (4096, 4096),
                (1024, 3000).into(),
                (1024, 3000),
                &ImageOptions {
                    fit: Fit::Stretch,
                    crop,
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(check_raster_budget(4096 * 4096 * 4, 1024 * 3000, &geometry).is_err());
        }
        for (height, fits) in [(2106, true), (2107, false)] {
            let geometry = geometry::resolve(
                (4096, 4096),
                Size::new(1024, height),
                (1024, u32::from(height)),
                &ImageOptions {
                    fit: Fit::Stretch,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(
                check_raster_budget(4096 * 4096 * 4, 1024 * u64::from(height), &geometry).is_ok(),
                fits,
            );
        }
    }

    #[test]
    fn linear_rgb_is_converted_to_srgb_before_compositing() {
        let mut source = DynamicImage::ImageRgba8(RgbaImage::from_pixel(
            1,
            1,
            image::Rgba([128, 128, 128, 128]),
        ));
        source
            .set_color_space(image::metadata::Cicp::SRGB_LINEAR)
            .unwrap();
        let image = Source::new(source).unwrap();
        assert_eq!(image.pixels().get_pixel(0, 0).0, [188, 188, 188, 128]);
        assert_eq!(image.pixels().color_space(), image::metadata::Cicp::SRGB);
        let raster = image
            .rasterize((1, 1).into(), (1, 1).into(), &ImageOptions::default())
            .unwrap();
        assert_eq!(raster.get_pixel(0, 0).0, [94, 94, 94]);
    }

    #[test]
    fn srgb_pixels_preserve_channels_and_linear_floats_preserve_precision() {
        let source =
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(1, 1, image::Rgba([128, 64, 32, 17])));
        assert_eq!(
            Source::new(source).unwrap().pixels().get_pixel(0, 0).0,
            [128, 64, 32, 17]
        );
        let mut linear = DynamicImage::ImageRgba32F(image::Rgba32FImage::from_pixel(
            1,
            1,
            image::Rgba([0.003, 0.003, 0.003, 0.5]),
        ));
        linear.set_color_space(Cicp::SRGB_LINEAR).unwrap();
        assert_eq!(
            Source::new(linear).unwrap().pixels().get_pixel(0, 0).0,
            [10, 10, 10, 128]
        );
    }

    #[test]
    fn unsupported_cicp_returns_an_explicit_error() {
        let mut source = DynamicImage::new_rgb8(1, 1);
        source.set_rgb_primaries(image::metadata::CicpColorPrimaries::Unspecified);
        assert_eq!(
            Source::new(source).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn raw_pixels_validate_dimensions_and_length() {
        let image = Source::from_rgb(2, 1, vec![1, 2, 3, 4, 5, 6]).unwrap();
        assert_eq!(image.pixels().as_raw(), &[1, 2, 3, 255, 4, 5, 6, 255]);
        for (width, height) in [(0, 1), (1, 0), (u32::MAX, u32::MAX), (5000, 5000)] {
            assert!(Source::from_rgb(width, height, vec![]).is_err());
            assert!(Source::from_rgba(width, height, vec![]).is_err());
        }
        assert!(Source::from_rgb(1, 1, vec![0; 4]).is_err());
        assert!(Source::from_rgba(1, 1, vec![0; 3]).is_err());
        assert!(Source::new(DynamicImage::new_rgb8(0, 1)).is_err());
    }

    #[test]
    fn rasterize_composites_alpha_and_leaves_options_unchanged() {
        let image = Source::from_rgba(1, 1, vec![255, 0, 0, 128]).unwrap();
        let options = ImageOptions {
            fit: Fit::Stretch,
            background: [0, 0, 255],
            ..Default::default()
        };
        let saved = options.clone();
        let raster = image
            .rasterize((2, 3).into(), (3, 4).into(), &options)
            .unwrap();
        assert_eq!(raster.dimensions(), (6, 12));
        assert!(raster.pixels().all(|p| p.0 == [128, 0, 127]));
        assert_eq!(options, saved);
    }

    #[test]
    fn crop_fit_and_background_have_exact_pixels() {
        let image = Source::from_rgb(2, 1, vec![255, 0, 0, 0, 0, 255]).unwrap();
        let options = ImageOptions {
            fit: Fit::Stretch,
            filter: imageops::FilterType::Nearest,
            crop: Some(Crop {
                x: 1,
                y: 0,
                width: 1,
                height: 1,
            }),
            ..Default::default()
        };
        let raster = image
            .rasterize((2, 2).into(), (1, 1).into(), &options)
            .unwrap();
        assert!(raster.pixels().all(|p| p.0 == [0, 0, 255]));
        let contained = image
            .rasterize(
                (2, 3).into(),
                (1, 1).into(),
                &ImageOptions {
                    filter: imageops::FilterType::Nearest,
                    background: [0, 255, 0],
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(contained.get_pixel(0, 0).0, [0, 255, 0]);
        assert_eq!(contained.get_pixel(0, 1).0, [255, 0, 0]);
        assert_eq!(contained.get_pixel(1, 1).0, [0, 0, 255]);
        assert_eq!(contained.get_pixel(0, 2).0, [0, 255, 0]);
    }

    #[test]
    fn cover_and_zoom_preserve_centered_pixel_boundaries() {
        for (width, height, fit, scale) in [
            (2, 1, Fit::Cover, 1.0),
            (1, 2, Fit::Cover, 1.0),
            (2, 2, Fit::Stretch, 1.5),
            (2, 2, Fit::Stretch, 2.0),
            (2, 2, Fit::Stretch, 4.0),
        ] {
            let pixels = RgbImage::from_fn(width, height, |x, y| {
                Rgb([
                    if x == 0 { 255 } else { 0 },
                    if y == 0 { 255 } else { 0 },
                    0,
                ])
            });
            let image = Source::new(DynamicImage::ImageRgb8(pixels)).unwrap();
            let options = ImageOptions {
                fit,
                scale,
                filter: imageops::FilterType::Nearest,
                ..Default::default()
            };
            let raster = image
                .rasterize((100, 100).into(), (1, 1).into(), &options)
                .unwrap();
            for (x, y, pixel) in raster.enumerate_pixels() {
                let expected = [
                    if width == 1 || x < 50 { 255 } else { 0 },
                    if height == 1 || y < 50 { 255 } else { 0 },
                    0,
                ];
                assert_eq!(
                    pixel.0, expected,
                    "{width}x{height}, {fit:?}, {scale}, {x},{y}"
                );
            }
        }
    }

    #[test]
    fn large_canvases_shrink_to_the_raster_limit() {
        let image = Source::from_rgba(1, 1, vec![255; 4]).unwrap();
        // 297x297 cells of 8x16 pixels need 11,290,752 pixels.
        let pixels = image
            .rasterize((297, 297).into(), (8, 16).into(), &ImageOptions::default())
            .unwrap();
        assert_eq!(pixels.dimensions(), (1448, 2896));
        // 1024 cells of 32 pixels exceed the axis limit.
        let pixels = image
            .rasterize((1024, 1).into(), (32, 16).into(), &ImageOptions::default())
            .unwrap();
        assert_eq!(pixels.dimensions(), (Source::MAX_DIMENSION, 8));
        // The original size stays in physical pixels: 128 of 2400 become
        // 109 of 2048 samples.
        let image = Source::from_rgba(128, 128, vec![255; 128 * 128 * 4]).unwrap();
        let options = ImageOptions {
            fit: crate::Fit::Original,
            ..ImageOptions::default()
        };
        let pixels = image
            .rasterize((100, 50).into(), (24, 48).into(), &options)
            .unwrap();
        assert_eq!(pixels.dimensions(), (2048, 2048));
        let lit = |pixels: &RgbImage| {
            pixels
                .rows()
                .filter(|row| row.clone().any(|p| p.0 != [0; 3]))
                .count()
        };
        assert_eq!(lit(&pixels), 109);
    }

    #[test]
    fn invalid_raster_requests_return_errors() {
        let image = Source::from_rgba(1, 1, vec![255; 4]).unwrap();
        for size in [
            Size::ZERO,
            Size::new(0, 1),
            Size::new(1, 0),
            Size::new(u16::MAX, u16::MAX),
        ] {
            assert!(
                image
                    .rasterize(size, (8, 16).into(), &ImageOptions::default())
                    .is_err()
            );
        }
        assert!(
            image
                .rasterize((1, 1).into(), Size::ZERO, &ImageOptions::default())
                .is_err()
        );
        for options in [
            ImageOptions {
                scale: 0.0,
                ..Default::default()
            },
            ImageOptions {
                scale: f64::NAN,
                ..Default::default()
            },
            ImageOptions {
                scale: f64::INFINITY,
                ..Default::default()
            },
            ImageOptions {
                scale: f64::MAX,
                ..Default::default()
            },
            ImageOptions {
                scale: 2049.0,
                ..Default::default()
            },
            ImageOptions {
                aspect_ratio: Some((0, 1)),
                ..Default::default()
            },
            ImageOptions {
                crop: Some(Crop {
                    x: u32::MAX,
                    y: 0,
                    width: 2,
                    height: 1,
                }),
                ..Default::default()
            },
        ] {
            let saved = options.clone();
            assert!(
                image
                    .rasterize((1, 1).into(), (1, 1).into(), &options)
                    .is_err()
            );
            assert_eq!(options.scale.to_bits(), saved.scale.to_bits());
            assert_eq!(options.crop, saved.crop);
        }
    }
}
