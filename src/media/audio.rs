//! Audio coding: native sample-exact WAV <-> FLAC for archives, and lossy/lossless
//! transcoding (Opus, AAC, MP3, FLAC) through ffmpeg.

use std::ffi::OsString;
use std::io::Cursor;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use flacenc::error::Verify;
use serde::{Deserialize, Serialize};

use crate::media::ffmpeg::Ffmpeg;
use crate::media::MediaError;

/// Audio codecs available for transcoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AudioCodec {
    Flac,
    Opus,
    Aac,
    Mp3,
}

impl AudioCodec {
    pub fn extension(self) -> &'static str {
        match self {
            AudioCodec::Flac => "flac",
            AudioCodec::Opus => "opus",
            AudioCodec::Aac => "m4a",
            AudioCodec::Mp3 => "mp3",
        }
    }

    pub fn is_lossless(self) -> bool {
        self == AudioCodec::Flac
    }
}

/// Settings for one audio encode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioSettings {
    pub codec: AudioCodec,
    /// Bitrate in kbit/s for lossy codecs.
    pub kbps: u32,
}

/// Outcome of an audio encode.
#[derive(Debug, Clone, Serialize)]
pub struct AudioReport {
    pub encoder: String,
    pub input_size: u64,
    pub output_size: u64,
    pub elapsed_s: f64,
}

fn audio_error(error: impl std::fmt::Display) -> MediaError {
    MediaError::Audio(error.to_string())
}

/// Integer PCM parameters of a WAV file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PcmSpec {
    pub channels: u16,
    pub sample_rate: u32,
    pub bits_per_sample: u16,
}

/// Encodes integer PCM WAV (8/16/24-bit) to FLAC natively. `Ok(None)` when unsupported.
pub fn wav_to_flac(bytes: &[u8]) -> Result<Option<(Vec<u8>, PcmSpec)>, MediaError> {
    let Ok(mut reader) = hound::WavReader::new(Cursor::new(bytes)) else {
        return Ok(None);
    };
    let spec = reader.spec();
    if spec.sample_format != hound::SampleFormat::Int
        || !matches!(spec.bits_per_sample, 8 | 16 | 24)
        || spec.channels == 0
        || spec.channels > 8
        || spec.sample_rate == 0
    {
        return Ok(None);
    }
    let samples = match reader.samples::<i32>().collect::<Result<Vec<i32>, _>>() {
        Ok(samples) => samples,
        Err(_) => return Ok(None),
    };
    if samples.is_empty() || samples.len() % usize::from(spec.channels) != 0 {
        return Ok(None);
    }
    let config = flacenc::config::Encoder::default()
        .into_verified()
        .map_err(|(_, error)| audio_error(format!("{error:?}")))?;
    let source = flacenc::source::MemSource::from_samples(
        &samples,
        usize::from(spec.channels),
        usize::from(spec.bits_per_sample),
        spec.sample_rate as usize,
    );
    let block_size = config.block_size;
    let stream = flacenc::encode_with_fixed_block_size(&config, source, block_size)
        .map_err(|error| audio_error(format!("{error:?}")))?;
    let mut sink = flacenc::bitsink::ByteSink::new();
    flacenc::component::BitRepr::write(&stream, &mut sink)
        .map_err(|error| audio_error(format!("{error:?}")))?;
    let pcm = PcmSpec {
        channels: spec.channels,
        sample_rate: spec.sample_rate,
        bits_per_sample: spec.bits_per_sample,
    };
    Ok(Some((sink.as_slice().to_vec(), pcm)))
}

