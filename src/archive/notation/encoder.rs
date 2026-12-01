use std::collections::{HashMap, HashSet};

use super::token::{NotationToken, ADAPTIVE_BEGIN, MAX_ADAPTIVE_TOKENS};
use super::varint::{encode_signed, push_unsigned};
use super::NotationError;

/// Whitespace policy carried over from the original configuration surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WhitespaceMode {
    Preserve,
    Normalize,
    #[default]
    Ignore,
}

/// Encoder configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotationConfig {
    pub enable_adaptive_vocab: bool,
    pub max_adaptive_tokens: usize,
    pub whitespace_mode: WhitespaceMode,
}

impl Default for NotationConfig {
    fn default() -> Self {
        Self {
            enable_adaptive_vocab: false,
            max_adaptive_tokens: MAX_ADAPTIVE_TOKENS,
            whitespace_mode: WhitespaceMode::Ignore,
        }
    }
}

pub(crate) fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
}

pub(crate) fn is_quote_byte(byte: u8) -> bool {
    matches!(byte, b'"' | b'\'' | b'`')
}

/// Counts quoted strings and identifier runs exactly like Janus 0.2.
pub(crate) fn collect_frequencies(data: &[u8], frequencies: &mut HashMap<Vec<u8>, u32>) {
    let mut position = 0;
    while position < data.len() {
        let current = data[position];
        if is_quote_byte(current) {
            let start = position + 1;
            let mut end = start;
            while end < data.len() && data[end] != current {
                end += 1;
            }
            if end > start {
                *frequencies.entry(data[start..end].to_vec()).or_insert(0) += 1;
            }
            position = end;
            if position < data.len() && data[position] == current {
                position += 1;
            }
            continue;
        }
        if is_identifier_byte(current) {
            let start = position;
            while position < data.len() && is_identifier_byte(data[position]) {
                position += 1;
            }
            let length = position - start;
            if (2..=64).contains(&length) {
                *frequencies
                    .entry(data[start..position].to_vec())
                    .or_insert(0) += 1;
            }
            continue;
        }
        position += 1;
    }
}

/// Ranks vocabulary candidates: 4..=16 bytes, frequency >= max/40 (min 2), best first.
pub(crate) fn rank_vocabulary(frequencies: &HashMap<Vec<u8>, u32>, limit: usize) -> Vec<Vec<u8>> {
    let max_frequency = frequencies.values().copied().max().unwrap_or(0);
    let threshold = (max_frequency / 40).max(2);
    let mut ranked: Vec<(&Vec<u8>, u32)> = frequencies
        .iter()
        .filter(|(token, &count)| (4..=16).contains(&token.len()) && count >= threshold)
        .map(|(token, &count)| (token, count))
        .collect();
    ranked.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(right.0)));
    ranked
        .into_iter()
        .take(limit)
        .map(|(token, _)| token.clone())
        .collect()
}

/// Streaming notation encoder producing a token body and an adaptive vocabulary header.
#[derive(Debug, Clone)]
pub struct NotationEncoder {
    config: NotationConfig,
    body: Vec<u8>,
    vocab_header: Vec<u8>,
    finalized: bool,
    vocab_built: bool,
    adaptive_lookup: HashMap<Vec<u8>, u8>,
    frequencies: HashMap<Vec<u8>, u32>,
}

impl NotationEncoder {
    /// Creates an encoder; fails when more than 48 adaptive tokens are requested.
    pub fn new(config: NotationConfig) -> Result<Self, NotationError> {
        if config.max_adaptive_tokens > MAX_ADAPTIVE_TOKENS {
            return Err(NotationError::AdaptiveVocabOverflow);
        }
        Ok(Self {
            config,
            body: Vec::new(),
            vocab_header: Vec::new(),
            finalized: false,
            vocab_built: false,
            adaptive_lookup: HashMap::new(),
            frequencies: HashMap::new(),
        })
    }

    /// Clears all state so the encoder can be reused.
    pub fn reset(&mut self) {
        self.body.clear();
        self.vocab_header.clear();
        self.finalized = false;
        self.vocab_built = false;
        self.adaptive_lookup.clear();
        self.frequencies.clear();
    }

    fn ensure_open(&self) -> Result<(), NotationError> {
        if self.finalized {
            Err(NotationError::AlreadyFinalized)
        } else {
            Ok(())
        }
    }

    /// Analyses `data` for adaptive vocabulary candidates.
    pub fn feed_data(&mut self, data: &[u8]) -> Result<(), NotationError> {
        self.ensure_open()?;
        if data.is_empty() {
            return Ok(());
        }
        collect_frequencies(data, &mut self.frequencies);
        if self.config.enable_adaptive_vocab {
            self.build_vocabulary_if_needed();
        }
        Ok(())
    }

