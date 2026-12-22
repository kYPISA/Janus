use std::collections::HashMap;

use super::token::{NotationToken, ADAPTIVE_BEGIN, ADAPTIVE_END, CORE_END, MAX_ADAPTIVE_TOKENS};
use super::varint::{decode_signed, decode_unsigned};
use super::NotationError;

const MAX_VOCAB_HEADER: usize = 1024 * 1024;
const MAX_PENDING_INPUT: usize = 64 * 1024 * 1024;
const MAX_REPETITION_DEPTH: usize = 64;

/// Notation decoder with a hard output limit.
///
/// Errors are sticky: the first error wins and the output is discarded on
/// [`finalize`](Self::finalize), matching the original decoder contract.
#[derive(Debug, Clone)]
pub struct NotationDecoder {
    adaptive_vocab: HashMap<u8, Vec<u8>>,
    pending_input: Vec<u8>,
    output: Vec<u8>,
    position: usize,
    error: Option<NotationError>,
    finalized: bool,
    max_output: usize,
}

impl NotationDecoder {
    pub fn new(max_output: usize) -> Self {
        Self {
            adaptive_vocab: HashMap::new(),
            pending_input: Vec::new(),
            output: Vec::new(),
            position: 0,
            error: None,
            finalized: false,
            max_output,
        }
    }

    /// Loads an adaptive vocabulary header. Hard format violations return an error
    /// immediately; recoverable ones are recorded as the sticky decoder error.
    pub fn set_vocab_header(&mut self, header: &[u8]) -> Result<(), NotationError> {
        self.adaptive_vocab.clear();
        if header.is_empty() {
            return Ok(());
        }
        if header.len() > MAX_VOCAB_HEADER {
            return Err(NotationError::InvalidToken);
        }
        let (count, mut position) = decode_unsigned(header)?;
        if count as usize > MAX_ADAPTIVE_TOKENS {
            return Err(NotationError::AdaptiveVocabOverflow);
        }
        for _ in 0..count {
            let Some(&opcode) = header.get(position) else {
                self.set_error(NotationError::TruncatedStream);
                return Ok(());
            };
            position += 1;
            if !(ADAPTIVE_BEGIN..=ADAPTIVE_END).contains(&opcode)
                || self.adaptive_vocab.contains_key(&opcode)
            {
                self.set_error(NotationError::InvalidToken);
                return Ok(());
            }
            let (text_length, consumed) = decode_unsigned(&header[position..])?;
            position += consumed;
            let text_length = text_length as usize;
            if text_length == 0 || text_length > 65_535 || text_length > header.len() - position {
                self.set_error(NotationError::TruncatedStream);
                return Ok(());
            }
            self.adaptive_vocab
                .insert(opcode, header[position..position + text_length].to_vec());
            position += text_length;
        }
        if position != header.len() {
            self.set_error(NotationError::InvalidToken);
        }
        Ok(())
    }

    /// Queues encoded bytes for decoding.
    pub fn feed_encoded_data(&mut self, data: &[u8]) {
        if self.finalized {
            self.set_error(NotationError::AlreadyFinalized);
            return;
        }
        if data.len() > MAX_PENDING_INPUT - self.pending_input.len() {
            self.set_error(NotationError::LiteralTooLarge);
            return;
        }
        self.pending_input.extend_from_slice(data);
    }

    /// Decodes all queued input. On error the output is cleared.
    pub fn finalize(&mut self) {
        if self.finalized {
            return;
        }
        self.finalized = true;
        self.position = 0;
        while self.error.is_none() && self.position < self.pending_input.len() {
            if let Err(error) = self.process_next_token(0) {
                self.set_error(error);
            }
        }
        if self.error.is_some() {
            self.output.clear();
        }
    }

    pub fn decoded_data(&self) -> &[u8] {
        &self.output
    }

    pub fn into_decoded(self) -> Vec<u8> {
        self.output
    }

    pub fn has_error(&self) -> bool {
        self.error.is_some()
    }

    pub fn error(&self) -> Option<NotationError> {
        self.error
    }

    fn set_error(&mut self, error: NotationError) {
        if self.error.is_none() {
            self.error = Some(error);
        }
    }

    fn check_growth(&self, length: usize) -> Result<(), NotationError> {
        if length > self.max_output.saturating_sub(self.output.len()) {
            Err(NotationError::LiteralTooLarge)
        } else {
            Ok(())
        }
    }

    fn emit(&mut self, bytes: &[u8]) -> Result<(), NotationError> {
        self.check_growth(bytes.len())?;
        self.output.extend_from_slice(bytes);
        Ok(())
    }

    fn remaining(&self) -> &[u8] {
        &self.pending_input[self.position..]
    }

