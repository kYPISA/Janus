//! Image coding: decode to pixels, lossless pixel candidates (JPIX / WebP lossless),
//! restore to the original container format, and lossy targets (WebP, JPEG, AVIF, JPEG XL).

use std::io::Cursor;
use std::path::Path;

use image::{DynamicImage, ImageFormat};
use serde::Serialize;

use crate::media::ffmpeg::Ffmpeg;
use crate::media::pixel::{decode_pixels, encode_pixels, PixelData, PixelImage, PixelLayout};
use crate::media::MediaError;

const WEBP_MAX_DIMENSION: u32 = 16383;

/// Raster formats that can be restored pixel-exactly after lossless pixel coding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestoreFormat {
    Png,
    Bmp,
    Tiff,
    Tga,
    Pnm,
    Qoi,
}

impl RestoreFormat {
    pub fn to_byte(self) -> u8 {
        match self {
            RestoreFormat::Png => 1,
            RestoreFormat::Bmp => 2,
            RestoreFormat::Tiff => 3,
            RestoreFormat::Tga => 4,
            RestoreFormat::Pnm => 5,
            RestoreFormat::Qoi => 6,
        }
    }

    pub fn from_byte(value: u8) -> Option<Self> {
        match value {
            1 => Some(RestoreFormat::Png),
            2 => Some(RestoreFormat::Bmp),
            3 => Some(RestoreFormat::Tiff),
            4 => Some(RestoreFormat::Tga),
            5 => Some(RestoreFormat::Pnm),
            6 => Some(RestoreFormat::Qoi),
            _ => None,
        }
    }

    fn image_format(self) -> ImageFormat {
        match self {
            RestoreFormat::Png => ImageFormat::Png,
            RestoreFormat::Bmp => ImageFormat::Bmp,
            RestoreFormat::Tiff => ImageFormat::Tiff,
            RestoreFormat::Tga => ImageFormat::Tga,
            RestoreFormat::Pnm => ImageFormat::Pnm,
            RestoreFormat::Qoi => ImageFormat::Qoi,
        }
    }

    /// Format implied by a file extension, if pixel coding is supported for it.
    pub fn from_extension(extension: &str) -> Option<Self> {
        match extension {
            "png" => Some(RestoreFormat::Png),
            "bmp" => Some(RestoreFormat::Bmp),
            "tif" | "tiff" => Some(RestoreFormat::Tiff),
            "tga" => Some(RestoreFormat::Tga),
            "ppm" | "pgm" | "pnm" => Some(RestoreFormat::Pnm),
            "qoi" => Some(RestoreFormat::Qoi),
            _ => None,
        }
    }
}

/// Lossless pixel codec chosen for an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PixelCodec {
    Jpix,
    WebpLossless,
}

impl PixelCodec {
    pub fn to_byte(self) -> u8 {
        match self {
            PixelCodec::Jpix => 1,
            PixelCodec::WebpLossless => 2,
        }
    }

    pub fn from_byte(value: u8) -> Option<Self> {
        match value {
            1 => Some(PixelCodec::Jpix),
            2 => Some(PixelCodec::WebpLossless),
            _ => None,
        }
    }
}

fn image_error(error: impl std::fmt::Display) -> MediaError {
    MediaError::Image(error.to_string())
}

/// Converts a decoded image to interleaved samples (8- or 16-bit integer formats only).
pub fn to_pixels(image: &DynamicImage) -> Result<PixelImage, MediaError> {
    let (width, height) = (image.width(), image.height());
    let (layout, data) = match image {
        DynamicImage::ImageLuma8(buffer) => {
            (PixelLayout::Gray, PixelData::U8(buffer.as_raw().clone()))
        }
        DynamicImage::ImageLumaA8(buffer) => (
            PixelLayout::GrayAlpha,
            PixelData::U8(buffer.as_raw().clone()),
        ),
        DynamicImage::ImageRgb8(buffer) => {
            (PixelLayout::Rgb, PixelData::U8(buffer.as_raw().clone()))
        }
        DynamicImage::ImageRgba8(buffer) => {
            (PixelLayout::Rgba, PixelData::U8(buffer.as_raw().clone()))
        }
        DynamicImage::ImageLuma16(buffer) => {
            (PixelLayout::Gray, PixelData::U16(buffer.as_raw().clone()))
        }
        DynamicImage::ImageLumaA16(buffer) => (
            PixelLayout::GrayAlpha,
            PixelData::U16(buffer.as_raw().clone()),
        ),
        DynamicImage::ImageRgb16(buffer) => {
            (PixelLayout::Rgb, PixelData::U16(buffer.as_raw().clone()))
        }
        DynamicImage::ImageRgba16(buffer) => {
            (PixelLayout::Rgba, PixelData::U16(buffer.as_raw().clone()))
        }
        _ => return Err(MediaError::Unsupported("floating-point images".into())),
    };
    Ok(PixelImage {
        width,
        height,
        layout,
        data,
    })
}

