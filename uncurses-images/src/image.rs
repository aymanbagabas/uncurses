//! Bounded image decoding and immutable source pixels.

use std::{
    fs::File,
    io::{self, Read},
    path::Path,
    sync::Arc,
};

use image::{DynamicImage, ImageDecoder, Rgb, RgbImage, RgbaImage, imageops, metadata::Cicp};
use moxcms::{ColorProfile, DataColorSpace, Layout, ParsingOptions, TransformOptions};
use uncurses::layout::Size;

use crate::{ImageOptions, geometry, invalid};

/// Decode a file into sRGB RGBA pixels and apply its EXIF orientation.
///
/// The file can contain at most 32 MiB. All [`decode`] limits apply.
pub fn open(path: impl AsRef<Path>) -> io::Result<DynamicImage> {
    Source::open(path).map(Source::into_dynamic)
}

/// Decode bytes into sRGB RGBA pixels and apply EXIF orientation.
///
/// The enabled `image` format features select the decoder.
/// PNG CICP tags and embedded ICC profiles select the source color space
/// before conversion to sRGB. PNG CICP tags take precedence.
/// ICC profiles accept at most 1 MiB and must match the decoded pixel format.
/// Unsupported CICP values return `Unsupported`; corrupt tags return an input error.
///
/// Sources accept at most 16,777,216 pixels and 16,384 pixels per axis.
/// Decoding reserves its buffers within a 256 MiB budget.
pub fn decode(bytes: &[u8]) -> io::Result<DynamicImage> {
    Source::decode(bytes).map(Source::into_dynamic)
}

/// Decode bytes with an explicit image format.
///
/// The enabled format features and all [`decode`] limits apply.
///
/// ```
/// use uncurses_images::ImageFormat;
///
/// let mut png = std::io::Cursor::new(Vec::new());
/// image::DynamicImage::new_rgb8(2, 3).write_to(&mut png, ImageFormat::Png)?;
/// let decoded = uncurses_images::decode_with_format(png.get_ref(), ImageFormat::Png)?;
/// assert_eq!((decoded.width(), decoded.height()), (2, 3));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn decode_with_format(bytes: &[u8], format: image::ImageFormat) -> io::Result<DynamicImage> {
    Source::decode_with_format(bytes, format).map(Source::into_dynamic)
}

/// Immutable RGBA source pixels, shared by clones.
///
/// Source images accept at most 16,777,216 pixels and 16,384 pixels per axis.
/// Decoding reserves space for decoded pixels, RGBA conversion, and orientation
/// within a 256 MiB budget. Decoder and color conversion working memory remain
/// subject to their libraries' limits.
/// Rasterization counts the complete retained source, even with a smaller crop.
/// CICP-tagged decoded pixels use the image library's sRGB conversion.
#[derive(Clone, Debug)]
pub(crate) struct Source {
    pixels: Arc<RgbaImage>,
}

impl Source {
    /// Maximum encoded file length: 32 MiB.
    pub(crate) const MAX_ENCODED_BYTES: u64 = 32 * 1024 * 1024;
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

    fn into_dynamic(self) -> DynamicImage {
        DynamicImage::ImageRgba8(Arc::unwrap_or_clone(self.pixels))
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

    /// Decode a file and apply its EXIF orientation.
    ///
    /// Reads at most [`Self::MAX_ENCODED_BYTES`] plus one byte before rejection.
    pub(crate) fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = File::open(path)?;
        if file.metadata()?.len() > Self::MAX_ENCODED_BYTES {
            return Err(invalid("encoded image exceeds the input limit"));
        }
        let mut bytes = Vec::new();
        file.take(Self::MAX_ENCODED_BYTES + 1)
            .read_to_end(&mut bytes)?;
        Self::decode(&bytes)
    }