/// Decodes FLAC to interleaved integer samples (original bit depth) plus parameters.
pub fn decode_flac(data: &[u8]) -> Result<(Vec<i32>, PcmSpec), MediaError> {
    use symphonia::core::audio::{AudioBufferRef, Signal};
    use symphonia::core::codecs::DecoderOptions;
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let source = MediaSourceStream::new(Box::new(Cursor::new(data.to_vec())), Default::default());
    let mut hint = Hint::new();
    hint.with_extension("flac");
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            source,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(audio_error)?;
    let mut format = probed.format;
    let track = format
        .default_track()
        .ok_or_else(|| MediaError::Corrupt("FLAC without track".into()))?;
    let parameters = track.codec_params.clone();
    let track_id = track.id;
    let channels = parameters
        .channels
        .map(|channels| channels.count())
        .unwrap_or(0);
    let bits = parameters.bits_per_sample.unwrap_or(0);
    let sample_rate = parameters.sample_rate.unwrap_or(0);
    if channels == 0 || !(4..=32).contains(&bits) || sample_rate == 0 {
        return Err(MediaError::Corrupt("FLAC stream parameters".into()));
    }
    let mut decoder = symphonia::default::get_codecs()
        .make(&parameters, &DecoderOptions { verify: true })
        .map_err(audio_error)?;
    let shift = 32 - bits;
    let mut samples = Vec::new();
    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(symphonia::core::errors::Error::IoError(error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break
            }
            Err(error) => return Err(audio_error(error)),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = decoder.decode(&packet).map_err(audio_error)?;
        let AudioBufferRef::S32(buffer) = decoded else {
            return Err(MediaError::Corrupt("unexpected FLAC sample format".into()));
        };
        let frames = buffer.frames();
        let planes = buffer.planes();
        let planes = planes.planes();
        for frame in 0..frames {
            for plane in planes.iter() {
                samples.push(plane[frame] >> shift);
            }
        }
    }
    if let Some(frames) = parameters.n_frames {
        let limit = usize::try_from(frames)
            .unwrap_or(usize::MAX)
            .saturating_mul(channels);
        if samples.len() > limit {
            samples.truncate(limit);
        }
    }
    Ok((
        samples,
        PcmSpec {
            channels: channels as u16,
            sample_rate,
            bits_per_sample: bits as u16,
        },
    ))
}

/// Restores a WAV file (same samples and PCM parameters) from FLAC data.
pub fn flac_to_wav(data: &[u8]) -> Result<Vec<u8>, MediaError> {
    let (samples, pcm) = decode_flac(data)?;
    let spec = hound::WavSpec {
        channels: pcm.channels,
        sample_rate: pcm.sample_rate,
        bits_per_sample: pcm.bits_per_sample,
        sample_format: hound::SampleFormat::Int,
    };
    let mut output = Cursor::new(Vec::new());
    {
        let mut writer = hound::WavWriter::new(&mut output, spec).map_err(audio_error)?;
        for sample in samples {
            writer.write_sample(sample).map_err(audio_error)?;
        }
        writer.finalize().map_err(audio_error)?;
    }
    Ok(output.into_inner())
}

const EXACT_MAGIC: &[u8; 4] = b"JWAV";

fn le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn data_chunk(bytes: &[u8]) -> Option<(usize, usize)> {
    if bytes.get(0..4)? != b"RIFF" || bytes.get(8..12)? != b"WAVE" {
        return None;
    }
    let mut offset = 12usize;
    while offset.checked_add(8)? <= bytes.len() {
        let id = bytes.get(offset..offset + 4)?;
        let size = le_u32(bytes, offset + 4)? as usize;
        let start = offset + 8;
        if id == b"data" {
            let end = start.checked_add(size)?;
            return (end <= bytes.len()).then_some((start, size));
        }
        offset = start.checked_add(size)?.checked_add(size & 1)?;
    }
    None
}

fn pcm_bytes(samples: &[i32], bits: u16) -> Option<Vec<u8>> {
    let width = usize::from(bits / 8);
    let mut output = Vec::with_capacity(samples.len() * width);
    for &sample in samples {
        match bits {
            8 => output.push((sample + 128) as u8),
            16 => output.extend_from_slice(&(sample as i16).to_le_bytes()),
            24 => output.extend_from_slice(&sample.to_le_bytes()[..3]),
            _ => return None,
        }
    }
    Some(output)
}

fn push_block(output: &mut Vec<u8>, block: &[u8]) {
    output.extend_from_slice(&(block.len() as u32).to_le_bytes());
    output.extend_from_slice(block);
}