/// Converts interleaved samples back to an `image` buffer.
pub fn from_pixels(pixels: PixelImage) -> Result<DynamicImage, MediaError> {
    let PixelImage {
        width,
        height,
        layout,
        data,
    } = pixels;
    let mismatch = || MediaError::Corrupt("pixel buffer size mismatch".into());
    Ok(match (layout, data) {
        (PixelLayout::Gray, PixelData::U8(raw)) => DynamicImage::ImageLuma8(
            image::ImageBuffer::from_raw(width, height, raw).ok_or_else(mismatch)?,
        ),
        (PixelLayout::GrayAlpha, PixelData::U8(raw)) => DynamicImage::ImageLumaA8(
            image::ImageBuffer::from_raw(width, height, raw).ok_or_else(mismatch)?,
        ),
        (PixelLayout::Rgb, PixelData::U8(raw)) => DynamicImage::ImageRgb8(
            image::ImageBuffer::from_raw(width, height, raw).ok_or_else(mismatch)?,
        ),
        (PixelLayout::Rgba, PixelData::U8(raw)) => DynamicImage::ImageRgba8(
            image::ImageBuffer::from_raw(width, height, raw).ok_or_else(mismatch)?,
        ),
        (PixelLayout::Gray, PixelData::U16(raw)) => DynamicImage::ImageLuma16(
            image::ImageBuffer::from_raw(width, height, raw).ok_or_else(mismatch)?,
        ),
        (PixelLayout::GrayAlpha, PixelData::U16(raw)) => DynamicImage::ImageLumaA16(
            image::ImageBuffer::from_raw(width, height, raw).ok_or_else(mismatch)?,
        ),
        (PixelLayout::Rgb, PixelData::U16(raw)) => DynamicImage::ImageRgb16(
            image::ImageBuffer::from_raw(width, height, raw).ok_or_else(mismatch)?,
        ),
        (PixelLayout::Rgba, PixelData::U16(raw)) => DynamicImage::ImageRgba16(
            image::ImageBuffer::from_raw(width, height, raw).ok_or_else(mismatch)?,
        ),
    })
}

/// Decodes an image file from memory.
pub fn decode_image(bytes: &[u8]) -> Result<DynamicImage, MediaError> {
    image::load_from_memory(bytes).map_err(image_error)
}

fn is_animated_png(bytes: &[u8]) -> bool {
    bytes
        .windows(4)
        .take(1 << 20)
        .any(|window| window == b"acTL")
}

fn webp_lossless(pixels: &PixelImage) -> Option<Vec<u8>> {
    let PixelData::U8(samples) = &pixels.data else {
        return None;
    };
    if pixels.width > WEBP_MAX_DIMENSION || pixels.height > WEBP_MAX_DIMENSION {
        return None;
    }
    let expanded: Vec<u8>;
    let (buffer, has_alpha) = match pixels.layout {
        PixelLayout::Rgb => (samples.as_slice(), false),
        PixelLayout::Rgba => (samples.as_slice(), true),
        PixelLayout::Gray => {
            expanded = samples.iter().flat_map(|value| [*value; 3]).collect();
            (expanded.as_slice(), false)
        }
        PixelLayout::GrayAlpha => {
            expanded = samples
                .chunks_exact(2)
                .flat_map(|pair| [pair[0], pair[0], pair[0], pair[1]])
                .collect();
            (expanded.as_slice(), true)
        }
    };
    let encoder = if has_alpha {
        webp::Encoder::from_rgba(buffer, pixels.width, pixels.height)
    } else {
        webp::Encoder::from_rgb(buffer, pixels.width, pixels.height)
    };
    let mut config = webp::WebPConfig::new().ok()?;
    config.lossless = 1;
    config.quality = 100.0;
    config.method = 6;
    config.exact = 1;
    encoder
        .encode_advanced(&config)
        .ok()
        .map(|memory| memory.to_vec())
}