    /// Decode bytes with the enabled `image` formats and apply EXIF orientation.
    ///
    /// PNG CICP tags and embedded ICC profiles select the source color space
    /// before conversion to sRGB. PNG CICP tags take precedence.
    /// ICC profiles accept at most 1 MiB and must match the decoded pixel format.
    /// Conversion preserves the decoded sample precision until the final RGBA8 output.
    /// Unsupported CICP values return `Unsupported`; corrupt tags return an input error.
    pub(crate) fn decode(bytes: &[u8]) -> io::Result<Self> {
        Self::decode_format(bytes, None)
    }

    /// Decode bytes with an explicit image format and apply EXIF orientation.
    ///
    /// The enabled format features and all [`decode`](Self::decode) limits apply.
    pub(crate) fn decode_with_format(bytes: &[u8], format: image::ImageFormat) -> io::Result<Self> {
        Self::decode_format(bytes, Some(format))
    }

    fn decode_format(bytes: &[u8], format: Option<image::ImageFormat>) -> io::Result<Self> {
        if bytes.len() as u64 > Self::MAX_ENCODED_BYTES {
            return Err(invalid("encoded image exceeds the input limit"));
        }
        let (color_space, png_icc) = png_color_space(bytes)?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(Self::MAX_DIMENSION);
        limits.max_image_height = Some(Self::MAX_DIMENSION);
        limits.max_alloc = Some(Self::MAX_BUFFER_BYTES);
        let mut reader = match format {
            Some(format) => image::ImageReader::with_format(io::Cursor::new(bytes), format),
            None => image::ImageReader::new(io::Cursor::new(bytes)).with_guessed_format()?,
        };
        reader.limits(limits.clone());
        let decoder = reader.into_decoder().map_err(io::Error::other)?;
        Self::decode_pixels(decoder, limits, bytes.len() as u64, color_space, png_icc)
    }

    fn decode_pixels(
        mut decoder: impl ImageDecoder,
        mut limits: image::Limits,
        encoded_bytes: u64,
        color_space: Option<Cicp>,
        png_icc: bool,
    ) -> io::Result<Self> {
        let (width, height) = decoder.dimensions();
        let count = pixel_count(width, height, Self::MAX_PIXELS)?;
        // Reserve the output explicitly: into_decoder does not reserve it.
        // RGBA conversion and rotated output can each require another buffer.
        limits
            .reserve(decoder.total_bytes())
            .and_then(|()| limits.reserve(count * 8))
            .and_then(|()| limits.reserve(encoded_bytes * 2))
            .map_err(io::Error::other)?;
        decoder
            .set_limits(limits.clone())
            .map_err(io::Error::other)?;
        let profile = if color_space.is_none() {
            let profile = decoder.icc_profile().map_err(io::Error::other)?;
            if png_icc && profile.is_none() {
                return Err(invalid("PNG ICC profile could not be decoded"));
            }
            if let Some(profile) = &profile {
                if profile.len() > MAX_ICC_BYTES {
                    return Err(invalid("ICC profile exceeds the input limit"));
                }
                limits
                    .reserve(profile.len() as u64 * 2)
                    .map_err(io::Error::other)?;
            }
            profile
        } else {
            None
        };
        let orientation = decoder.orientation().map_err(io::Error::other)?;
        let mut decoded = DynamicImage::from_decoder(decoder).map_err(io::Error::other)?;
        if let Some(color_space) = color_space {
            decoded
                .set_color_space(color_space)
                .map_err(|error| io::Error::new(io::ErrorKind::Unsupported, error))?;
        }
        if let Some(profile) = profile {
            decoded = convert_icc(decoded, &profile)?;
        }
        let mut rgba = DynamicImage::ImageRgba8(Self::srgb_pixels(decoded)?);
        rgba.apply_orientation(orientation);
        Self::new(rgba)
    }