/// Encodes a PCM WAV file so that [`exact_flac_to_wav`] restores it byte for byte.
///
/// Layout: `JWAV`, header bytes, trailer bytes, CRC32 of the whole file, FLAC stream.
/// Returns `Ok(None)` when the file is not plain 8/16/24-bit integer PCM or the result
/// would not be smaller.
pub fn wav_to_exact_flac(bytes: &[u8]) -> Result<Option<Vec<u8>>, MediaError> {
    let Some((start, length)) = data_chunk(bytes) else {
        return Ok(None);
    };
    let Some((flac, pcm)) = wav_to_flac(bytes)? else {
        return Ok(None);
    };
    let Ok(reader) = hound::WavReader::new(Cursor::new(bytes)) else {
        return Ok(None);
    };
    let spec = reader.spec();
    let block_align = usize::from(spec.channels) * usize::from(pcm.bits_per_sample / 8);
    if block_align == 0 || length % block_align != 0 || pcm.bits_per_sample != spec.bits_per_sample
    {
        return Ok(None);
    }
    let restored = {
        let (samples, _) = decode_flac(&flac)?;
        pcm_bytes(&samples, pcm.bits_per_sample)
    };
    if restored.as_deref() != Some(&bytes[start..start + length]) {
        return Ok(None);
    }
    let mut output = Vec::with_capacity(flac.len() + start + 64);
    output.extend_from_slice(EXACT_MAGIC);
    push_block(&mut output, &bytes[..start]);
    push_block(&mut output, &bytes[start + length..]);
    output.extend_from_slice(&crate::archive::format::crc32(bytes).to_le_bytes());
    output.extend_from_slice(&flac);
    Ok((output.len() < bytes.len()).then_some(output))
}

/// Restores the exact WAV bytes encoded by [`wav_to_exact_flac`] (CRC-verified).
pub fn exact_flac_to_wav(data: &[u8]) -> Result<Vec<u8>, MediaError> {
    let corrupt = |message: &str| MediaError::Corrupt(format!("exact WAV stream: {message}"));
    if data.get(0..4) != Some(EXACT_MAGIC.as_slice()) {
        return Err(corrupt("bad magic"));
    }
    let header_len = le_u32(data, 4).ok_or_else(|| corrupt("truncated"))? as usize;
    let header_end = 8usize
        .checked_add(header_len)
        .ok_or_else(|| corrupt("header"))?;
    let header = data.get(8..header_end).ok_or_else(|| corrupt("header"))?;
    let trailer_len = le_u32(data, header_end).ok_or_else(|| corrupt("truncated"))? as usize;
    let trailer_start = header_end + 4;
    let trailer_end = trailer_start
        .checked_add(trailer_len)
        .ok_or_else(|| corrupt("trailer"))?;
    let trailer = data
        .get(trailer_start..trailer_end)
        .ok_or_else(|| corrupt("trailer"))?;
    let expected = le_u32(data, trailer_end).ok_or_else(|| corrupt("truncated"))?;
    let flac = data
        .get(trailer_end + 4..)
        .ok_or_else(|| corrupt("truncated"))?;
    let (samples, pcm) = decode_flac(flac)?;
    let body = pcm_bytes(&samples, pcm.bits_per_sample).ok_or_else(|| corrupt("bit depth"))?;
    let mut output = Vec::with_capacity(header.len() + body.len() + trailer.len());
    output.extend_from_slice(header);
    output.extend_from_slice(&body);
    output.extend_from_slice(trailer);
    if crate::archive::format::crc32(&output) != expected {
        return Err(corrupt("CRC32 mismatch"));
    }
    Ok(output)
}