fn decode_webp_lossless(data: &[u8], layout: PixelLayout) -> Result<PixelImage, MediaError> {
    let decoded = webp::Decoder::new(data)
        .decode()
        .ok_or_else(|| MediaError::Corrupt("WebP stream".into()))?;
    let (width, height) = (decoded.width(), decoded.height());
    let source: &[u8] = &decoded;
    let stride = if decoded.is_alpha() { 4 } else { 3 };
    let samples: Vec<u8> = match layout {
        PixelLayout::Rgb if stride == 3 => source.to_vec(),
        PixelLayout::Rgb if stride == 4 => source
            .chunks_exact(4)
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
            .collect(),
        PixelLayout::Rgba if stride == 4 => source.to_vec(),
        PixelLayout::Rgba if stride == 3 => source
            .chunks_exact(3)
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 255])
            .collect(),
        PixelLayout::Gray => source.chunks_exact(stride).map(|pixel| pixel[0]).collect(),
        PixelLayout::GrayAlpha if stride == 4 => source
            .chunks_exact(4)
            .flat_map(|pixel| [pixel[0], pixel[3]])
            .collect(),
        PixelLayout::GrayAlpha if stride == 3 => source
            .chunks_exact(3)
            .flat_map(|pixel| [pixel[0], 255])
            .collect(),
        _ => return Err(MediaError::Corrupt("WebP channel layout mismatch".into())),
    };
    let image = PixelImage {
        width,
        height,
        layout,
        data: PixelData::U8(samples),
    };
    image.validate()?;
    Ok(image)
}


/// Result of lossless pixel coding.
#[derive(Debug, Clone, Serialize)]
pub struct PixelEncoded {
    pub codec: PixelCodec,
    pub layout: PixelLayout,
    pub restore: RestoreFormat,
    pub width: u32,
    pub height: u32,
    pub original_size: u64,
    pub encoded_size: u64,
    #[serde(skip)]
    pub data: Vec<u8>,
}

/// Encodes an image file losslessly at the pixel level, trying JPIX and WebP lossless.
///
/// Returns `Ok(None)` when the format is not pixel-restorable (JPEG, GIF, animated PNG, ...)
/// or when no candidate beats the original file size.
pub fn encode_lossless_file_bytes(
    extension: &str,
    bytes: &[u8],
) -> Result<Option<PixelEncoded>, MediaError> {
    let Some(restore) = RestoreFormat::from_extension(extension) else {
        return Ok(None);
    };
    if restore == RestoreFormat::Png && is_animated_png(bytes) {
        return Ok(None);
    }
    let image = match image::load_from_memory_with_format(bytes, restore.image_format()) {
        Ok(image) => image,
        Err(_) => return Ok(None),
    };
    let pixels = match to_pixels(&image) {
        Ok(pixels) => pixels,
        Err(_) => return Ok(None),
    };
    drop(image);
    let (jpix, webp) = rayon::join(|| encode_pixels(&pixels), || webp_lossless(&pixels));
    let (jpix, _) = jpix?;
    let (codec, data) = match webp {
        Some(webp) if webp.len() < jpix.len() => (PixelCodec::WebpLossless, webp),
        _ => (PixelCodec::Jpix, jpix),
    };
    if data.len() as u64 >= bytes.len() as u64 {
        return Ok(None);
    }
    Ok(Some(PixelEncoded {
        codec,
        layout: pixels.layout,
        restore,
        width: pixels.width,
        height: pixels.height,
        original_size: bytes.len() as u64,
        encoded_size: data.len() as u64,
        data,
    }))
}