    /// Appends a core token.
    pub fn feed_token(&mut self, token: NotationToken) -> Result<(), NotationError> {
        self.ensure_open()?;
        self.body.push(token.byte());
        Ok(())
    }

    /// Appends a string literal, substituting an adaptive opcode when one exists.
    pub fn feed_literal_string(&mut self, data: &[u8]) -> Result<(), NotationError> {
        self.ensure_open()?;
        self.emit_literal_string(data);
        Ok(())
    }

    /// Appends an integer literal.
    ///
    /// Values 0, 1 and 3..=11 use single-byte opcodes. The value 2 is written as a
    /// varint literal because opcode `0x22` decodes to `-1` (a defect in Janus 0.2).
    pub fn feed_literal_integer(&mut self, value: i32) -> Result<(), NotationError> {
        self.ensure_open()?;
        match value {
            -1 => self.body.push(NotationToken::LiteralMinusOne.byte()),
            0 | 1 | 3..=11 => self
                .body
                .push(NotationToken::LiteralZero.byte() + value as u8),
            _ => {
                self.body.push(NotationToken::LiteralInteger.byte());
                self.body.extend_from_slice(&encode_signed(value));
            }
        }
        Ok(())
    }

    /// Appends a 32-bit float literal.
    pub fn feed_literal_float(&mut self, value: f32) -> Result<(), NotationError> {
        self.ensure_open()?;
        self.body.push(NotationToken::LiteralFloat.byte());
        self.body.extend_from_slice(&value.to_le_bytes());
        Ok(())
    }

    /// Appends a 64-bit float literal.
    pub fn feed_literal_double(&mut self, value: f64) -> Result<(), NotationError> {
        self.ensure_open()?;
        self.body.push(NotationToken::LiteralDouble.byte());
        self.body.extend_from_slice(&value.to_le_bytes());
        Ok(())
    }

    /// Appends bytes verbatim; the caller guarantees they contain no escape bytes.
    pub fn feed_raw_bytes(&mut self, data: &[u8]) -> Result<(), NotationError> {
        self.ensure_open()?;
        self.body.extend_from_slice(data);
        Ok(())
    }

    /// Builds the vocabulary (if enabled) and freezes the encoder.
    pub fn finalize(&mut self) {
        if self.finalized {
            return;
        }
        self.build_vocabulary_if_needed();
        self.finalized = true;
    }

    /// Encoded token body.
    pub fn encoded_data(&self) -> &[u8] {
        &self.body
    }

    /// Adaptive vocabulary header (empty when adaptive vocabulary is disabled).
    pub fn vocab_header(&self) -> &[u8] {
        &self.vocab_header
    }

    pub fn is_finalized(&self) -> bool {
        self.finalized
    }

    /// Returns true when `token` was selected into the adaptive vocabulary.
    pub fn is_vocabulary_token(&self, token: &[u8]) -> bool {
        self.adaptive_lookup.contains_key(token)
    }

    fn build_vocabulary_if_needed(&mut self) {
        if self.vocab_built || !self.config.enable_adaptive_vocab {
            return;
        }
        let selected = rank_vocabulary(&self.frequencies, self.config.max_adaptive_tokens);
        self.vocab_header.push(selected.len() as u8);
        for (opcode, text) in (ADAPTIVE_BEGIN..).zip(selected) {
            self.vocab_header.push(opcode);
            push_unsigned(&mut self.vocab_header, text.len() as u32);
            self.vocab_header.extend_from_slice(&text);
            self.adaptive_lookup.insert(text, opcode);
        }
        self.vocab_built = true;
    }

    fn emit_literal_string(&mut self, data: &[u8]) {
        if self.config.enable_adaptive_vocab && self.vocab_built {
            if let Some(&opcode) = self.adaptive_lookup.get(data) {
                self.body.push(opcode);
                return;
            }
        }
        self.body.push(NotationToken::LiteralString.byte());
        push_unsigned(&mut self.body, data.len() as u32);
        self.body.extend_from_slice(data);
    }
}

#[derive(Debug, Default)]
pub(crate) struct VocabularySet(HashSet<Vec<u8>>);

impl VocabularySet {
    pub(crate) fn from_data(data: &[u8]) -> Self {
        let mut frequencies = HashMap::new();
        collect_frequencies(data, &mut frequencies);
        Self(
            rank_vocabulary(&frequencies, MAX_ADAPTIVE_TOKENS)
                .into_iter()
                .collect(),
        )
    }

    pub(crate) fn contains(&self, token: &[u8]) -> bool {
        self.0.contains(token)
    }
}
