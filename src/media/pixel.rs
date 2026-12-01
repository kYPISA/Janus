//! JPIX: Janus lossless pixel codec.
//!
//! Pipeline: planar split, reversible subtract-green colour transform (mod 2^bits),
//! per-plane best spatial predictor (left / up / average / MED / Paeth), zig-zag residual
//! mapping, then the Brotli or LZMA backend, whichever is smaller. Decoding restores every
//! sample exactly.

use crate::archive::backend::{brotli_compress, brotli_decompress, lzma_compress, lzma_decompress};
use crate::archive::format::{crc32, Algorithm};
use crate::media::MediaError;

const MAGIC: &[u8; 4] = b"JPIX";
const VERSION: u8 = 1;
const FLAG_SUBTRACT_GREEN: u8 = 1;
/// Maximum number of pixels accepted by encoder and decoder (16384 x 16384).
pub const MAX_PIXELS: u64 = 16384 * 16384;
const BROTLI_TRIAL_LIMIT: usize = 48 * 1024 * 1024;

/// Channel layout of a pixel buffer (interleaved samples).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PixelLayout {
    Gray,
    GrayAlpha,
    Rgb,
    Rgba,
}

impl PixelLayout {
    pub fn channels(self) -> usize {
        match self {
            PixelLayout::Gray => 1,
            PixelLayout::GrayAlpha => 2,
            PixelLayout::Rgb => 3,
            PixelLayout::Rgba => 4,
        }
    }

    pub fn to_byte(self) -> u8 {
        self.channels() as u8
    }

    pub fn from_byte(value: u8) -> Option<Self> {
        match value {
            1 => Some(PixelLayout::Gray),
            2 => Some(PixelLayout::GrayAlpha),
            3 => Some(PixelLayout::Rgb),
            4 => Some(PixelLayout::Rgba),
            _ => None,
        }
    }
}

/// Interleaved samples, 8 or 16 bits per sample.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PixelData {
    U8(Vec<u8>),
    U16(Vec<u16>),
}

impl PixelData {
    fn bits(&self) -> u32 {
        match self {
            PixelData::U8(_) => 8,
            PixelData::U16(_) => 16,
        }
    }

    fn len(&self) -> usize {
        match self {
            PixelData::U8(samples) => samples.len(),
            PixelData::U16(samples) => samples.len(),
        }
    }

    fn get(&self, index: usize) -> u32 {
        match self {
            PixelData::U8(samples) => u32::from(samples[index]),
            PixelData::U16(samples) => u32::from(samples[index]),
        }
    }

    /// Little-endian sample bytes (used for the integrity checksum).
    pub fn to_le_bytes(&self) -> Vec<u8> {
        match self {
            PixelData::U8(samples) => samples.clone(),
            PixelData::U16(samples) => samples
                .iter()
                .flat_map(|sample| sample.to_le_bytes())
                .collect(),
        }
    }
}

/// A decoded raster image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PixelImage {
    pub width: u32,
    pub height: u32,
    pub layout: PixelLayout,
    pub data: PixelData,
}

impl PixelImage {
    /// Validates dimensions against the sample buffer.
    pub fn validate(&self) -> Result<(), MediaError> {
        let pixels = u64::from(self.width) * u64::from(self.height);
        if self.width == 0 || self.height == 0 || pixels > MAX_PIXELS {
            return Err(MediaError::Unsupported(format!(
                "image size {}x{}",
                self.width, self.height
            )));
        }
        if pixels as usize * self.layout.channels() != self.data.len() {
            return Err(MediaError::Corrupt(
                "sample count does not match dimensions".into(),
            ));
        }
        Ok(())
    }

    /// Number of bytes of the raw interleaved samples.
    pub fn raw_size(&self) -> u64 {
        self.data.len() as u64 * u64::from(self.data.bits() / 8)
    }
}

/// Spatial predictor applied to one plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Predictor {
    Zero,
    Left,
    Up,
    Average,
    Med,
    Paeth,
}