/// Decodes pixel-coded data and re-encodes it into `restore` format (pixel-identical).
pub fn restore_lossless(
    codec: PixelCodec,
    layout: PixelLayout,
    restore: RestoreFormat,
    data: &[u8],
) -> Result<Vec<u8>, MediaError> {
    let pixels = match codec {
        PixelCodec::Jpix => decode_pixels(data)?,
        PixelCodec::WebpLossless => decode_webp_lossless(data, layout)?,
    };
    let image = from_pixels(pixels)?;
    let mut output = Cursor::new(Vec::new());
    if restore == RestoreFormat::Png {
        let encoder = image::codecs::png::PngEncoder::new_with_quality(
            &mut output,
            image::codecs::png::CompressionType::Best,
            image::codecs::png::FilterType::Adaptive,
        );
        image.write_with_encoder(encoder).map_err(image_error)?;
    } else {
        image
            .write_to(&mut output, restore.image_format())
            .map_err(image_error)?;
    }
    Ok(output.into_inner())
}

/// Lossy image targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ImageTarget {
    /// WebP lossless (native).
    WebpLossless,
    /// WebP lossy (native libwebp), quality 0..100.
    Webp,
    /// Baseline JPEG (native), quality 1..100.
    Jpeg,
    /// AVIF through ffmpeg (libsvtav1 / libaom-av1), quality 0..100 mapped to CRF.
    Avif,
    /// JPEG XL through ffmpeg (libjxl); quality 100 = lossless.
    Jxl,
    /// PNG (lossless, native).
    Png,
}

impl ImageTarget {
    pub fn extension(self) -> &'static str {
        match self {
            ImageTarget::WebpLossless | ImageTarget::Webp => "webp",
            ImageTarget::Jpeg => "jpg",
            ImageTarget::Avif => "avif",
            ImageTarget::Jxl => "jxl",
            ImageTarget::Png => "png",
        }
    }
}

fn encode_jpeg(image: &DynamicImage, quality: u8) -> Result<Vec<u8>, MediaError> {
    let rgb = image.to_rgb8();
    let width = u16::try_from(rgb.width())
        .map_err(|_| MediaError::Unsupported("JPEG width > 65535".into()))?;
    let height = u16::try_from(rgb.height())
        .map_err(|_| MediaError::Unsupported("JPEG height > 65535".into()))?;
    let mut output = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut output, quality.clamp(1, 100));
    encoder.set_sampling_factor(if quality >= 90 {
        jpeg_encoder::SamplingFactor::R_4_4_4
    } else {
        jpeg_encoder::SamplingFactor::R_4_2_0
    });
    encoder.set_optimized_huffman_tables(true);
    encoder
        .encode(rgb.as_raw(), width, height, jpeg_encoder::ColorType::Rgb)
        .map_err(image_error)?;
    Ok(output)
}

fn encode_webp_lossy(image: &DynamicImage, quality: u8) -> Result<Vec<u8>, MediaError> {
    let has_alpha = image.color().has_alpha();
    let buffer: Vec<u8> = if has_alpha {
        image.to_rgba8().into_raw()
    } else {
        image.to_rgb8().into_raw()
    };
    if image.width() > WEBP_MAX_DIMENSION || image.height() > WEBP_MAX_DIMENSION {
        return Err(MediaError::Unsupported("WebP dimension > 16383".into()));
    }
    let encoder = if has_alpha {
        webp::Encoder::from_rgba(&buffer, image.width(), image.height())
    } else {
        webp::Encoder::from_rgb(&buffer, image.width(), image.height())
    };
    let mut config =
        webp::WebPConfig::new().map_err(|_| MediaError::Image("WebP config".into()))?;
    config.lossless = 0;
    config.quality = f32::from(quality.min(100));
    config.method = 6;
    config.sns_strength = 50;
    encoder
        .encode_advanced(&config)
        .map(|memory| memory.to_vec())
        .map_err(|error| MediaError::Image(format!("WebP: {error:?}")))
}

