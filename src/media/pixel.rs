//! JPIX: Janus lossless pixel codec.
//!
//! Choose between direct RGB and subtract-green, then predict each channel
//! independently. The residuals are zigzag mapped and stored by byte plane.
//! Both colour transforms and all backends use the original JPIX v1 layout.

use crate::archive::backend::{
    brotli_compress, brotli_decompress, fast_brotli, lzma_compress, lzma_decompress,
};
use crate::archive::format::{crc32, Algorithm};
use crate::archive::EngineSelection;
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

    fn checksum(&self) -> u32 {
        match self {
            Self::U8(samples) => crc32(samples),
            Self::U16(samples) => {
                let mut hasher = crc32fast::Hasher::new();
                let mut buffer = [[0u8; 2]; 4096];
                for chunk in samples.chunks(buffer.len()) {
                    for (dst, sample) in buffer.iter_mut().zip(chunk) {
                        *dst = sample.to_le_bytes();
                    }
                    hasher.update(buffer[..chunk.len()].as_flattened());
                }
                hasher.finalize()
            }
        }
    }

    /// Interleaved sample bytes in little-endian order.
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
fn neighbours(index: usize, x: usize, width: usize, get: impl Fn(usize) -> u32) -> (u32, u32, u32) {
    if index == 0 {
        return (0, 0, 0);
    }
    if x == 0 || index < width {
        let value = get(if x == 0 { index - width } else { index - 1 });
        return (value, value, value);
    }
    (get(index - 1), get(index - width), get(index - width - 1))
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

// Sample across the whole plane. Varying the offset within each interval
// avoids following the same column of a tiled texture on every row.
const PREDICTOR_SAMPLES: usize = 16_384;

struct Plane<'a> {
    image: &'a PixelImage,
    channel: usize,
    subtract_green: bool,
}

impl Plane<'_> {
    #[inline]
    fn sample(&self, pixel: usize) -> u32 {
        let start = pixel * self.image.layout.channels();
        let value = self.image.data.get(start + self.channel);
        if self.subtract_green {
            value.wrapping_sub(self.image.data.get(start + 1)) & mask(self.image.data.bits())
        } else {
            value
        }
    }

    fn best_predictor(&self) -> (Predictor, u64) {
        let width = self.image.width as usize;
        let pixels = width * self.image.height as usize;
        let bits = self.image.data.bits();
        let step = pixels.div_ceil(PREDICTOR_SAMPLES);
        let mut costs = [0u64; Predictor::ALL.len()];
        for start in (0..pixels).step_by(step) {
            let offset = (start as u32).wrapping_mul(2_654_435_761) >> 16;
            let index = start + offset as usize % step.min(pixels - start);
            let value = self.sample(index);
            let (left, up, corner) = neighbours(index, index % width, width, |i| self.sample(i));
            for (cost, predictor) in costs.iter_mut().zip(Predictor::ALL) {
                let residual = value.wrapping_sub(predictor.predict(left, up, corner));
                *cost += u64::from(32 - zigzag(residual, bits).leading_zeros());
            }
        }
        Predictor::ALL
            .into_iter()
            .zip(costs)
            .min_by_key(|&(_, cost)| cost)
            .unwrap()
    }

    fn write_residuals(&self, predictor: Predictor, output: &mut [u8]) {
        let width = self.image.width as usize;
        let bits = self.image.data.bits();
        let pixels = width * self.image.height as usize;
        // JPIX stores each 16-bit plane as separate high and low byte runs.
        let (high, low) = output.split_at_mut(output.len() - pixels);
        for y in 0..self.image.height as usize {
            for x in 0..width {
                let index = y * width + x;
                let (left, up, corner) = neighbours(index, x, width, |i| self.sample(i));
                let residual = self
                    .sample(index)
                    .wrapping_sub(predictor.predict(left, up, corner));
                let value = zigzag(residual, bits);
                low[index] = value as u8;
                if bits == 16 {
                    high[index] = (value >> 8) as u8;
                }
            }
        }
    }
}

struct Prediction {
    channels: Vec<Predictor>,
    subtract_green: bool,
}

