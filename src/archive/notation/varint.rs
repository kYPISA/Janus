use super::NotationError;

/// Appends the LEB128 encoding of `value` to `output` and returns the byte count.
pub fn push_unsigned(output: &mut Vec<u8>, mut value: u32) -> usize {
    let start = output.len();
    while value >= 0x80 {
        output.push((value & 0x7F) as u8 | 0x80);
        value >>= 7;
    }
    output.push(value as u8);
    output.len() - start
}

/// Returns the LEB128 encoding of `value`.
pub fn encode_unsigned(value: u32) -> Vec<u8> {
    let mut output = Vec::with_capacity(5);
    push_unsigned(&mut output, value);
    output
}

/// Returns the zig-zag + LEB128 encoding of `value`.
pub fn encode_signed(value: i32) -> Vec<u8> {
    let zigzag = ((value as u32) << 1) ^ ((value >> 31) as u32);
    encode_unsigned(zigzag)
}

/// Decodes an unsigned 32-bit LEB128 value, returning `(value, bytes_consumed)`.
pub fn decode_unsigned(input: &[u8]) -> Result<(u32, usize), NotationError> {
    let mut value = 0u32;
    let mut shift = 0u32;
    for (index, &byte) in input.iter().enumerate() {
        if shift == 28 && byte & 0xF0 != 0 {
            return Err(NotationError::MalformedVarint);
        }
        value |= u32::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return Ok((value, index + 1));
        }
        shift += 7;
        if shift >= 32 {
            return Err(NotationError::MalformedVarint);
        }
    }
    Err(NotationError::TruncatedStream)
}

/// Decodes a zig-zag signed 32-bit varint, returning `(value, bytes_consumed)`.
pub fn decode_signed(input: &[u8]) -> Result<(i32, usize), NotationError> {
    let (zigzag, consumed) = decode_unsigned(input)?;
    let value = ((zigzag >> 1) as i32) ^ -((zigzag & 1) as i32);
    Ok((value, consumed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsigned_round_trip_boundaries() {
        for value in [0u32, 1, 127, 128, 300, 16_383, 16_384, u32::MAX] {
            let encoded = encode_unsigned(value);
            assert_eq!(decode_unsigned(&encoded).unwrap(), (value, encoded.len()));
        }
        assert_eq!(encode_unsigned(300), vec![0xAC, 0x02]);
    }

    #[test]
    fn signed_round_trip() {
        for value in [0, -1, 1, -64, 64, i32::MIN, i32::MAX, -12_345] {
            let encoded = encode_signed(value);
            assert_eq!(decode_signed(&encoded).unwrap().0, value);
        }
    }

    #[test]
    fn rejects_overlong_and_truncated() {
        assert_eq!(
            decode_unsigned(&[0x80, 0x80]),
            Err(NotationError::TruncatedStream)
        );
        assert_eq!(
            decode_unsigned(&[0xFF, 0xFF, 0xFF, 0xFF, 0x10]),
            Err(NotationError::MalformedVarint)
        );
        assert_eq!(
            decode_unsigned(&[0xFF, 0xFF, 0xFF, 0xFF, 0x8F, 0x01]),
            Err(NotationError::MalformedVarint)
        );
        assert_eq!(decode_unsigned(&[]), Err(NotationError::TruncatedStream));
    }
}