/// Encodes an already decoded image into a target format (in memory).
pub fn encode_image(
    image: &DynamicImage,
    target: ImageTarget,
    quality: u8,
    ffmpeg: Option<&Ffmpeg>,
) -> Result<Vec<u8>, MediaError> {
    match target {
        ImageTarget::Jpeg => encode_jpeg(image, quality),
        ImageTarget::Webp => encode_webp_lossy(image, quality),
        ImageTarget::WebpLossless => {
            let pixels = to_pixels(&DynamicImage::ImageRgba8(image.to_rgba8()))?;
            webp_lossless(&pixels)
                .ok_or_else(|| MediaError::Unsupported("WebP lossless input".into()))
        }
        ImageTarget::Png => {
            let mut output = Cursor::new(Vec::new());
            image
                .write_to(&mut output, ImageFormat::Png)
                .map_err(image_error)?;
            Ok(output.into_inner())
        }
        ImageTarget::Avif | ImageTarget::Jxl => {
            let ffmpeg = ffmpeg.ok_or(MediaError::FfmpegMissing)?;
            let directory = tempfile::tempdir()
                .map_err(|error| MediaError::io("temporary directory", error))?;
            let input = directory.path().join("input.png");
            let output = directory
                .path()
                .join(format!("output.{}", target.extension()));
            image
                .save_with_format(&input, ImageFormat::Png)
                .map_err(image_error)?;
            ffmpeg.encode_still(&input, &output, target, quality)?;
            std::fs::read(&output).map_err(|error| MediaError::io("read encoded image", error))
        }
    }
}

/// Encodes an image file into `target`, returning the encoded bytes.
pub fn transcode_image_file(
    input: &Path,
    target: ImageTarget,
    quality: u8,
    ffmpeg: Option<&Ffmpeg>,
) -> Result<Vec<u8>, MediaError> {
    let bytes = std::fs::read(input)
        .map_err(|error| MediaError::io(format!("read {}", input.display()), error))?;
    let image = decode_image(&bytes)?;
    encode_image(&image, target, quality, ffmpeg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_png(width: u32, height: u32, alpha: bool) -> Vec<u8> {
        let image = if alpha {
            DynamicImage::ImageRgba8(image::ImageBuffer::from_fn(width, height, |x, y| {
                image::Rgba([
                    (x * 5) as u8,
                    (y * 3) as u8,
                    ((x + y) % 256) as u8,
                    if x % 7 == 0 { 0 } else { 255 },
                ])
            }))
        } else {
            DynamicImage::ImageRgb8(image::ImageBuffer::from_fn(width, height, |x, y| {
                image::Rgb([(x * 2) as u8, (y * 2) as u8, ((x ^ y) % 256) as u8])
            }))
        };
        let mut output = Cursor::new(Vec::new());
        image.write_to(&mut output, ImageFormat::Png).unwrap();
        output.into_inner()
    }

    #[test]
    fn lossless_png_restores_identical_pixels() {
        for alpha in [false, true] {
            let png = sample_png(120, 90, alpha);
            let encoded = encode_lossless_file_bytes("png", &png)
                .unwrap()
                .expect("pixel coding should win");
            let restored = restore_lossless(
                encoded.codec,
                encoded.layout,
                encoded.restore,
                &encoded.data,
            )
            .unwrap();
            let before = decode_image(&png).unwrap();
            let after = decode_image(&restored).unwrap();
            assert_eq!(before.as_bytes(), after.as_bytes());
            assert_eq!(before.color(), after.color());
        }
    }

    #[test]
    fn webp_lossless_preserves_gray_layout() {
        let samples: Vec<u8> = (0..(50 * 40)).map(|value| (value % 251) as u8).collect();
        let pixels = PixelImage {
            width: 50,
            height: 40,
            layout: PixelLayout::Gray,
            data: PixelData::U8(samples),
        };
        let data = webp_lossless(&pixels).unwrap();
        assert_eq!(
            decode_webp_lossless(&data, PixelLayout::Gray).unwrap(),
            pixels
        );
    }

    #[test]
    fn jpeg_and_unknown_are_not_pixel_coded() {
        assert!(encode_lossless_file_bytes("jpg", b"anything")
            .unwrap()
            .is_none());
        assert!(encode_lossless_file_bytes("png", b"not a png")
            .unwrap()
            .is_none());
    }

    #[test]
    fn lossy_targets_produce_decodable_output() {
        let image = decode_image(&sample_png(64, 48, false)).unwrap();
        for target in [ImageTarget::Jpeg, ImageTarget::Webp, ImageTarget::Png] {
            let encoded = encode_image(&image, target, 80, None).unwrap();
            let decoded = decode_image(&encoded).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (64, 48));
        }
    }
}