impl Predictor {
    const ALL: [Predictor; 6] = [
        Predictor::Zero,
        Predictor::Left,
        Predictor::Up,
        Predictor::Average,
        Predictor::Med,
        Predictor::Paeth,
    ];

    fn to_byte(self) -> u8 {
        self as u8
    }

    fn from_byte(value: u8) -> Option<Self> {
        Self::ALL.get(usize::from(value)).copied()
    }

    #[inline]
    fn predict(self, left: u32, up: u32, up_left: u32) -> u32 {
        match self {
            Predictor::Zero => 0,
            Predictor::Left => left,
            Predictor::Up => up,
            Predictor::Average => (left + up) / 2,
            Predictor::Med => {
                let (low, high) = if left < up { (left, up) } else { (up, left) };
                if up_left >= high {
                    low
                } else if up_left <= low {
                    high
                } else {
                    left + up - up_left
                }
            }
            Predictor::Paeth => {
                let estimate = left as i64 + up as i64 - up_left as i64;
                let distance_left = (estimate - left as i64).abs();
                let distance_up = (estimate - up as i64).abs();
                let distance_corner = (estimate - up_left as i64).abs();
                if distance_left <= distance_up && distance_left <= distance_corner {
                    left
                } else if distance_up <= distance_corner {
                    up
                } else {
                    up_left
                }
            }
        }
    }
}

#[inline]
fn neighbours(plane: &[u32], width: usize, x: usize, y: usize) -> (u32, u32, u32) {
    let index = y * width + x;
    match (x, y) {
        (0, 0) => (0, 0, 0),
        (_, 0) => (plane[index - 1], plane[index - 1], plane[index - 1]),
        (0, _) => (
            plane[index - width],
            plane[index - width],
            plane[index - width],
        ),
        _ => (
            plane[index - 1],
            plane[index - width],
            plane[index - width - 1],
        ),
    }
}

#[inline]
fn zigzag(residual: u32, bits: u32) -> u32 {
    let shift = 32 - bits;
    let signed = ((residual << shift) as i32) >> shift;
    (((signed << 1) ^ (signed >> 31)) as u32) & mask(bits)
}

#[inline]
fn unzigzag(value: u32, bits: u32) -> u32 {
    let signed = ((value >> 1) as i32) ^ -((value & 1) as i32);
    (signed as u32) & mask(bits)
}

#[inline]
fn mask(bits: u32) -> u32 {
    if bits >= 32 {
        u32::MAX
    } else {
        (1u32 << bits) - 1
    }
}

fn residuals(plane: &[u32], width: usize, predictor: Predictor, bits: u32) -> Vec<u32> {
    let height = plane.len() / width;
    let mut output = Vec::with_capacity(plane.len());
    for y in 0..height {
        for x in 0..width {
            let (left, up, up_left) = neighbours(plane, width, x, y);
            let prediction = predictor.predict(left, up, up_left);
            let value = plane[y * width + x];
            output.push(zigzag(value.wrapping_sub(prediction) & mask(bits), bits));
        }
    }
    output
}

fn plane_cost(plane: &[u32], width: usize, predictor: Predictor, bits: u32) -> u64 {
    let height = plane.len() / width;
    let step = if height > 512 { 4 } else { 1 };
    let mut cost = 0u64;
    for y in (0..height).step_by(step) {
        for x in 0..width {
            let (left, up, up_left) = neighbours(plane, width, x, y);
            let value = plane[y * width + x];
            let z = zigzag(
                value.wrapping_sub(predictor.predict(left, up, up_left)) & mask(bits),
                bits,
            );
            cost += u64::from(32 - z.leading_zeros());
        }
    }
    cost
}

