//! Dictionary candidates for repeated text interleaved with decimal fields.
//! All output uses the existing adaptive vocabulary and literal opcodes.

use std::collections::HashMap;

use super::{
    is_escape_byte, EncodedSegment, NotationConfig, NotationEncoder, NotationError,
    MAX_ADAPTIVE_TOKENS,
};

const WINDOW: usize = 32 * 1024;
const MAX_FRAGMENT: usize = 96;

// Long literals are split, but decimal runs stay intact so leading zeros
// and very large integers are never reformatted by accident.
fn fields(mut data: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        let digits = data.first()?.is_ascii_digit();
        let limit = if digits {
            data.len()
        } else {
            data.len().min(MAX_FRAGMENT)
        };
        let len = data[..limit]
            .iter()
            .position(|byte| byte.is_ascii_digit() != digits)
            .unwrap_or(limit);
        let (field, rest) = data.split_at(len);
        data = rest;
        Some(field)
    })
}

fn dictionary(data: &[u8]) -> Option<Vec<Vec<u8>>> {
    if data.len() < 2048 {
        return None;
    }
    let width = WINDOW.min(data.len() / 3);
    let last = data.len() - width;
    let windows = [0, last / 2, last].map(|start| &data[start..start + width]);
    let mut digits = 0;
    let mut controls = 0;
    for &byte in windows.iter().flat_map(|window| window.iter()) {
        digits += usize::from(byte.is_ascii_digit());
        controls += usize::from(byte.is_ascii_control() && !byte.is_ascii_whitespace());
    }
    let sampled = 3 * width;
    if digits * 50 < sampled || controls * 25 > sampled {
        return None;
    }

    let mut counts = HashMap::<&[u8], usize>::new();
    for field in windows.into_iter().flat_map(fields) {
        if !field[0].is_ascii_digit() && (field.len() > 1 || is_escape_byte(field[0])) {
            *counts.entry(field).or_default() += 1;
        }
    }
    let mut ranked: Vec<_> = counts
        .into_iter()
        .filter(|&(_, count)| count >= 3)
        .map(|(field, count)| (field, (field.len() + 1) * count))
        .collect();
    ranked.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    ranked.truncate(MAX_ADAPTIVE_TOKENS);
    let covered: usize = ranked.iter().map(|(_, score)| score).sum();
    if covered < sampled / 4 {
        return None;
    }
    Some(
        ranked
            .into_iter()
            .map(|(field, _)| field.to_vec())
            .collect(),
    )
}

fn decimal(field: &[u8]) -> Option<i32> {
    if field.len() > 9 || (field.len() > 1 && field[0] == b'0') {
        return None;
    }
    let value = field
        .iter()
        .fold(0i32, |n, &digit| n * 10 + i32::from(digit - b'0'));
    let bytes = match value {
        0 | 1 | 3..=11 => 1,
        _ => 1 + (32 - ((value as u32) << 1).leading_zeros()).div_ceil(7) as usize,
    };
    (bytes <= field.len()).then_some(value)
}

fn encode(
    data: &[u8],
    vocabulary: Vec<Vec<u8>>,
    integers: bool,
) -> Result<EncodedSegment, NotationError> {
    let mut encoder = NotationEncoder::new(NotationConfig {
        enable_adaptive_vocab: true,
        ..NotationConfig::default()
    })?;
    encoder.install_vocabulary(vocabulary);
    let mut start = 0;
    let mut position = 0;
    for field in fields(data) {
        let digits = field[0].is_ascii_digit();
        let selected = !digits && encoder.is_vocabulary_token(field);
        if digits || selected {
            if start != position {
                let literal = &data[start..position];
                if literal.iter().copied().any(is_escape_byte) {
                    encoder.feed_literal_string(literal)?;
                } else {
                    encoder.feed_raw_bytes(literal)?;
                }
            }
            if selected {
                encoder.feed_literal_string(field)?;
            } else if let Some(value) = integers.then(|| decimal(field)).flatten() {
                encoder.feed_literal_integer(value)?;
            } else {
                encoder.feed_raw_bytes(field)?;
            }
            start = position + field.len();
        }
        position += field.len();
    }
    if start < data.len() {
        encoder.feed_literal_string(&data[start..])?;
    }
    encoder.finalize();
    let (body, vocab) = encoder.into_parts();
    Ok(EncodedSegment { body, vocab })
}

pub(crate) fn encode_templates(data: &[u8], integers: bool) -> Option<EncodedSegment> {
    let result = encode(data, dictionary(data)?, integers).ok()?;
    // Require a useful reduction before spending another backend pass.
    let bytes = result.body.len() + result.vocab.len();
    (bytes < data.len() * 3 / 4).then_some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::notation::decode_segment;

    #[test]
    fn preserves_literal_spelling_and_arbitrary_bytes() {
        let mut data = "position[00004] = { x: -1.20e-5, y: 123456789012345, id: 2, note: '🦔' }\n"
            .as_bytes()
            .repeat(260);
        data.extend_from_slice(&[0xF5, 0xC0, b'0', b'0', 0xFF, 0x01]);
        for integers in [false, true] {
            let encoded = encode_templates(&data, integers).unwrap();
            assert_eq!(
                decode_segment(&encoded.body, &encoded.vocab, data.len()).unwrap(),
                data
            );
        }
    }

    #[test]
    fn skips_binary_and_unstructured_inputs() {
        assert!(encode_templates(&[0; 65536], true).is_none());
        assert!(encode_templates(&[b'9'; 65536], true).is_none());
        assert!(encode_templates(&[b'z'; 65536], false).is_none());
    }
}