/// Transcodes an audio (or the audio of a video) file with ffmpeg.
pub fn transcode_audio(
    ffmpeg: &Ffmpeg,
    input: &Path,
    output: &Path,
    settings: AudioSettings,
    progress: &(dyn Fn(f64) + Sync),
    cancel: &AtomicBool,
) -> Result<AudioReport, MediaError> {
    let started = Instant::now();
    let info = ffmpeg.probe(input)?;
    if info.audio().is_none() {
        return Err(MediaError::Unsupported(format!(
            "{} has no audio stream",
            input.display()
        )));
    }
    let bitrate = format!("{}k", settings.kbps);
    let (encoder, extra): (&str, Vec<&str>) = match settings.codec {
        AudioCodec::Flac => ("flac", vec!["-compression_level", "8"]),
        AudioCodec::Opus => ("libopus", vec!["-b:a", &bitrate, "-vbr", "on"]),
        AudioCodec::Aac => ("aac", vec!["-b:a", &bitrate]),
        AudioCodec::Mp3 => ("libmp3lame", vec!["-b:a", &bitrate]),
    };
    if !ffmpeg.has_encoder(encoder) {
        return Err(MediaError::Unsupported(format!("ffmpeg lacks {encoder}")));
    }
    let mut arguments: Vec<OsString> = vec!["-v".into(), "error".into(), "-i".into(), input.into()];
    arguments.extend(["-map", "0:a:0", "-vn", "-c:a", encoder].map(OsString::from));
    arguments.extend(extra.into_iter().map(OsString::from));
    arguments.push(output.into());
    ffmpeg.run(&arguments, info.duration_s, progress, cancel)?;
    let output_size = std::fs::metadata(output)
        .map_err(|error| MediaError::io(format!("stat {}", output.display()), error))?
        .len();
    Ok(AudioReport {
        encoder: encoder.to_string(),
        input_size: std::fs::metadata(input)
            .map(|metadata| metadata.len())
            .unwrap_or(info.size),
        output_size,
        elapsed_s: started.elapsed().as_secs_f64(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(bits: u16, channels: u16, frames: usize) -> Vec<u8> {
        let spec = hound::WavSpec {
            channels,
            sample_rate: 44_100,
            bits_per_sample: bits,
            sample_format: hound::SampleFormat::Int,
        };
        let mut output = Cursor::new(Vec::new());
        {
            let mut writer = hound::WavWriter::new(&mut output, spec).unwrap();
            let amplitude = f64::from((1i32 << (bits - 1)) - 1) * 0.6;
            for frame in 0..frames {
                for channel in 0..channels {
                    let phase = frame as f64 * (440.0 + f64::from(channel) * 110.0) / 44_100.0;
                    let noise = ((frame * 7919 + usize::from(channel) * 13) % 17) as f64 - 8.0;
                    writer
                        .write_sample(
                            ((phase * std::f64::consts::TAU).sin() * amplitude + noise) as i32,
                        )
                        .unwrap();
                }
            }
            writer.finalize().unwrap();
        }
        output.into_inner()
    }

    fn samples(bytes: &[u8]) -> (hound::WavSpec, Vec<i32>) {
        let mut reader = hound::WavReader::new(Cursor::new(bytes)).unwrap();
        (
            reader.spec(),
            reader.samples::<i32>().map(Result::unwrap).collect(),
        )
    }

    #[test]
    fn wav_flac_wav_is_sample_exact() {
        for (bits, channels) in [(16u16, 2u16), (24, 1), (8, 2)] {
            let original = wav(bits, channels, 20_000);
            let (flac, pcm) = wav_to_flac(&original).unwrap().unwrap();
            assert!(flac.len() < original.len());
            assert_eq!(pcm.bits_per_sample, bits);
            let restored = flac_to_wav(&flac).unwrap();
            let (spec_a, samples_a) = samples(&original);
            let (spec_b, samples_b) = samples(&restored);
            assert_eq!(spec_a.channels, spec_b.channels);
            assert_eq!(spec_a.bits_per_sample, spec_b.bits_per_sample);
            let first = samples_a.iter().zip(&samples_b).position(|(a, b)| a != b);
            assert!(
                first.is_none() && samples_a.len() == samples_b.len(),
                "{bits}-bit x{channels}: lengths {} vs {}, first mismatch {first:?} of {:?}",
                samples_a.len(),
                samples_b.len(),
                first.map(|index| (samples_a[index], samples_b[index]))
            );
        }
    }

    #[test]
    fn exact_wav_round_trip_is_byte_identical() {
        for (bits, channels) in [(16u16, 2u16), (24, 1), (8, 2)] {
            let mut original = wav(bits, channels, 20_000);
            let riff_size =
                u32::from_le_bytes([original[4], original[5], original[6], original[7]]);
            original.extend_from_slice(b"LIST\x04\x00\x00\x00INFO");
            original[4..8].copy_from_slice(&(riff_size + 12).to_le_bytes());
            let encoded = wav_to_exact_flac(&original).unwrap().unwrap();
            assert!(encoded.len() < original.len());
            assert_eq!(
                exact_flac_to_wav(&encoded).unwrap(),
                original,
                "{bits}-bit x{channels}"
            );
            let mut damaged = encoded.clone();
            damaged[8] ^= 1;
            assert!(exact_flac_to_wav(&damaged).is_err());
        }
    }

    #[test]
    fn unsupported_wav_is_skipped() {
        assert!(wav_to_flac(b"RIFF....WAVE").unwrap().is_none());
    }
}