fn split_planes(image: &PixelImage, subtract_green: bool) -> Vec<Vec<u32>> {
    let channels = image.layout.channels();
    let pixels = image.data.len() / channels;
    let bits = image.data.bits();
    let mut planes = vec![Vec::with_capacity(pixels); channels];
    for pixel in 0..pixels {
        for (channel, plane) in planes.iter_mut().enumerate() {
            plane.push(image.data.get(pixel * channels + channel));
        }
    }
    if subtract_green {
        let green = planes[1].clone();
        for plane_index in [0usize, 2] {
            for (value, green) in planes[plane_index].iter_mut().zip(&green) {
                *value = value.wrapping_sub(*green) & mask(bits);
            }
        }
    }
    planes
}

fn push_residual_bytes(output: &mut Vec<u8>, residuals: &[u32], bits: u32) {
    if bits == 8 {
        output.extend(residuals.iter().map(|value| *value as u8));
    } else {
        output.extend(residuals.iter().map(|value| (value >> 8) as u8));
        output.extend(residuals.iter().map(|value| *value as u8));
    }
}

/// Statistics of one JPIX encode.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PixelEncodeInfo {
    pub predictors: Vec<Predictor>,
    pub subtract_green: bool,
    pub algorithm: Algorithm,
    pub raw_size: u64,
    pub encoded_size: u64,
}

/// Encodes an image losslessly into a JPIX stream.
pub fn encode_pixels(image: &PixelImage) -> Result<(Vec<u8>, PixelEncodeInfo), MediaError> {
    image.validate()?;
    let bits = image.data.bits();
    let width = image.width as usize;
    let subtract_green = matches!(image.layout, PixelLayout::Rgb | PixelLayout::Rgba);
    let planes = split_planes(image, subtract_green);

    let chosen: Vec<(Predictor, Vec<u32>)> = {
        use rayon::prelude::*;
        planes
            .par_iter()
            .map(|plane| {
                let best = Predictor::ALL
                    .iter()
                    .copied()
                    .min_by_key(|predictor| plane_cost(plane, width, *predictor, bits))
                    .unwrap_or(Predictor::Med);
                (best, residuals(plane, width, best, bits))
            })
            .collect()
    };

    let mut body = Vec::with_capacity(image.raw_size() as usize);
    for (_, residual) in &chosen {
        push_residual_bytes(&mut body, residual, bits);
    }

    let (lzma, brotli) = rayon::join(
        || lzma_compress(&body),
        || {
            if body.len() <= BROTLI_TRIAL_LIMIT {
                brotli_compress(&body).map(Some)
            } else {
                Ok(None)
            }
        },
    );
    let lzma = lzma.map_err(MediaError::from)?;
    let brotli = brotli.map_err(MediaError::from)?;
    let (algorithm, payload) = match brotli {
        Some(brotli) if brotli.len() < lzma.len() => (Algorithm::BrotliL11, brotli),
        _ => (Algorithm::LzmaUltra, lzma),
    };

    let predictors: Vec<Predictor> = chosen.iter().map(|(predictor, _)| *predictor).collect();
    let mut output = Vec::with_capacity(payload.len() + 32);
    output.extend_from_slice(MAGIC);
    output.push(VERSION);
    output.push(image.layout.to_byte());
    output.push(bits as u8);
    output.push(if subtract_green {
        FLAG_SUBTRACT_GREEN
    } else {
        0
    });
    output.extend_from_slice(&image.width.to_le_bytes());
    output.extend_from_slice(&image.height.to_le_bytes());
    output.extend(predictors.iter().map(|predictor| predictor.to_byte()));
    output.push(algorithm.id());
    output.extend_from_slice(&crc32(&image.data.to_le_bytes()).to_le_bytes());
    output.extend_from_slice(&payload);

    let info = PixelEncodeInfo {
        predictors,
        subtract_green,
        algorithm,
        raw_size: image.raw_size(),
        encoded_size: output.len() as u64,
    };
    Ok((output, info))
}

/// Returns true when `data` starts with the JPIX signature.
pub fn is_jpix(data: &[u8]) -> bool {
    data.starts_with(MAGIC)
}