    fn process_next_token(&mut self, depth: usize) -> Result<(), NotationError> {
        let Some(&opcode) = self.pending_input.get(self.position) else {
            return Err(NotationError::TruncatedStream);
        };
        self.position += 1;

        if opcode <= CORE_END {
            if opcode == NotationToken::LiteralMinusOne.byte() {
                return self.emit(b"-1");
            }
            if (NotationToken::LiteralZero.byte()..=NotationToken::LiteralEleven.byte())
                .contains(&opcode)
            {
                let number = opcode - NotationToken::LiteralZero.byte();
                return if number < 10 {
                    self.emit(&[b'0' + number])
                } else {
                    self.emit(&[b'1', b'0' + number - 10])
                };
            }
            return self.emit(&[opcode]);
        }

        if (ADAPTIVE_BEGIN..=ADAPTIVE_END).contains(&opcode) {
            let text = self
                .adaptive_vocab
                .get(&opcode)
                .ok_or(NotationError::InvalidToken)?;
            self.check_growth(text.len())?;
            self.output.extend_from_slice(text);
            return Ok(());
        }

        match opcode {
            opcode if opcode == NotationToken::LiteralString.byte() => {
                let (length, consumed) = decode_unsigned(self.remaining())?;
                self.position += consumed;
                let length = length as usize;
                if length > self.pending_input.len() - self.position {
                    return Err(NotationError::TruncatedStream);
                }
                let start = self.position;
                self.position += length;
                self.check_growth(length)?;
                let (input, output) = (&self.pending_input, &mut self.output);
                output.extend_from_slice(&input[start..start + length]);
                Ok(())
            }
            opcode if opcode == NotationToken::LiteralInteger.byte() => {
                let (value, consumed) = decode_signed(self.remaining())?;
                self.position += consumed;
                self.emit(value.to_string().as_bytes())
            }
            opcode if opcode == NotationToken::LiteralFloat.byte() => {
                let bytes = self.take_fixed::<4>()?;
                let value = f32::from_le_bytes(bytes);
                self.emit(format_general(f64::from(value)).as_bytes())
            }
            opcode if opcode == NotationToken::LiteralDouble.byte() => {
                let bytes = self.take_fixed::<8>()?;
                let value = f64::from_le_bytes(bytes);
                self.emit(format_general(value).as_bytes())
            }
            opcode if opcode == NotationToken::Reference.byte() => {
                let (_, consumed) = decode_unsigned(self.remaining())?;
                self.position += consumed;
                Err(NotationError::InvalidToken)
            }
            opcode if opcode == NotationToken::Repetition.byte() => {
                let (count, consumed) = decode_unsigned(self.remaining())?;
                self.position += consumed;
                if count == 0 {
                    return Ok(());
                }
                if self.position >= self.pending_input.len() {
                    return Err(NotationError::TruncatedStream);
                }
                if depth >= MAX_REPETITION_DEPTH {
                    return Err(NotationError::InvalidToken);
                }
                let output_start = self.output.len();
                self.process_next_token(depth + 1)?;
                let segment_length = self.output.len() - output_start;
                if segment_length == 0 {
                    return Ok(());
                }
                let extra = segment_length
                    .checked_mul((count - 1) as usize)
                    .ok_or(NotationError::LiteralTooLarge)?;
                self.check_growth(extra)?;
                let end = self.output.len() + extra;
                while self.output.len() < end {
                    let available = self.output.len() - output_start;
                    let copy = available.min(end - self.output.len());
                    self.output
                        .extend_from_within(output_start..output_start + copy);
                }
                Ok(())
            }
            _ => Err(NotationError::InvalidToken),
        }
    }

    fn take_fixed<const N: usize>(&mut self) -> Result<[u8; N], NotationError> {
        if N > self.pending_input.len() - self.position {
            return Err(NotationError::TruncatedStream);
        }
        let mut bytes = [0u8; N];
        bytes.copy_from_slice(&self.pending_input[self.position..self.position + N]);
        self.position += N;
        Ok(bytes)
    }
}

/// Formats a float like C's `printf("%g")` (six significant digits).
pub(crate) fn format_general(value: f64) -> String {
    if value.is_nan() {
        return if value.is_sign_negative() {
            "-nan"
        } else {
            "nan"
        }
        .to_string();
    }
    if value.is_infinite() {
        return if value < 0.0 { "-inf" } else { "inf" }.to_string();
    }
    if value == 0.0 {
        return if value.is_sign_negative() { "-0" } else { "0" }.to_string();
    }
    const PRECISION: i32 = 6;
    let scientific = format!("{:.*e}", (PRECISION - 1) as usize, value);
    let (mantissa, exponent) = scientific
        .split_once('e')
        .unwrap_or((scientific.as_str(), "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if (-4..PRECISION).contains(&exponent) {
        let decimals = (PRECISION - 1 - exponent).max(0) as usize;
        trim_fraction(&format!("{value:.decimals$}"))
    } else {
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{}e{}{:02}", trim_fraction(mantissa), sign, exponent.abs())
    }
}

fn trim_fraction(text: &str) -> String {
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn general_format_matches_printf() {
        let cases = [
            (1.23456, "1.23456"),
            (2.5, "2.5"),
            (100000.0, "100000"),
            (1000000.0, "1e+06"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (-1.5e-10, "-1.5e-10"),
            (123456789.0, "1.23457e+08"),
            (0.1, "0.1"),
            (1.0, "1"),
        ];
        for (value, expected) in cases {
            assert_eq!(format_general(value), expected, "value {value}");
        }
    }

    #[test]
    fn repetitions_are_bounded_by_the_decoded_size() {
        let mut decoder = NotationDecoder::new(10);
        decoder.feed_encoded_data(&[0xF5, 5, 0xF0, 2, b'x', b'y']);
        decoder.finalize();
        assert_eq!(decoder.decoded_data(), b"xyxyxyxyxy");

        for (byte, expected) in [(0, None), (1, Some(NotationError::LiteralTooLarge))] {
            let mut decoder = NotationDecoder::new(16);
            decoder.feed_encoded_data(&[0xF5, 255, 255, 255, 255, 15, 0xF0, byte, b'x']);
            decoder.finalize();
            assert_eq!(decoder.error(), expected);
        }
    }

    #[test]
    fn nested_repetition_depth_is_bounded() {
        let mut body = Vec::new();
        for _ in 0..200 {
            body.extend_from_slice(&[0xF5, 0x01]);
        }
        body.push(b'a');
        let mut decoder = NotationDecoder::new(1024);
        decoder.feed_encoded_data(&body);
        decoder.finalize();
        assert_eq!(decoder.error(), Some(NotationError::InvalidToken));
        assert!(decoder.decoded_data().is_empty());
    }
}