fn choose_predictors(image: &PixelImage) -> (Prediction, Option<Prediction>) {
    let channels = image.layout.channels();
    let direct: Vec<_> = (0..channels)
        .map(|channel| {
            Plane {
                image,
                channel,
                subtract_green: false,
            }
            .best_predictor()
        })
        .collect();
    let rgb = Prediction {
        channels: direct.iter().map(|&(predictor, _)| predictor).collect(),
        subtract_green: false,
    };
    if channels < 3 {
        return (rgb, None);
    }
    // A material map can contain independent masks instead of related colours.
    let [red, blue] = [0, 2].map(|channel| {
        Plane {
            image,
            channel,
            subtract_green: true,
        }
        .best_predictor()
    });
    let mut transformed = Prediction {
        channels: rgb.channels.clone(),
        subtract_green: true,
    };
    transformed.channels[0] = red.0;
    transformed.channels[2] = blue.0;

    // A zero difference means the sampled channel matches green. A raw
    // copy is cheap for the backend too, provided it fits in its window.
    let plane_bytes = image.raw_size() / channels as u64;
    let direct_cost = |channel: usize, delta: u64| {
        if delta == 0 && plane_bytes < 1 << 24 {
            0
        } else {
            direct[channel].1
        }
    };
    let plain = direct_cost(0, red.1) + direct_cost(2, blue.1);
    let delta = red.1 + blue.1;
    let (best, other) = if delta <= plain {
        (transformed, rgb)
    } else {
        (rgb, transformed)
    };
    // Only the trial profile spends a second full encode on a close call.
    let close = plain != 0 && plain.abs_diff(delta) * 8 <= plain.max(delta);
    (best, close.then_some(other))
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
    encode_pixels_with(image, EngineSelection::Heuristic)
}

pub(crate) fn encode_pixels_with(
    image: &PixelImage,
    selection: EngineSelection,
) -> Result<(Vec<u8>, PixelEncodeInfo), MediaError> {
    image.validate()?;
    let (best, alternate) = choose_predictors(image);
    let mut result = encode_prediction(image, selection, best)?;
    if selection == EngineSelection::Trial {
        if let Some(alternate) = alternate {
            let other = encode_prediction(image, selection, alternate)?;
            if other.0.len() < result.0.len() {
                result = other;
            }
        }
    }
    Ok(result)
}

