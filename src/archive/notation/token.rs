/// Core opcodes of the Janus Notation grammar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum NotationToken {
    NullValue = 0x00,
    BooleanTrue = 0x01,
    BooleanFalse = 0x02,
    ObjectBegin = 0x03,
    ObjectEnd = 0x04,
    ArrayBegin = 0x05,
    ArrayEnd = 0x06,
    KeyValueSeparator = 0x07,
    ItemSeparator = 0x08,
    TupleBegin = 0x09,
    TupleEnd = 0x0A,
    GenericBegin = 0x0B,
    GenericEnd = 0x0C,
    Assignment = 0x0D,
    StatementTerminator = 0x0E,
    ExplicitNewline = 0x0F,
    Indent = 0x10,
    Dedent = 0x11,
    LiteralZero = 0x20,
    LiteralOne = 0x21,
    LiteralMinusOne = 0x22,
    LiteralEmptyString = 0x23,
    LiteralEmptyArray = 0x24,
    LiteralEmptyObject = 0x25,
    LiteralTwo = 0x26,
    LiteralEleven = 0x2F,
    KeyId = 0x40,
    KeywordClass = 0x80,
    LiteralString = 0xF0,
    LiteralInteger = 0xF1,
    LiteralFloat = 0xF2,
    LiteralDouble = 0xF3,
    Reference = 0xF4,
    Repetition = 0xF5,
}

impl NotationToken {
    pub fn byte(self) -> u8 {
        self as u8
    }
}

/// Highest opcode that is emitted verbatim (with the 0x20..=0x2F literal exceptions).
pub const CORE_END: u8 = 0xBF;
/// First opcode reserved for per-segment adaptive vocabulary entries.
pub const ADAPTIVE_BEGIN: u8 = 0xC0;
/// Last opcode reserved for per-segment adaptive vocabulary entries.
pub const ADAPTIVE_END: u8 = 0xEF;
/// Maximum number of adaptive vocabulary entries per segment.
pub const MAX_ADAPTIVE_TOKENS: usize = 48;

/// Bytes that cannot pass through a notation stream unescaped.
pub fn is_escape_byte(byte: u8) -> bool {
    (0x20..=0x2F).contains(&byte) || byte >= 0xC0
}
