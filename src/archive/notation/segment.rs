use super::encoder::{is_identifier_byte, is_quote_byte, NotationConfig, NotationEncoder};
use super::token::{is_escape_byte, MAX_ADAPTIVE_TOKENS};
use super::{NotationDecoder, NotationError};

/// Result of running the notation transform over one segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedSegment {
    /// Token stream.
    pub body: Vec<u8>,
    /// Adaptive vocabulary header.
    pub vocab: Vec<u8>,
}

fn emit_gap(encoder: &mut NotationEncoder, gap: &[u8]) -> Result<(), NotationError> {
    if gap.is_empty() {
        return Ok(());
    }
    if gap.iter().any(|&b| is_quote_byte(b) || is_escape_byte(b))
        || ((4..=16).contains(&gap.len()) && encoder.is_vocabulary_token(gap))
    {
        encoder.feed_literal_string(gap)
    } else {
        encoder.feed_raw_bytes(gap)
    }
}

/// Encodes a segment with the adaptive notation transform.
///
/// Returns `None` when the input is empty or the transform cannot be applied.
pub fn encode_segment(data: &[u8]) -> Option<EncodedSegment> {
    if data.is_empty() {
        return None;
    }
    encode_segment_inner(data).ok().flatten()
}

fn encode_segment_inner(data: &[u8]) -> Result<Option<EncodedSegment>, NotationError> {
    let config = NotationConfig {
        enable_adaptive_vocab: true,
        max_adaptive_tokens: MAX_ADAPTIVE_TOKENS,
        ..NotationConfig::default()
    };
    let mut encoder = NotationEncoder::new(config)?;
    encoder.feed_data(data)?;
    let mut gap_start = 0;
    let mut position = 0;
    while position < data.len() {
        let current = data[position];
        let (start, end) = if is_quote_byte(current) {
            let start = position + 1;
            // Vocabulary entries are at most 16 bytes, so a farther closing
            // quote cannot yield a match here.
            let lookahead = &data[start..data.len().min(start + 17)];
            let Some(length) = lookahead.iter().position(|&b| b == current) else {
                position += 1;
                continue;
            };
            (start, start + length)
        } else if is_identifier_byte(current) {
            let start = position;
            while position < data.len() && is_identifier_byte(data[position]) {
                position += 1;
            }
            (start, position)
        } else {
            position += 1;
            continue;
        };
        let token = &data[start..end];
        if (4..=16).contains(&token.len()) && encoder.is_vocabulary_token(token) {
            emit_gap(&mut encoder, &data[gap_start..start])?;
            encoder.feed_literal_string(token)?;
            gap_start = end;
            position = end;
        } else if is_quote_byte(current) {
            position += 1;
        }
    }
    emit_gap(&mut encoder, &data[gap_start..])?;
    encoder.finalize();
    let (body, vocab) = encoder.into_parts();
    Ok((!body.is_empty()).then_some(EncodedSegment { body, vocab }))
}

/// Decodes a notation body with its vocabulary header, bounded by `max_output` bytes.
pub fn decode_segment(
    body: &[u8],
    vocab: &[u8],
    max_output: usize,
) -> Result<Vec<u8>, NotationError> {
    if body.is_empty() {
        return Err(NotationError::TruncatedStream);
    }
    let mut decoder = NotationDecoder::new(max_output);
    decoder.set_vocab_header(vocab)?;
    decoder.feed_encoded_data(body);
    decoder.finalize();
    if let Some(error) = decoder.error() {
        return Err(error);
    }
    let output = decoder.into_decoded();
    if output.is_empty() {
        return Err(NotationError::TruncatedStream);
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_json_round_trips_and_shrinks() {
        let mut json = String::from("[");
        for index in 0..200 {
            json.push_str(&format!(
                r#"{{"device_id":"sensor-{index}","temperature":{},"location":"warehouse","status":"nominal"}},"#,
                index % 37
            ));
        }
        json.push(']');
        let encoded = encode_segment(json.as_bytes()).unwrap();
        assert!(encoded.body.len() < json.len());
        let decoded = decode_segment(&encoded.body, &encoded.vocab, json.len()).unwrap();
        assert_eq!(decoded, json.as_bytes());
    }

    #[test]
    fn binary_with_escape_bytes_round_trips() {
        let data: Vec<u8> = (0..4096u32).map(|value| (value * 31 % 256) as u8).collect();
        let encoded = encode_segment(&data).unwrap();
        assert_eq!(
            decode_segment(&encoded.body, &encoded.vocab, data.len()).unwrap(),
            data
        );
    }

    #[test]
    fn unterminated_quotes_round_trip() {
        let data = br#"name "unterminated 'mixed` quotes "name" name name name"#;
        let encoded = encode_segment(data).unwrap();
        assert_eq!(
            decode_segment(&encoded.body, &encoded.vocab, data.len()).unwrap(),
            data
        );
    }

    #[test]
    fn decode_respects_output_limit() {
        let data = b"alpha beta gamma alpha beta gamma alpha beta gamma".repeat(4);
        let encoded = encode_segment(&data).unwrap();
        assert_eq!(
            decode_segment(&encoded.body, &encoded.vocab, data.len() - 1),
            Err(NotationError::LiteralTooLarge)
        );
    }
}
