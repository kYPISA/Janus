use super::encoder::{
    is_identifier_byte, is_quote_byte, NotationConfig, NotationEncoder, VocabularySet,
};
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

struct SegmentWriter<'vocab> {
    encoder: NotationEncoder,
    vocabulary: &'vocab VocabularySet,
    gap: Vec<u8>,
    gap_dirty: bool,
}

impl SegmentWriter<'_> {
    fn flush_gap(&mut self) -> Result<(), NotationError> {
        if self.gap.is_empty() {
            return Ok(());
        }
        let as_literal =
            self.gap_dirty || (self.gap.len() >= 2 && self.vocabulary.contains(&self.gap));
        if as_literal {
            self.encoder.feed_literal_string(&self.gap)?;
        } else {
            self.encoder.feed_raw_bytes(&self.gap)?;
        }
        self.gap.clear();
        self.gap_dirty = false;
        Ok(())
    }

    fn matches_vocabulary(&self, token: &[u8]) -> bool {
        (4..=16).contains(&token.len()) && self.vocabulary.contains(token)
    }

    fn emit_vocabulary_token(&mut self, token: &[u8]) -> Result<bool, NotationError> {
        if !self.matches_vocabulary(token) {
            return Ok(false);
        }
        self.flush_gap()?;
        self.encoder.feed_literal_string(token)?;
        Ok(true)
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
    let vocabulary = VocabularySet::from_data(data);
    let mut writer = SegmentWriter {
        encoder,
        vocabulary: &vocabulary,
        gap: Vec::new(),
        gap_dirty: false,
    };

    let mut position = 0;
    while position < data.len() {
        let current = data[position];
        if is_quote_byte(current) {
            let mut end = position + 1;
            while end < data.len() && data[end] != current {
                end += 1;
            }
            let content = &data[position + 1..end];
            if end < data.len() && writer.matches_vocabulary(content) {
                writer.gap.push(current);
                writer.gap_dirty = true;
                writer.flush_gap()?;
                writer.encoder.feed_literal_string(content)?;
                position = end;
                continue;
            }
            writer.gap.push(current);
            writer.gap_dirty = true;
            position += 1;
            continue;
        }
        if is_identifier_byte(current) {
            let start = position;
            while position < data.len() && is_identifier_byte(data[position]) {
                position += 1;
            }
            let token = &data[start..position];
            if !writer.emit_vocabulary_token(token)? {
                writer.gap.extend_from_slice(token);
                if token.iter().any(|&byte| is_escape_byte(byte)) {
                    writer.gap_dirty = true;
                }
            }
            continue;
        }
        writer.gap.push(current);
        if is_escape_byte(current) {
            writer.gap_dirty = true;
        }
        position += 1;
    }
    writer.flush_gap()?;

    let mut encoder = writer.encoder;
    encoder.finalize();
    if encoder.encoded_data().is_empty() {
        return Ok(None);
    }
    Ok(Some(EncodedSegment {
        body: encoder.encoded_data().to_vec(),
        vocab: encoder.vocab_header().to_vec(),
    }))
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