    /// Source dimensions in pixels, after orientation.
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
        options: &ImageOptions,
        samples: (u32, u32),
    ) -> io::Result<RgbImage> {
        let count = pixel_count(samples.0, samples.1, Self::MAX_RASTER_PIXELS)?;
        let canvas = (
            u32::from(size.width) * u32::from(options.cell_pixels.0),
            u32::from(size.height) * u32::from(options.cell_pixels.1),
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

const MAX_ICC_BYTES: usize = 1024 * 1024;

fn convert_icc(image: DynamicImage, bytes: &[u8]) -> io::Result<DynamicImage> {
    let profile = ColorProfile::new_from_slice_with_options(
        bytes,
        ParsingOptions {
            max_profile_size: MAX_ICC_BYTES + 1,
            max_allowed_clut_size: 262_144,
            ..ParsingOptions::default()
        },
    )
    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let (layout, expected, is_16) = match &image {
        DynamicImage::ImageLuma8(_) => (Layout::Gray, DataColorSpace::Gray, false),
        DynamicImage::ImageLumaA8(_) => (Layout::GrayAlpha, DataColorSpace::Gray, false),
        DynamicImage::ImageRgb8(_) => (Layout::Rgb, DataColorSpace::Rgb, false),
        DynamicImage::ImageRgba8(_) => (Layout::Rgba, DataColorSpace::Rgb, false),
        DynamicImage::ImageLuma16(_) => (Layout::Gray, DataColorSpace::Gray, true),
        DynamicImage::ImageLumaA16(_) => (Layout::GrayAlpha, DataColorSpace::Gray, true),
        DynamicImage::ImageRgb16(_) => (Layout::Rgb, DataColorSpace::Rgb, true),
        DynamicImage::ImageRgba16(_) => (Layout::Rgba, DataColorSpace::Rgb, true),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unsupported ICC pixel format",
            ));
        }
    };
    if profile.color_space != expected {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "ICC profile does not match the decoded pixel format",
        ));
    }
    let srgb = ColorProfile::new_srgb();
    let width = image.width();
    let height = image.height();
    let count = usize::try_from(u64::from(width) * u64::from(height))
        .map_err(|_| invalid("image dimensions exceed the address space"))?;
    if is_16 {
        let source = match &image {
            DynamicImage::ImageLuma16(pixels) => pixels.as_raw(),
            DynamicImage::ImageLumaA16(pixels) => pixels.as_raw(),
            DynamicImage::ImageRgb16(pixels) => pixels.as_raw(),
            DynamicImage::ImageRgba16(pixels) => pixels.as_raw(),
            _ => unreachable!(),
        };
        let transform = profile
            .create_transform_16bit(layout, &srgb, Layout::Rgba, TransformOptions::default())
            .map_err(|error| io::Error::new(io::ErrorKind::Unsupported, error))?;
        let mut output = vec![0u16; count * 4];
        transform
            .transform(source, &mut output)
            .map_err(io::Error::other)?;
        let pixels = image::ImageBuffer::from_raw(width, height, output)
            .ok_or_else(|| invalid("invalid ICC output buffer"))?;
        Ok(DynamicImage::ImageRgba16(pixels))
    } else {
        let transform = profile
            .create_transform_8bit(layout, &srgb, Layout::Rgba, TransformOptions::default())
            .map_err(|error| io::Error::new(io::ErrorKind::Unsupported, error))?;
        let mut output = vec![0u8; count * 4];
        transform
            .transform(image.as_bytes(), &mut output)
            .map_err(io::Error::other)?;
        let pixels = RgbaImage::from_raw(width, height, output)
            .ok_or_else(|| invalid("invalid ICC output buffer"))?;
        Ok(DynamicImage::ImageRgba8(pixels))
    }
}

fn png_color_space(bytes: &[u8]) -> io::Result<(Option<Cicp>, bool)> {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Ok((None, false));
    }
    let mut color_space = None;
    let mut icc = false;
    let mut pixels_started = false;
    let mut chunks = &bytes[8..];
    while chunks.len() >= 12 {
        let length = u32::from_be_bytes(chunks[..4].try_into().unwrap()) as usize;
        let Some(chunk_length) = length.checked_add(12).filter(|&size| size <= chunks.len()) else {
            break;
        };
        if &chunks[4..8] == b"cICP" {
            if length != 4 || color_space.is_some() || pixels_started {
                return Err(invalid(
                    "PNG cICP must occur once before image data with four bytes",
                ));
            }
            if png_crc32(&chunks[4..12]) != u32::from_be_bytes(chunks[12..16].try_into().unwrap()) {
                return Err(invalid("PNG cICP checksum mismatch"));
            }
            color_space = Some(cicp_from_bytes(chunks[8..12].try_into().unwrap())?);
        }
        icc |= &chunks[4..8] == b"iCCP";
        pixels_started |= &chunks[4..8] == b"IDAT";
        if &chunks[4..8] == b"IEND" {
            break;
        }
        chunks = &chunks[chunk_length..];
    }
    Ok((color_space, icc))
}