fn encode_prediction(
    image: &PixelImage,
    selection: EngineSelection,
    prediction: Prediction,
) -> Result<(Vec<u8>, PixelEncodeInfo), MediaError> {
    use rayon::prelude::*;
    let bits = image.data.bits();
    let Prediction {
        channels: predictors,
        subtract_green,
    } = prediction;
    let mut body = vec![0; image.raw_size() as usize];
    let plane_bytes = body.len() / image.layout.channels();
    body.par_chunks_mut(plane_bytes)
        .enumerate()
        .for_each(|(channel, output)| {
            let plane = Plane {
                image,
                channel,
                subtract_green: subtract_green && matches!(channel, 0 | 2),
            };
            plane.write_residuals(predictors[channel], output);
        });

    let (algorithm, payload) = if selection == EngineSelection::Fast {
        (Algorithm::BrotliL11, fast_brotli(&body)?)
    } else if body.len() > BROTLI_TRIAL_LIMIT {
        (Algorithm::LzmaUltra, lzma_compress(&body)?)
    } else {
        let (lzma, brotli) = rayon::join(|| lzma_compress(&body), || brotli_compress(&body));
        let (lzma, brotli) = (lzma?, brotli?);
        if brotli.len() < lzma.len() {
            (Algorithm::BrotliL11, brotli)
        } else {
            (Algorithm::LzmaUltra, lzma)
        }
    };
    let (algorithm, payload) =
        if selection == EngineSelection::Trial && body.len() <= BROTLI_TRIAL_LIMIT {
            let fast = fast_brotli(&body)?;
            if fast.len() < payload.len() {
                (Algorithm::BrotliL11, fast)
            } else {
                (algorithm, payload)
            }
        } else {
            (algorithm, payload)
        };
    let (algorithm, payload) = if payload.len() >= body.len() {
        (Algorithm::Store, body)
    } else {
        (algorithm, payload)
    };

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
    output.extend_from_slice(&image.data.checksum().to_le_bytes());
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

fn reconstruct<T: Copy + Default + Into<u32>>(
    body: &[u8],
    width: usize,
    predictors: &[Predictor],
    subtract_green: bool,
    sample: impl Fn(u32) -> T,
) -> Vec<T> {
    let channels = predictors.len();
    let bytes = std::mem::size_of::<T>();
    let bits = (bytes * 8) as u32;
    let pixels = body.len() / (channels * bytes);
    let mut samples = vec![T::default(); pixels * channels];
    // Write straight into the interleaved buffer. The colour transform
    // must wait until all predictors have finished using their neighbours.
    for (channel, &predictor) in predictors.iter().enumerate() {
        let start = channel * pixels * bytes;
        let (high, low) = body[start..start + pixels * bytes].split_at(pixels * (bytes - 1));
        for y in 0..pixels / width {
            for x in 0..width {
                let index = y * width + x;
                let (left, up, corner) =
                    neighbours(index, x, width, |i| samples[i * channels + channel].into());
                let mut residual = u32::from(low[index]);
                if bytes == 2 {
                    residual |= u32::from(high[index]) << 8;
                }
                let prediction = predictor.predict(left, up, corner);
                samples[index * channels + channel] =
                    sample(prediction.wrapping_add(unzigzag(residual, bits)));
            }
        }
    }
    if subtract_green {
        for pixel in samples.chunks_exact_mut(channels) {
            let green = pixel[1].into();
            pixel[0] = sample(pixel[0].into() + green);
            pixel[2] = sample(pixel[2].into() + green);
        }
    }
    samples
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
    if stream[7] & !FLAG_SUBTRACT_GREEN != 0 {
        return Err(corrupt("unsupported flags"));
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

    let data = if bits == 8 {
        PixelData::U8(reconstruct(
            &body,
            width as usize,
            &predictors,
            subtract_green,
            |value| value as u8,
        ))
    } else {
        PixelData::U16(reconstruct(
            &body,
            width as usize,
            &predictors,
            subtract_green,
            |value| value as u16,
        ))
    };
    if data.checksum() != checksum {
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
    fn unrelated_masks_and_tinted_greys_choose_different_transforms() {
        for correlated in [false, true] {
            let mut rng = 43u32;
            let data = (0..256 * 193)
                .flat_map(|i| {
                    rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let green = (rng >> 24) as u8;
                    let alpha = if i % 7 == 0 { 0 } else { 255 };
                    if correlated {
                        [green.wrapping_add(7), green, green.wrapping_sub(29), alpha]
                    } else {
                        [i as u8, green, 128, alpha]
                    }
                })
                .collect();
            let image = PixelImage {
                width: 256,
                height: 193,
                layout: PixelLayout::Rgba,
                data: PixelData::U8(data),
            };
            let (encoded, info) = encode_pixels_with(&image, EngineSelection::Fast).unwrap();
            assert_eq!(info.subtract_green, correlated);
            assert_eq!(decode_pixels(&encoded).unwrap(), image);
        }
    }

    #[test]
    fn sixteen_bit_checksum_and_predictors_cover_narrow_images() {
        for (width, height) in [(1, 21), (33, 1), (119, 87)] {
            for layout in [
                PixelLayout::Gray,
                PixelLayout::GrayAlpha,
                PixelLayout::Rgb,
                PixelLayout::Rgba,
            ] {
                let samples = (0..width * height * layout.channels())
                    .map(|i| i.wrapping_mul(14449) as u16)
                    .collect();
                let image = PixelImage {
                    width: width as u32,
                    height: height as u32,
                    layout,
                    data: PixelData::U16(samples),
                };
                assert_eq!(image.data.checksum(), crc32(&image.data.to_le_bytes()));
                let (encoded, _) = encode_pixels_with(&image, EngineSelection::Fast).unwrap();
                assert_eq!(decode_pixels(&encoded).unwrap(), image);
            }
        }
    }

    #[test]
    fn corruption_is_detected() {
        let image = gradient(40, 40, PixelLayout::Rgb);
        let (stream, _) = encode_pixels(&image).unwrap();
        for cut in [0, 10, stream.len() - 1] {
            assert!(decode_pixels(&stream[..cut]).is_err());
        }
        let mut bad = stream.clone();
        bad[7] |= 0x80;
        assert!(decode_pixels(&bad).is_err());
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