fn reconstruct(residuals: &[u32], width: usize, predictor: Predictor, bits: u32) -> Vec<u32> {
    let mut plane = vec![0u32; residuals.len()];
    let height = residuals.len() / width;
    for y in 0..height {
        for x in 0..width {
            let (left, up, up_left) = neighbours(&plane, width, x, y);
            let prediction = predictor.predict(left, up, up_left);
            plane[y * width + x] =
                prediction.wrapping_add(unzigzag(residuals[y * width + x], bits)) & mask(bits);
        }
    }
    plane
}

/// Decodes a JPIX stream back to the exact original samples.
pub fn decode_pixels(stream: &[u8]) -> Result<PixelImage, MediaError> {
    let corrupt = |message: &str| MediaError::Corrupt(format!("JPIX: {message}"));
    if stream.len() < 16 || !is_jpix(stream) {
        return Err(corrupt("bad signature"));
    }
    if stream[4] != VERSION {
        return Err(corrupt("unsupported version"));
    }
    let layout = PixelLayout::from_byte(stream[5]).ok_or_else(|| corrupt("bad layout"))?;
    let bits = u32::from(stream[6]);
    if bits != 8 && bits != 16 {
        return Err(corrupt("bad bit depth"));
    }
    let subtract_green = stream[7] & FLAG_SUBTRACT_GREEN != 0;
    if subtract_green && !matches!(layout, PixelLayout::Rgb | PixelLayout::Rgba) {
        return Err(corrupt("colour transform on non-RGB image"));
    }
    let width = u32::from_le_bytes([stream[8], stream[9], stream[10], stream[11]]);
    let height = u32::from_le_bytes([stream[12], stream[13], stream[14], stream[15]]);
    let pixels = u64::from(width) * u64::from(height);
    if width == 0 || height == 0 || pixels > MAX_PIXELS {
        return Err(corrupt("dimensions out of range"));
    }
    let channels = layout.channels();
    let header_end = 16 + channels + 1 + 4;
    if stream.len() < header_end {
        return Err(corrupt("truncated header"));
    }
    let predictors = stream[16..16 + channels]
        .iter()
        .map(|byte| Predictor::from_byte(*byte).ok_or_else(|| corrupt("bad predictor")))
        .collect::<Result<Vec<_>, _>>()?;
    let algorithm =
        Algorithm::from_id(stream[16 + channels]).ok_or_else(|| corrupt("bad backend"))?;
    let checksum_offset = 16 + channels + 1;
    let checksum = u32::from_le_bytes([
        stream[checksum_offset],
        stream[checksum_offset + 1],
        stream[checksum_offset + 2],
        stream[checksum_offset + 3],
    ]);
    let pixels = pixels as usize;
    let bytes_per_sample = (bits / 8) as usize;
    let body_len = pixels * channels * bytes_per_sample;
    let payload = &stream[header_end..];
    let body = match algorithm {
        Algorithm::LzmaUltra => lzma_decompress(payload, body_len, true)?,
        Algorithm::BrotliL11 => brotli_decompress(payload, body_len, true)?,
        Algorithm::Store => {
            if payload.len() != body_len {
                return Err(corrupt("stored body size mismatch"));
            }
            payload.to_vec()
        }
    };

    let width_usize = width as usize;
    let plane_bytes = pixels * bytes_per_sample;
    let mut planes: Vec<Vec<u32>> = Vec::with_capacity(channels);
    for (channel, predictor) in predictors.iter().enumerate() {
        let chunk = &body[channel * plane_bytes..(channel + 1) * plane_bytes];
        let residual: Vec<u32> = if bits == 8 {
            chunk.iter().map(|byte| u32::from(*byte)).collect()
        } else {
            let (high, low) = chunk.split_at(pixels);
            high.iter()
                .zip(low)
                .map(|(high, low)| (u32::from(*high) << 8) | u32::from(*low))
                .collect()
        };
        planes.push(reconstruct(&residual, width_usize, *predictor, bits));
    }
    if subtract_green {
        let green = planes[1].clone();
        for plane_index in [0usize, 2] {
            for (value, green) in planes[plane_index].iter_mut().zip(&green) {
                *value = value.wrapping_add(*green) & mask(bits);
            }
        }
    }
    let data = if bits == 8 {
        let mut samples = Vec::with_capacity(pixels * channels);
        for pixel in 0..pixels {
            for plane in &planes {
                samples.push(plane[pixel] as u8);
            }
        }
        PixelData::U8(samples)
    } else {
        let mut samples = Vec::with_capacity(pixels * channels);
        for pixel in 0..pixels {
            for plane in &planes {
                samples.push(plane[pixel] as u16);
            }
        }
        PixelData::U16(samples)
    };
    if crc32(&data.to_le_bytes()) != checksum {
        return Err(corrupt("checksum mismatch"));
    }
    Ok(PixelImage {
        width,
        height,
        layout,
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient(width: u32, height: u32, layout: PixelLayout) -> PixelImage {
        let channels = layout.channels();
        let mut samples = Vec::new();
        for y in 0..height {
            for x in 0..width {
                for channel in 0..channels {
                    samples.push(((x * 3 + y * 2 + channel as u32 * 40 + (x * y) % 7) % 256) as u8);
                }
            }
        }
        PixelImage {
            width,
            height,
            layout,
            data: PixelData::U8(samples),
        }
    }

    #[test]
    fn zigzag_is_bijective() {
        for bits in [8u32, 16] {
            for value in [0u32, 1, 2, 127, 128, 200, mask(bits)] {
                assert_eq!(unzigzag(zigzag(value, bits), bits), value);
            }
        }
    }

    #[test]
    fn all_layouts_round_trip() {
        for layout in [
            PixelLayout::Gray,
            PixelLayout::GrayAlpha,
            PixelLayout::Rgb,
            PixelLayout::Rgba,
        ] {
            let image = gradient(37, 23, layout);
            let (stream, info) = encode_pixels(&image).unwrap();
            assert!(info.encoded_size < info.raw_size);
            assert_eq!(decode_pixels(&stream).unwrap(), image);
        }
    }

    #[test]
    fn sixteen_bit_round_trip() {
        let samples: Vec<u16> = (0..(19 * 11 * 3))
            .map(|value| (value * 977 % 65536) as u16)
            .collect();
        let image = PixelImage {
            width: 19,
            height: 11,
            layout: PixelLayout::Rgb,
            data: PixelData::U16(samples),
        };
        let (stream, _) = encode_pixels(&image).unwrap();
        assert_eq!(decode_pixels(&stream).unwrap(), image);
    }

    #[test]
    fn noise_and_single_pixel_round_trip() {
        let mut state = 7u32;
        let samples: Vec<u8> = (0..(64 * 64 * 4))
            .map(|_| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (state >> 16) as u8
            })
            .collect();
        let noise = PixelImage {
            width: 64,
            height: 64,
            layout: PixelLayout::Rgba,
            data: PixelData::U8(samples),
        };
        assert_eq!(
            decode_pixels(&encode_pixels(&noise).unwrap().0).unwrap(),
            noise
        );
        let single = gradient(1, 1, PixelLayout::Rgb);
        assert_eq!(
            decode_pixels(&encode_pixels(&single).unwrap().0).unwrap(),
            single
        );
    }

    #[test]
    fn corruption_is_detected() {
        let image = gradient(40, 40, PixelLayout::Rgb);
        let (stream, _) = encode_pixels(&image).unwrap();
        for cut in [0, 10, stream.len() - 1] {
            assert!(decode_pixels(&stream[..cut]).is_err());
        }
        let mut bad = stream.clone();
        bad[5] = 9;
        assert!(decode_pixels(&bad).is_err());
        let mut bad = stream;
        bad[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_pixels(&bad).is_err());
    }

    #[test]
    fn mismatched_buffer_is_rejected() {
        let mut image = gradient(4, 4, PixelLayout::Rgb);
        image.width = 5;
        assert!(encode_pixels(&image).is_err());
    }
}