fn png_crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (0u32.wrapping_sub(crc & 1)));
        }
    }
    !crc
}

fn cicp_from_bytes([primaries, transfer, matrix, full_range]: [u8; 4]) -> io::Result<Cicp> {
    use image::metadata::{CicpColorPrimaries as P, CicpTransferCharacteristics as T};
    let unsupported = || {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported PNG CICP color space",
        )
    };
    if matrix != 0 || full_range != 1 {
        return Err(unsupported());
    }
    // image 0.25 exposes neither decoder CICP metadata nor byte-to-enum conversion.
    // Preserve PNG's tag explicitly until the decoder provides this information.
    let primaries = [
        P::SRgb,
        P::Unspecified,
        P::RgbM,
        P::RgbB,
        P::Bt601,
        P::Rgb240m,
        P::GenericFilm,
        P::Rgb2020,
        P::Xyz,
        P::SmpteRp431,
        P::SmpteRp432,
        P::Industry22,
    ]
    .into_iter()
    .find(|&value| value as u8 == primaries)
    .ok_or_else(unsupported)?;
    let transfer = [
        T::Bt709,
        T::Unspecified,
        T::Bt470M,
        T::Bt470BG,
        T::Bt601,
        T::Smpte240m,
        T::Linear,
        T::Log100,
        T::LogSqrt,
        T::Iec61966_2_4,
        T::Bt1361,
        T::SRgb,
        T::Bt2020_10bit,
        T::Bt2020_12bit,
        T::Smpte2084,
        T::Smpte428,
        T::Bt2100Hlg,
    ]
    .into_iter()
    .find(|&value| value as u8 == transfer)
    .ok_or_else(unsupported)?;
    Ok(Cicp {
        primaries,
        transfer,
        ..Cicp::SRGB
    })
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
    fn png_srgb_tag_remains_supported() {
        let mut png = io::Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(RgbImage::from_pixel(1, 1, Rgb([128; 3])))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let mut png = png.into_inner();
        png.splice(33..33, b"\0\0\0\x01sRGB\0\xae\xce\x1c\xe9".iter().copied());
        assert_eq!(
            Source::decode(&png).unwrap().pixels().get_pixel(0, 0).0,
            [128, 128, 128, 255]
        );
    }

    #[test]
    fn encoded_png_linear_cicp_converts_before_compositing() {
        let mut png = io::Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(RgbaImage::from_pixel(
            1,
            1,
            image::Rgba([128, 128, 128, 128]),
        ))
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
        let mut png = png.into_inner();
        png.splice(
            33..33,
            [
                0, 0, 0, 4, b'c', b'I', b'C', b'P', 1, 8, 0, 1, 154, 162, 249, 217,
            ],
        );
        for decoded in [
            Source::decode(&png).unwrap(),
            Source::decode_with_format(&png, image::ImageFormat::Png).unwrap(),
        ] {
            assert_eq!(decoded.pixels().get_pixel(0, 0).0, [188, 188, 188, 128]);
            assert_eq!(
                decoded
                    .rasterize((1, 1).into(), (1, 1).into(), &ImageOptions::default())
                    .unwrap()
                    .get_pixel(0, 0)
                    .0,
                [94; 3],
            );
        }
        let path = format!("uncurses-cicp-{}.png", std::process::id());
        std::fs::write(&path, &png).unwrap();
        let decoded = Source::open(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            decoded.unwrap().pixels().get_pixel(0, 0).0,
            [188, 188, 188, 128]
        );
    }

    fn png_with_cicp(source: DynamicImage, tag: [u8; 4]) -> Vec<u8> {
        let mut png = io::Cursor::new(Vec::new());
        source.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let mut chunk = vec![0, 0, 0, 4, b'c', b'I', b'C', b'P'];
        chunk.extend(tag);
        chunk.extend(png_crc32(&chunk[4..]).to_be_bytes());
        let mut png = png.into_inner();
        png.splice(33..33, chunk);
        png
    }

    #[test]
    fn encoded_png_wide_gamut_and_sixteen_bit_precision_are_preserved() {
        let source = DynamicImage::ImageRgba8(RgbaImage::from_pixel(
            1,
            1,
            image::Rgba([200, 100, 50, 128]),
        ));
        let png = png_with_cicp(source.clone(), [12, 13, 0, 1]);
        let mut expected = source;
        expected.set_color_space(Cicp::DISPLAY_P3).unwrap();
        let expected = Source::new(expected).unwrap();
        assert_ne!(expected.pixels().get_pixel(0, 0).0, [200, 100, 50, 128]);
        for decoded in [
            Source::decode(&png).unwrap(),
            Source::decode_with_format(&png, image::ImageFormat::Png).unwrap(),
        ] {
            assert_eq!(decoded.pixels(), expected.pixels());
            assert_eq!(decoded.pixels().color_space(), Cicp::SRGB);
        }
        let png = png_with_cicp(
            DynamicImage::ImageRgba16(image::ImageBuffer::from_pixel(
                1,
                1,
                image::Rgba([197, 197, 197, 32768]),
            )),
            [1, 8, 0, 1],
        );
        assert_eq!(
            Source::decode(&png).unwrap().pixels().get_pixel(0, 0).0,
            [10, 10, 10, 128],
        );
    }

    #[test]
    fn encoded_png_unsupported_cicp_and_invalid_crc_are_rejected() {
        for tag in [
            [2, 13, 0, 1],
            [1, 2, 0, 1],
            [255, 13, 0, 1],
            [1, 255, 0, 1],
            [1, 13, 1, 1],
            [1, 13, 0, 0],
            [1, 13, 0, 255],
        ] {
            let png = png_with_cicp(DynamicImage::new_rgb8(1, 1), tag);
            for result in [
                Source::decode(&png),
                Source::decode_with_format(&png, image::ImageFormat::Png),
            ] {
                assert_eq!(
                    result.unwrap_err().kind(),
                    io::ErrorKind::Unsupported,
                    "{tag:?}"
                );
            }
        }
        let mut png = png_with_cicp(DynamicImage::new_rgb8(1, 1), [1, 8, 0, 1]);
        png[48] ^= 1;
        assert!(Source::decode(&png).is_err());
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

    fn p3_profile() -> Vec<u8> {
        use base64::Engine;
        // Generated with LittleCMS from Display P3 primaries and gamma 2.2.
        base64::engine::general_purpose::STANDARD
            .decode(concat!(
                "AAACOGxjbXMEQAAAbW50clJHQiBYWVogB+oADAAEABYAIAAQYWNzcEFQUEwAAAAA",
                "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAPbWAAEAAAAA0y1sY21zAAAAAAAAAAAAAAAA",
                "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAALZGVzYwAAAQgAAAA0",
                "Y3BydAAAATwAAABMd3RwdAAAAYgAAAAUY2hhZAAAAZwAAAAsclhZWgAAAcgAAAAU",
                "YlhZWgAAAdwAAAAUZ1hZWgAAAfAAAAAUclRSQwAAAgQAAAAQZ1RSQwAAAgQAAAAQ",
                "YlRSQwAAAgQAAAAQY2hybQAAAhQAAAAkbWx1YwAAAAAAAAABAAAADGVuVVMAAAAY",
                "AAAAHABSAEcAQgAgAGIAdQBpAGwAdAAtAGkAbm1sdWMAAAAAAAAAAQAAAAxlblVT",
                "AAAAMAAAABwATgBvACAAYwBvAHAAeQByAGkAZwBoAHQALAAgAHUAcwBlACAAZgBy",
                "AGUAZQBsAHlYWVogAAAAAAAA9tYAAQAAAADTLXNmMzIAAAAAAAEMQgAABd7///Ml",
                "AAAHkwAA/ZD///uh///9ogAAA9wAAMBuWFlaIAAAAAAAAIPfAAA9v////7tYWVog",
                "AAAAAAAAKDgAABELAADIuVhZWiAAAAAAAABKvwAAsTcAAAq5cGFyYQAAAAAAAAAA",
                "AAIzM2Nocm0AAAAAAAMAAAAArhQAAFHsAABD1wAAsKQAACZmAAAPXA=="
            ))
            .unwrap()
    }

    #[test]
    fn png_icc_profile_converts_to_srgb() {
        use image::ImageEncoder;

        let mut png = Vec::new();
        let mut encoder = image::codecs::png::PngEncoder::new(&mut png);
        encoder.set_icc_profile(p3_profile()).unwrap();
        encoder
            .write_image(&[255, 100, 0, 128], 1, 1, image::ExtendedColorType::Rgba8)
            .unwrap();
        assert_eq!(
            Source::decode(&png).unwrap().pixels().get_pixel(0, 0).0,
            [255, 85, 0, 128]
        );
        let mut chunk = vec![0, 0, 0, 4, b'c', b'I', b'C', b'P', 1, 13, 0, 1];
        chunk.extend(png_crc32(&chunk[4..]).to_be_bytes());
        png.splice(33..33, chunk);
        assert_eq!(
            Source::decode(&png).unwrap().pixels().get_pixel(0, 0).0,
            [255, 100, 0, 128]
        );
    }

    #[test]
    fn png_icc_conversion_preserves_sixteen_bit_precision() {
        use image::ImageEncoder;
        let mut png = Vec::new();
        let mut encoder = image::codecs::png::PngEncoder::new(&mut png);
        encoder.set_icc_profile(p3_profile()).unwrap();
        let samples: Vec<_> = (20u16..100)
            .flat_map(|value| {
                let red = value * 257;
                [
                    red - 100,
                    80 * 257,
                    10 * 257,
                    32768,
                    red + 100,
                    80 * 257,
                    10 * 257,
                    32768,
                ]
            })
            .flat_map(u16::to_ne_bytes)
            .collect();
        encoder
            .write_image(&samples, 160, 1, image::ExtendedColorType::Rgba16)
            .unwrap();
        let image = Source::decode(&png).unwrap();
        assert!(image.pixels().pixels().all(|pixel| pixel[3] == 128));
        assert!(
            (0..80)
                .any(|x| image.pixels().get_pixel(x * 2, 0)
                    != image.pixels().get_pixel(x * 2 + 1, 0))
        );
    }

    #[test]
    fn grayscale_icc_profile_preserves_alpha() {
        use base64::Engine;
        use image::ImageEncoder;

        // Generated with LittleCMS from a D65 white point and gamma 2.2.
        let profile = base64::engine::general_purpose::STANDARD
            .decode(concat!(
                "AAABXGxjbXMEQAAAbW50ckdSQVlYWVogB+oADAAEABYAIQAEYWNzcEFQUEwAAAAA",
                "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAPbWAAEAAAAA0y1sY21zAAAAAAAAAAAAAAAA",
                "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAEZGVzYwAAALQAAAA2",
                "Y3BydAAAAOwAAABMd3RwdAAAATgAAAAUa1RSQwAAAUwAAAAQbWx1YwAAAAAAAAAB",
                "AAAADGVuVVMAAAAaAAAAHABnAHIAYQB5ACAAYgB1AGkAbAB0AC0AaQBuAABtbHVj",
                "AAAAAAAAAAEAAAAMZW5VUwAAADAAAAAcAE4AbwAgAGMAbwBwAHkAcgBpAGcAaAB0",
                "ACwAIAB1AHMAZQAgAGYAcgBlAGUAbAB5WFlaIAAAAAAAAPNRAAEAAAABFsxwYXJh",
                "AAAAAAAAAAAAAjMz"
            ))
            .unwrap();
        let mut png = Vec::new();
        let mut encoder = image::codecs::png::PngEncoder::new(&mut png);
        encoder.set_icc_profile(profile).unwrap();
        encoder
            .write_image(&[128, 75], 1, 1, image::ExtendedColorType::La8)
            .unwrap();
        let [red, green, blue, alpha] = Source::decode(&png).unwrap().pixels().get_pixel(0, 0).0;
        assert_eq!((red, green, blue, alpha), (129, 129, 129, 75));
    }

    #[test]
    fn png_rejects_an_invalid_icc_profile() {
        use image::ImageEncoder;
        let profile = b"sRGB is only a name, not a verified color profile".to_vec();
        let mut png = Vec::new();
        let mut encoder = image::codecs::png::PngEncoder::new(&mut png);
        encoder.set_icc_profile(profile.clone()).unwrap();
        encoder
            .write_image(&[128; 3], 1, 1, image::ExtendedColorType::Rgb8)
            .unwrap();
        for result in [
            Source::decode(&png),
            Source::decode_with_format(&png, image::ImageFormat::Png),
        ] {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
        let path = format!("uncurses-icc-{}.png", std::process::id());
        std::fs::write(&path, &png).unwrap();
        let decoded = Source::open(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(decoded.unwrap_err().kind(), io::ErrorKind::InvalidData);

        let mut profile = p3_profile();
        profile[16..20].copy_from_slice(b"CMYK");
        let mut png = Vec::new();
        let mut encoder = image::codecs::png::PngEncoder::new(&mut png);
        encoder.set_icc_profile(profile).unwrap();
        encoder
            .write_image(&[128; 3], 1, 1, image::ExtendedColorType::Rgb8)
            .unwrap();
        assert_eq!(
            Source::decode(&png).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );

        let mut png = Vec::new();
        let mut encoder = image::codecs::png::PngEncoder::new(&mut png);
        encoder.set_icc_profile(vec![0; MAX_ICC_BYTES + 1]).unwrap();
        encoder
            .write_image(&[128; 3], 1, 1, image::ExtendedColorType::Rgb8)
            .unwrap();
        assert_eq!(
            Source::decode(&png).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[cfg(feature = "jpeg")]
    #[test]
    fn jpeg_icc_profile_converts_to_srgb() {
        use image::ImageEncoder;
        let mut jpeg = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new(&mut jpeg);
        encoder.set_icc_profile(p3_profile()).unwrap();
        encoder
            .write_image(&[255, 100, 0], 1, 1, image::ExtendedColorType::Rgb8)
            .unwrap();
        for decoded in [
            Source::decode(&jpeg).unwrap(),
            Source::decode_with_format(&jpeg, image::ImageFormat::Jpeg).unwrap(),
        ] {
            let pixel = decoded.pixels().get_pixel(0, 0).0;
            assert!(
                pixel[0] >= 253
                    && (83..=87).contains(&pixel[1])
                    && pixel[2] <= 2
                    && pixel[3] == 255
            );
        }
        let path = format!("uncurses-icc-{}.jpg", std::process::id());
        std::fs::write(&path, &jpeg).unwrap();
        let decoded = Source::open(&path);
        std::fs::remove_file(&path).unwrap();
        let pixel = decoded.unwrap().pixels().get_pixel(0, 0).0;
        assert!(
            pixel[0] >= 253 && (83..=87).contains(&pixel[1]) && pixel[2] <= 2 && pixel[3] == 255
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
    fn png_decode_and_malformed_input() {
        let source = RgbaImage::from_pixel(3, 5, image::Rgba([7, 8, 9, 128]));
        let mut png = io::Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(source.clone())
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        assert_eq!(Source::decode(png.get_ref()).unwrap().pixels(), &source);
        assert_eq!(
            Source::decode_with_format(png.get_ref(), image::ImageFormat::Png)
                .unwrap()
                .pixels(),
            &source,
        );
        for bytes in [&[][..], b"not an image", &png.get_ref()[..20]] {
            assert!(Source::decode(bytes).is_err());
            assert!(Source::decode_with_format(bytes, image::ImageFormat::Png).is_err());
        }
        let oversized = vec![0; Source::MAX_ENCODED_BYTES as usize + 1];
        assert_eq!(
            Source::decode(&oversized).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn files_validate_size_before_reading() {
        use std::io::Write;
        struct TestFile(String);
        impl Drop for TestFile {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let path = format!(".compositor-image-test-{}", std::process::id());
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .unwrap();
        let file_guard = TestFile(path);
        let mut png = io::Cursor::new(Vec::new());
        DynamicImage::new_rgba8(2, 3)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        file.write_all(png.get_ref()).unwrap();
        file.flush().unwrap();
        assert_eq!(Source::open(&file_guard.0).unwrap().dimensions(), (2, 3));
        file.set_len(Source::MAX_ENCODED_BYTES + 1).unwrap();
        assert_eq!(
            Source::open(&file_guard.0).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        drop(file);
    }

    #[test]
    fn decoded_rgba_and_orientation_buffers_share_the_budget() {
        struct LargeDecoder;
        impl ImageDecoder for LargeDecoder {
            fn dimensions(&self) -> (u32, u32) {
                (4096, 4096)
            }
            fn color_type(&self) -> image::ColorType {
                image::ColorType::Rgba32F
            }
            fn read_image(self, _: &mut [u8]) -> image::ImageResult<()> {
                panic!("pixel decoding must not start above the allocation budget");
            }
            fn read_image_boxed(self: Box<Self>, _: &mut [u8]) -> image::ImageResult<()> {
                panic!("pixel decoding must not start above the allocation budget");
            }
        }
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(Source::MAX_BUFFER_BYTES);
        let error = Source::decode_pixels(LargeDecoder, limits, 0, None, false).unwrap_err();
        let source = error
            .get_ref()
            .unwrap()
            .downcast_ref::<image::ImageError>()
            .unwrap();
        assert!(matches!(source, image::ImageError::Limits(_)));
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

    #[cfg(feature = "jpeg")]
    fn small_jpeg() -> Vec<u8> {
        let pixels = RgbImage::from_fn(8, 4, |x, _| {
            if x < 4 {
                Rgb([255, 0, 0])
            } else {
                Rgb([0, 0, 255])
            }
        });
        let mut jpeg = io::Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(pixels)
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .unwrap();
        jpeg.into_inner()
    }

    #[cfg(feature = "jpeg")]
    #[test]
    fn oversized_jpeg_is_rejected_before_pixel_decode() {
        let mut jpeg = small_jpeg();
        let marker = jpeg
            .windows(2)
            .position(|bytes| bytes == [0xff, 0xc0])
            .unwrap();
        jpeg[marker + 5..marker + 7].copy_from_slice(&5000u16.to_be_bytes());
        jpeg[marker + 7..marker + 9].copy_from_slice(&5000u16.to_be_bytes());
        assert!(jpeg.len() < 4096);
        let error = Source::decode(&jpeg).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            error.to_string(),
            "image dimensions exceed the supported range"
        );
    }

    #[cfg(feature = "jpeg")]
    #[test]
    fn jpeg_exif_orientation_is_applied() {
        let mut jpeg = small_jpeg();
        let plain = Source::decode(&jpeg).unwrap();
        // Little-endian TIFF with one orientation entry: rotate 90 degrees.
        let exif = b"Exif\0\0II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
        let mut app1 = vec![0xff, 0xe1];
        app1.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
        app1.extend_from_slice(exif);
        jpeg.splice(2..2, app1);
        let oriented = Source::decode(&jpeg).unwrap();
        assert_eq!(oriented.dimensions(), (4, 8));
        assert_eq!(*oriented.pixels(), imageops::rotate90(plain.pixels()));
    }
}
