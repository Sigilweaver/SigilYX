//! E2 compact record field decoding.
//!
//! E2 uses variable-length, compact encoding for all field types:
//! - Integers use a width prefix byte (`0x06` = 0, `0x07` = 1-byte unsigned,
//!   `0x08` = 2-byte signed LE, `0x09` = 4-byte signed LE, `0x0A` = 8-byte signed LE)
//! - Strings are length-prefixed UTF-8
//! - Dates/times are encoded as integer serials
//!
//! Each decode function returns `(FieldValue, bytes_consumed)`.

use crate::field::FieldType;

/// Decoded field value from an E2 record.
///
/// Mirrors the E1 FieldValue but is specific to E2 decoding.
/// We re-use the same enum from E1 for compatibility.
pub use crate::e1::record::FieldValue;

/// Type-specific null byte codes (0x40 + type_code).
/// When a field value equals one of these, it's null.
const NULL_VSTRING: u8 = 0x41;
const NULL_VWSTRING: u8 = 0x41;
const NULL_BOOL: u8 = 0x43;
const NULL_INT16: u8 = 0x45;
const NULL_BYTE: u8 = 0x47;
const NULL_DOUBLE: u8 = 0x48;
const NULL_INT32: u8 = 0x49;
const NULL_INT64: u8 = 0x4A;
const NULL_FLOAT: u8 = 0x4B;
const NULL_DOUBLE_ALT: u8 = 0x4C; // Alternate Double null observed in corpus
const NULL_DATE: u8 = 0x4D;
const NULL_DATETIME: u8 = 0x4E;
const NULL_TIME: u8 = 0x4F;

// -- UNVERIFIED null bytes --
// The following null bytes are predicted from the 0x40+type_code pattern
// but have NEVER been observed in any corpus file. They may be wrong.
const NULL_FIXED_DECIMAL: u8 = 0x4C; // UNVERIFIED - type code 12, conflicts with NULL_DOUBLE_ALT
const NULL_STRING: u8 = 0x41; // UNVERIFIED - assumed same as V_String
const NULL_WSTRING: u8 = 0x41; // UNVERIFIED - assumed same as V_WString
const NULL_BLOB: u8 = 0x41; // Confirmed - same as V_String/V_WString
#[allow(dead_code)] // Documented for reference; SpatialObj has its own decoder
const NULL_SPATIAL: u8 = 0x43; // Predicted - type code 3 → 0x40+3=0x43

/// Returns `true` if the given field type has been verified against real E2
/// corpus data. Types that return `false` have speculative decoders that may
/// produce incorrect results.
pub fn is_e2_verified_type(ft: FieldType) -> bool {
    matches!(
        ft,
        FieldType::Bool
            | FieldType::Byte
            | FieldType::Int16
            | FieldType::Int32
            | FieldType::Int64
            | FieldType::Float
            | FieldType::Double
            | FieldType::Date
            | FieldType::DateTime
            | FieldType::FixedDecimal
            | FieldType::String
            | FieldType::VString
            | FieldType::VWString
            | FieldType::Blob
            | FieldType::SpatialObj
    )
}

/// OLE/Excel date epoch: 1899-12-30 as days before Unix epoch.
/// day_serial 1 = 1899-12-31, day_serial 2 = 1900-01-01, etc.
const OLE_EPOCH_OFFSET: i64 = 25569; // days from 1899-12-30 to 1970-01-01

/// Decode a single field from the E2 record data at the given offset.
///
/// Returns `Ok((value, bytes_consumed))` or an error if the data is malformed.
///
/// `is_first_date_field`, `has_date_flag`, and `_integer_base` are retained
/// for API compatibility; E2 integer prefixes directly encode payload width
/// and records do not require a separate date flag probe.
pub fn decode_field(
    data: &[u8],
    offset: usize,
    field_type: FieldType,
    is_first_date_field: bool,
    has_date_flag: bool,
    _integer_base: u8,
) -> Result<(FieldValue, usize), DecodeError> {
    if offset >= data.len() {
        return Err(DecodeError::UnexpectedEof);
    }

    let mut pos = offset;
    if is_first_date_field && has_date_flag {
        if data[pos] != 0x00 {
            return Err(DecodeError::InvalidDateFlag(data[pos]));
        }
        pos += 1;
        if pos >= data.len() {
            return Err(DecodeError::UnexpectedEof);
        }
    }

    decode_field_at(data, pos, field_type, TemporalOutput::Text)
        .map(|(val, consumed)| (val, (pos - offset) + consumed))
}

/// Keep the public field API textual. DataFrame construction uses the
/// physical Polars units directly, without a date/time string round trip.
#[derive(Clone, Copy)]
pub(super) enum TemporalOutput {
    Text,
    Physical,
}

/// Decode a single field from E2 record data starting at `offset`.
///
/// Returns `Ok((value, bytes_consumed))`.
pub(super) fn decode_field_at(
    data: &[u8],
    offset: usize,
    field_type: FieldType,
    temporal: TemporalOutput,
) -> Result<(FieldValue, usize), DecodeError> {
    if offset >= data.len() {
        return Err(DecodeError::UnexpectedEof);
    }

    let pos = offset;

    match field_type {
        FieldType::Bool => decode_bool(data, pos),
        FieldType::Byte => decode_compact_int(data, pos, NULL_BYTE, IntTarget::Byte),
        FieldType::Int16 => decode_compact_int(data, pos, NULL_INT16, IntTarget::Int16),
        FieldType::Int32 => decode_compact_int(data, pos, NULL_INT32, IntTarget::Int32),
        FieldType::Int64 => decode_compact_int(data, pos, NULL_INT64, IntTarget::Int64),
        FieldType::Float => decode_float(data, pos),
        FieldType::Double => decode_double(data, pos),
        FieldType::VString | FieldType::VWString => {
            let null_byte = if field_type == FieldType::VString {
                NULL_VSTRING
            } else {
                NULL_VWSTRING
            };
            decode_string(data, pos, null_byte)
        }
        FieldType::Date | FieldType::DateTime | FieldType::Time => {
            decode_temporal(data, pos, field_type, temporal)
        }

        // FixedDecimal is packed BCD with an embedded sign and scale.
        FieldType::FixedDecimal => decode_fixed_decimal(data, pos),

        // UNVERIFIED: Fixed-width String/WString - E2 may not even
        // support these types. Guessing they use the same variable-
        // length UTF-8 encoding as V_String since E2 is all-UTF-8.
        FieldType::String => decode_string(data, pos, NULL_STRING),
        FieldType::WString => decode_string(data, pos, NULL_WSTRING),

        // Blob - inline data via 0x80|len or 0x02+u16 length prefixes,
        // and 0x12 blob references for large values. Returns raw bytes.
        FieldType::Blob => decode_blob(data, pos),

        // SpatialObj - inline data via 0x80|len or 0x03+u16 length
        // prefixes, and 0x13 blob references for large values.
        // Binary format is ESRI Shapefile geometry records.
        FieldType::SpatialObj => decode_spatial(data, pos),
    }
    .map(|(val, end)| {
        let consumed = end - offset;
        (val, consumed)
    })
}

/// Errors during E2 field decoding.
#[derive(Debug)]
pub enum DecodeError {
    UnexpectedEof,
    InvalidDateFlag(u8),
    UnsupportedType(FieldType),
    InvalidPrefix(u8, FieldType),
    InvalidTemporalValue(FieldType, &'static str),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::UnexpectedEof => write!(f, "unexpected end of record data"),
            DecodeError::InvalidDateFlag(b) => {
                write!(f, "expected date flag 0x00, got 0x{b:02X}")
            }
            DecodeError::UnsupportedType(t) => {
                write!(f, "E2 decoding not implemented for type {t}")
            }
            DecodeError::InvalidTemporalValue(t, reason) => {
                write!(f, "invalid E2 {t}: {reason}")
            }
            DecodeError::InvalidPrefix(p, t) => {
                write!(f, "invalid E2 prefix 0x{p:02X} for type {t}")
            }
        }
    }
}

/// Target integer type for compact int decoding.
#[derive(Clone, Copy)]
enum IntTarget {
    Byte,
    Int16,
    Int32,
    Int64,
}

impl IntTarget {
    fn byte_width(self) -> usize {
        match self {
            Self::Byte => 1,
            Self::Int16 => 2,
            Self::Int32 => 4,
            Self::Int64 => 8,
        }
    }

    fn field_type(self) -> FieldType {
        match self {
            Self::Byte => FieldType::Byte,
            Self::Int16 => FieldType::Int16,
            Self::Int32 => FieldType::Int32,
            Self::Int64 => FieldType::Int64,
        }
    }
}

// -- Bool --

fn decode_bool(data: &[u8], pos: usize) -> Result<(FieldValue, usize), DecodeError> {
    let b = data[pos];
    match b {
        0x14 => Ok((FieldValue::Bool(Some(false)), pos + 1)),
        0x15 => Ok((FieldValue::Bool(Some(true)), pos + 1)),
        NULL_BOOL => Ok((FieldValue::Bool(None), pos + 1)),
        _ => Err(DecodeError::InvalidPrefix(b, FieldType::Bool)),
    }
}

// -- Compact Integer --
//
// Prefix bytes encode payload width and signedness directly:
//   0x06 -> 0 (0 payload bytes)
//   0x07 -> 1 byte, unsigned (0..=255)
//   0x08 -> 2 bytes, signed little-endian (sign-extended)
//   0x09 -> 4 bytes, signed little-endian (sign-extended)
//   0x0A -> 8 bytes, signed little-endian

fn decode_compact_int(
    data: &[u8],
    pos: usize,
    null_byte: u8,
    target: IntTarget,
) -> Result<(FieldValue, usize), DecodeError> {
    let prefix = data[pos];

    // Type-specific null byte
    if prefix == null_byte {
        return Ok((int_null(target), pos + 1));
    }

    let n_bytes = match prefix {
        0x06 => 0,
        0x07 => 1,
        0x08 => 2,
        0x09 => 4,
        0x0A => 8,
        _ => return Err(DecodeError::InvalidPrefix(prefix, target.field_type())),
    };

    // Reject prefixes wider than the destination integer type so malformed
    // records cannot consume bytes belonging to the next field.
    if n_bytes > target.byte_width() {
        return Err(DecodeError::InvalidPrefix(prefix, target.field_type()));
    }

    // Zero (0x06, 0 payload bytes)
    if n_bytes == 0 {
        return Ok((int_zero(target), pos + 1));
    }

    let end = pos + 1 + n_bytes;
    if end > data.len() {
        return Err(DecodeError::UnexpectedEof);
    }

    let val_bytes = &data[pos + 1..end];
    let v: i64 = match n_bytes {
        1 => val_bytes[0] as i64,
        2 => i16::from_le_bytes([val_bytes[0], val_bytes[1]]) as i64,
        4 => i32::from_le_bytes([val_bytes[0], val_bytes[1], val_bytes[2], val_bytes[3]]) as i64,
        8 => i64::from_le_bytes([
            val_bytes[0],
            val_bytes[1],
            val_bytes[2],
            val_bytes[3],
            val_bytes[4],
            val_bytes[5],
            val_bytes[6],
            val_bytes[7],
        ]),
        _ => unreachable!(),
    };

    let field_val = match target {
        IntTarget::Byte => {
            let b =
                u8::try_from(v).map_err(|_| DecodeError::InvalidPrefix(prefix, FieldType::Byte))?;
            FieldValue::Byte(Some(b))
        }
        IntTarget::Int16 => {
            let i = i16::try_from(v)
                .map_err(|_| DecodeError::InvalidPrefix(prefix, FieldType::Int16))?;
            FieldValue::Int16(Some(i))
        }
        IntTarget::Int32 => {
            let i = i32::try_from(v)
                .map_err(|_| DecodeError::InvalidPrefix(prefix, FieldType::Int32))?;
            FieldValue::Int32(Some(i))
        }
        IntTarget::Int64 => FieldValue::Int64(Some(v)),
    };

    Ok((field_val, end))
}

fn int_null(target: IntTarget) -> FieldValue {
    match target {
        IntTarget::Byte => FieldValue::Byte(None),
        IntTarget::Int16 => FieldValue::Int16(None),
        IntTarget::Int32 => FieldValue::Int32(None),
        IntTarget::Int64 => FieldValue::Int64(None),
    }
}

fn int_zero(target: IntTarget) -> FieldValue {
    match target {
        IntTarget::Byte => FieldValue::Byte(Some(0)),
        IntTarget::Int16 => FieldValue::Int16(Some(0)),
        IntTarget::Int32 => FieldValue::Int32(Some(0)),
        IntTarget::Int64 => FieldValue::Int64(Some(0)),
    }
}

// -- Float --

fn decode_float(data: &[u8], pos: usize) -> Result<(FieldValue, usize), DecodeError> {
    let prefix = data[pos];

    match prefix {
        NULL_FLOAT => Ok((FieldValue::Float(None), pos + 1)),
        0x06 => Ok((FieldValue::Float(Some(0.0)), pos + 1)),
        0x0B => {
            let end = pos + 5;
            if end > data.len() {
                return Err(DecodeError::UnexpectedEof);
            }
            let v =
                f32::from_le_bytes([data[pos + 1], data[pos + 2], data[pos + 3], data[pos + 4]]);
            Ok((FieldValue::Float(Some(v)), end))
        }
        _ => Err(DecodeError::InvalidPrefix(prefix, FieldType::Float)),
    }
}

// -- Double --

fn decode_double(data: &[u8], pos: usize) -> Result<(FieldValue, usize), DecodeError> {
    let prefix = data[pos];

    // Type-specific null bytes
    if prefix == NULL_DOUBLE || prefix == NULL_DOUBLE_ALT {
        return Ok((FieldValue::Double(None), pos + 1));
    }

    // Other below-base prefixes are malformed, not alternative nulls.
    if prefix < 0x06 {
        return Err(DecodeError::InvalidPrefix(prefix, FieldType::Double));
    }

    // Zero prefix (0x06) - special case: value is 0.0, no data bytes
    if prefix == 0x06 {
        return Ok((FieldValue::Double(Some(0.0)), pos + 1));
    }

    // Data bytes: n = prefix - 4 (prefixes 0x07..0x0C → 3..8 bytes)
    let n_bytes = (prefix - 0x04) as usize;
    if !(3..=8).contains(&n_bytes) {
        return Err(DecodeError::InvalidPrefix(prefix, FieldType::Double));
    }
    let end = pos + 1 + n_bytes;
    if end > data.len() {
        return Err(DecodeError::UnexpectedEof);
    }

    let mut buf = [0u8; 8];
    buf[..n_bytes].copy_from_slice(&data[pos + 1..pos + 1 + n_bytes]);
    let v = f64::from_le_bytes(buf);
    Ok((FieldValue::Double(Some(v)), end))
}

// -- String (V_String / V_WString) --

fn decode_string(
    data: &[u8],
    pos: usize,
    null_byte: u8,
) -> Result<(FieldValue, usize), DecodeError> {
    let prefix = data[pos];

    // Null: below-base (0x00)
    if prefix == 0x00 {
        return Ok((FieldValue::String(None), pos + 1));
    }

    // Type-specific null
    if prefix == null_byte {
        return Ok((FieldValue::String(None), pos + 1));
    }

    // Short string: prefix = 0x80 | len (len = 1..127)
    if prefix & 0x80 != 0 {
        let len = (prefix & 0x7F) as usize;
        let end = pos + 1 + len;
        if end > data.len() {
            return Err(DecodeError::UnexpectedEof);
        }
        let s = String::from_utf8_lossy(&data[pos + 1..end]).into_owned();
        return Ok((FieldValue::String(Some(s)), end));
    }

    // Long string: prefix = 0x01, followed by u16 LE length
    if prefix == 0x01 {
        if pos + 3 > data.len() {
            return Err(DecodeError::UnexpectedEof);
        }
        let len = u16::from_le_bytes(data[pos + 1..pos + 3].try_into().unwrap()) as usize;
        let end = pos + 3 + len;
        if end > data.len() {
            return Err(DecodeError::UnexpectedEof);
        }
        let s = String::from_utf8_lossy(&data[pos + 3..end]).into_owned();
        return Ok((FieldValue::String(Some(s)), end));
    }

    // Blob reference: prefix = 0x11 + 8 bytes
    // The 8 bytes encode a reference to data in a type 0x01 block.
    // We consume the bytes here but return a sentinel that the reader
    // can resolve against blob_data. The 8 bytes appear to be:
    //   u32 LE offset into decompressed blob data
    //   u32 LE length of the referenced slice
    // This is PARTIALLY VERIFIED (only 1 corpus file uses blobs).
    if prefix == 0x11 {
        let end = pos + 1 + 8;
        if end > data.len() {
            return Err(DecodeError::UnexpectedEof);
        }
        let blob_offset = u32::from_le_bytes(data[pos + 1..pos + 5].try_into().unwrap()) as usize;
        let blob_len = u32::from_le_bytes(data[pos + 5..pos + 9].try_into().unwrap()) as usize;
        return Ok((FieldValue::BlobRef(blob_offset, blob_len), end));
    }

    Err(DecodeError::InvalidPrefix(prefix, FieldType::VString))
}

// -- FixedDecimal --
//
// Packed BCD: [0x04 marker] [prefix] [sign|scale] [BCD data]. The prefix
// gives both the significant-digit count and the packed-data byte count.

fn decode_fixed_decimal(data: &[u8], pos: usize) -> Result<(FieldValue, usize), DecodeError> {
    let prefix = data[pos];

    if prefix == 0x00 || prefix == NULL_FIXED_DECIMAL {
        return Ok((FieldValue::Decimal(None), pos + 1));
    }

    if prefix != 0x04 || pos + 3 > data.len() {
        return Err(DecodeError::InvalidPrefix(prefix, FieldType::FixedDecimal));
    }

    let digit_prefix = data[pos + 1] as usize;
    let sign_scale = data[pos + 2];
    let data_bytes = digit_prefix / 2 + 1;
    let end = pos + 3 + data_bytes;
    if end > data.len() {
        return Err(DecodeError::UnexpectedEof);
    }

    let mut digits = String::with_capacity(digit_prefix + 1);
    for i in 0..=digit_prefix {
        let byte = data[pos + 3 + i / 2];
        let nibble = if i % 2 == 0 { byte >> 4 } else { byte & 0x0F };
        if nibble > 9 {
            return Err(DecodeError::InvalidPrefix(nibble, FieldType::FixedDecimal));
        }
        digits.push(char::from(b'0' + nibble));
    }

    let significant = digits.trim_start_matches('0');
    let mut decimal = if significant.is_empty() {
        "0".to_owned()
    } else {
        significant.to_owned()
    };
    let scale = (sign_scale & 0x7F) as usize;
    if scale > 0 {
        if decimal.len() <= scale {
            decimal = format!("{:0>width$}", decimal, width = scale + 1);
        }
        decimal.insert(decimal.len() - scale, '.');
    }
    if sign_scale & 0x80 != 0 && decimal != "0" {
        decimal.insert(0, '-');
    }

    Ok((FieldValue::Decimal(Some(decimal)), end))
}

// -- Blob --
//
// Blob fields use type-class 2: inline via 0x80|len or 0x02+u16,
// blob references via 0x12+u64 (absolute file offset to type 0x01 block).

fn decode_blob(data: &[u8], pos: usize) -> Result<(FieldValue, usize), DecodeError> {
    let prefix = data[pos];

    // Null
    if prefix == 0x00 || prefix == NULL_BLOB {
        return Ok((FieldValue::Blob(None), pos + 1));
    }

    // Short inline: prefix = 0x80 | len
    if prefix & 0x80 != 0 {
        let len = (prefix & 0x7F) as usize;
        let end = pos + 1 + len;
        if end > data.len() {
            return Err(DecodeError::UnexpectedEof);
        }
        return Ok((FieldValue::Blob(Some(data[pos + 1..end].to_vec())), end));
    }

    // Long inline string (type class 1): prefix = 0x01 + u16 LE len
    // (kept for backward compat with existing corpus / V_String-like paths)
    if prefix == 0x01 {
        if pos + 3 > data.len() {
            return Err(DecodeError::UnexpectedEof);
        }
        let len = u16::from_le_bytes(data[pos + 1..pos + 3].try_into().unwrap()) as usize;
        let end = pos + 3 + len;
        if end > data.len() {
            return Err(DecodeError::UnexpectedEof);
        }
        return Ok((FieldValue::Blob(Some(data[pos + 3..end].to_vec())), end));
    }

    // Long inline blob (type class 2): prefix = 0x02 + u16 LE len
    if prefix == 0x02 {
        if pos + 3 > data.len() {
            return Err(DecodeError::UnexpectedEof);
        }
        let len = u16::from_le_bytes(data[pos + 1..pos + 3].try_into().unwrap()) as usize;
        let end = pos + 3 + len;
        if end > data.len() {
            return Err(DecodeError::UnexpectedEof);
        }
        return Ok((FieldValue::Blob(Some(data[pos + 3..end].to_vec())), end));
    }

    // Blob reference (type class 1 - V_String style): prefix = 0x11 + 8 bytes
    // u32 offset + u32 length into concatenated blob_data
    if prefix == 0x11 {
        let end = pos + 1 + 8;
        if end > data.len() {
            return Err(DecodeError::UnexpectedEof);
        }
        let blob_offset = u32::from_le_bytes(data[pos + 1..pos + 5].try_into().unwrap()) as usize;
        let blob_len = u32::from_le_bytes(data[pos + 5..pos + 9].try_into().unwrap()) as usize;
        return Ok((FieldValue::BlobRef(blob_offset, blob_len), end));
    }

    // Blob reference (type class 2 - file offset): prefix = 0x12 + u64 LE
    // u64 absolute file offset to start of type 0x01 block
    if prefix == 0x12 {
        let end = pos + 1 + 8;
        if end > data.len() {
            return Err(DecodeError::UnexpectedEof);
        }
        let file_offset = u64::from_le_bytes(data[pos + 1..pos + 9].try_into().unwrap()) as usize;
        // Use BlobRef with a sentinel length of usize::MAX to signal
        // "file-offset reference" vs "offset+length reference"
        return Ok((FieldValue::BlobRef(file_offset, usize::MAX), end));
    }

    Err(DecodeError::InvalidPrefix(prefix, FieldType::Blob))
}

// -- SpatialObj --
//
// SpatialObj fields use type-class 3: inline via 0x80|len or 0x03+u16,
// blob references via 0x13+u64 (absolute file offset to type 0x01 block).
// Binary data is ESRI Shapefile geometry records.

fn decode_spatial(data: &[u8], pos: usize) -> Result<(FieldValue, usize), DecodeError> {
    let prefix = data[pos];

    // Null
    if prefix == 0x00 || prefix == NULL_SPATIAL {
        return Ok((FieldValue::Blob(None), pos + 1));
    }

    // Short inline: prefix = 0x80 | len
    if prefix & 0x80 != 0 {
        let len = (prefix & 0x7F) as usize;
        let end = pos + 1 + len;
        if end > data.len() {
            return Err(DecodeError::UnexpectedEof);
        }
        return Ok((FieldValue::Blob(Some(data[pos + 1..end].to_vec())), end));
    }

    // Long inline spatial (type class 3): prefix = 0x03 + u16 LE len
    if prefix == 0x03 {
        if pos + 3 > data.len() {
            return Err(DecodeError::UnexpectedEof);
        }
        let len = u16::from_le_bytes(data[pos + 1..pos + 3].try_into().unwrap()) as usize;
        let end = pos + 3 + len;
        if end > data.len() {
            return Err(DecodeError::UnexpectedEof);
        }
        return Ok((FieldValue::Blob(Some(data[pos + 3..end].to_vec())), end));
    }

    // Blob reference (type class 3 - file offset): prefix = 0x13 + u64 LE
    if prefix == 0x13 {
        let end = pos + 1 + 8;
        if end > data.len() {
            return Err(DecodeError::UnexpectedEof);
        }
        let file_offset = u64::from_le_bytes(data[pos + 1..pos + 9].try_into().unwrap()) as usize;
        return Ok((FieldValue::BlobRef(file_offset, usize::MAX), end));
    }

    Err(DecodeError::InvalidPrefix(prefix, FieldType::SpatialObj))
}

// The OLE epoch is 1899-12-30. Keep dates representable by Python's
// datetime.date and check before narrowing the wire value to Unix days.
const LAST_DAY_SERIAL: i64 = 2_958_465; // 9999-12-31
const CENTISECONDS_PER_DAY: i64 = 8_640_000;

fn decode_temporal(
    data: &[u8],
    pos: usize,
    kind: FieldType,
    output: TemporalOutput,
) -> Result<(FieldValue, usize), DecodeError> {
    let (base, max_width, null) = match kind {
        FieldType::Date => (0x0A, 4, NULL_DATE),
        FieldType::DateTime => (0x08, 6, NULL_DATETIME),
        FieldType::Time => (0x0C, 4, NULL_TIME),
        _ => unreachable!(),
    };
    let prefix = data[pos];
    let is_null = prefix == null;
    let width = if is_null {
        0
    } else {
        prefix
            .checked_sub(base)
            .filter(|&n| n <= max_width)
            .ok_or(DecodeError::InvalidPrefix(prefix, kind))? as usize
    };
    let end = pos + 1 + width;
    let mut bytes = [0u8; 8];
    bytes[..width].copy_from_slice(data.get(pos + 1..end).ok_or(DecodeError::UnexpectedEof)?);
    let raw = i64::from_le_bytes(bytes);
    let (serial, cs) = match kind {
        FieldType::Date => (raw, 0),
        FieldType::DateTime => (raw >> 24, raw & 0xff_ffff),
        FieldType::Time => (0, raw),
        _ => unreachable!(),
    };
    if serial > LAST_DAY_SERIAL {
        return Err(DecodeError::InvalidTemporalValue(
            kind,
            "date after 9999-12-31",
        ));
    }
    if cs >= CENTISECONDS_PER_DAY {
        return Err(DecodeError::InvalidTemporalValue(
            kind,
            "time of day is 24 hours or more",
        ));
    }

    // The checked bounds above keep even the largest timestamp within i64.
    let days = serial - OLE_EPOCH_OFFSET;
    let present = !is_null;
    let value = match (kind, output) {
        (FieldType::Date, TemporalOutput::Physical) => {
            FieldValue::Int32(present.then_some(days as i32))
        }
        (FieldType::DateTime, TemporalOutput::Physical) => {
            FieldValue::Int64(present.then_some((days * CENTISECONDS_PER_DAY + cs) * 10_000))
        }
        (FieldType::Time, TemporalOutput::Physical) => {
            FieldValue::Int64(present.then_some(cs * 10_000_000))
        }
        (FieldType::Date, TemporalOutput::Text) => {
            FieldValue::Date(present.then(|| day_serial_to_date_str(serial)))
        }
        (FieldType::DateTime, TemporalOutput::Text) => FieldValue::DateTime(present.then(|| {
            format!(
                "{} {}",
                day_serial_to_date_str(serial),
                centiseconds_to_time_str(cs)
            )
        })),
        (FieldType::Time, TemporalOutput::Text) => {
            FieldValue::Time(present.then(|| centiseconds_to_time_str(cs)))
        }
        _ => unreachable!(),
    };
    Ok((value, end))
}

fn day_serial_to_date_str(day_serial: i64) -> String {
    let (y, m, d) = days_to_civil((day_serial - OLE_EPOCH_OFFSET) as i32);
    format!("{y:04}-{m:02}-{d:02}")
}

fn centiseconds_to_time_str(cs: i64) -> String {
    let secs = cs / 100;
    let time = format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
    if cs % 100 == 0 {
        time
    } else {
        format!("{time}.{:02}", cs % 100)
    }
}

/// Convert Unix days to (year,month,day) using Hinnant's algorithm.
fn days_to_civil(days: i32) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i32 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_bool_values() {
        assert_eq!(
            decode_bool(&[0x14], 0).unwrap(),
            (FieldValue::Bool(Some(false)), 1)
        );
        assert_eq!(
            decode_bool(&[0x15], 0).unwrap(),
            (FieldValue::Bool(Some(true)), 1)
        );
        assert_eq!(
            decode_bool(&[NULL_BOOL], 0).unwrap(),
            (FieldValue::Bool(None), 1)
        );
    }

    #[test]
    fn decode_int32_zero() {
        // prefix 0x06 = zero, 0 value bytes
        assert_eq!(
            decode_compact_int(&[0x06], 0, NULL_INT32, IntTarget::Int32).unwrap(),
            (FieldValue::Int32(Some(0)), 1)
        );
    }

    #[test]
    fn decode_int_one_byte_unsigned() {
        // prefix 0x07 = 1 byte unsigned (0..=255) across all integer types
        assert_eq!(
            decode_compact_int(&[0x07, 42], 0, NULL_INT32, IntTarget::Int32).unwrap(),
            (FieldValue::Int32(Some(42)), 2)
        );
        assert_eq!(
            decode_compact_int(&[0x07, 200], 0, NULL_BYTE, IntTarget::Byte).unwrap(),
            (FieldValue::Byte(Some(200)), 2)
        );
        assert_eq!(
            decode_compact_int(&[0x07, 255], 0, NULL_INT16, IntTarget::Int16).unwrap(),
            (FieldValue::Int16(Some(255)), 2)
        );
        assert_eq!(
            decode_compact_int(&[0x07, 200], 0, NULL_INT32, IntTarget::Int32).unwrap(),
            (FieldValue::Int32(Some(200)), 2)
        );
        assert_eq!(
            decode_compact_int(&[0x07, 255], 0, NULL_INT64, IntTarget::Int64).unwrap(),
            (FieldValue::Int64(Some(255)), 2)
        );
    }

    #[test]
    fn decode_int_two_bytes_signed() {
        // prefix 0x08 = 2 bytes signed LE, sign-extended
        assert_eq!(
            decode_compact_int(&[0x08, 0x0F, 0x27], 0, NULL_INT32, IntTarget::Int32).unwrap(),
            (FieldValue::Int32(Some(9999)), 3)
        );
        assert_eq!(
            decode_compact_int(&[0x08, 0xCA, 0xFF], 0, NULL_INT16, IntTarget::Int16).unwrap(),
            (FieldValue::Int16(Some(-54)), 3)
        );
        assert_eq!(
            decode_compact_int(&[0x08, 0xCA, 0xFF], 0, NULL_INT32, IntTarget::Int32).unwrap(),
            (FieldValue::Int32(Some(-54)), 3)
        );
        assert_eq!(
            decode_compact_int(&[0x08, 0xCA, 0xFF], 0, NULL_INT64, IntTarget::Int64).unwrap(),
            (FieldValue::Int64(Some(-54)), 3)
        );
        assert_eq!(
            decode_compact_int(&[0x08, 0x00, 0x80], 0, NULL_INT64, IntTarget::Int64).unwrap(),
            (FieldValue::Int64(Some(-32768)), 3)
        );
    }

    #[test]
    fn decode_int_four_and_eight_bytes_signed() {
        // prefix 0x09 = 4 bytes signed LE (e.g. 56,348 = 0x0000DC1C; -50,000 = 0xFFFF3CB0)
        assert_eq!(
            decode_compact_int(
                &[0x09, 0x1C, 0xDC, 0x00, 0x00],
                0,
                NULL_INT32,
                IntTarget::Int32,
            )
            .unwrap(),
            (FieldValue::Int32(Some(56_348)), 5)
        );
        assert_eq!(
            decode_compact_int(
                &[0x09, 0x1C, 0xDC, 0x00, 0x00],
                0,
                NULL_INT64,
                IntTarget::Int64,
            )
            .unwrap(),
            (FieldValue::Int64(Some(56_348)), 5)
        );
        let neg4 = (-50_000i32).to_le_bytes();
        let data4 = [0x09, neg4[0], neg4[1], neg4[2], neg4[3]];
        assert_eq!(
            decode_compact_int(&data4, 0, NULL_INT32, IntTarget::Int32).unwrap(),
            (FieldValue::Int32(Some(-50_000)), 5)
        );
        assert_eq!(
            decode_compact_int(&data4, 0, NULL_INT64, IntTarget::Int64).unwrap(),
            (FieldValue::Int64(Some(-50_000)), 5)
        );

        // prefix 0x0A = 8 bytes signed LE (Int64 only)
        let neg8 = (-10_000_000_000i64).to_le_bytes();
        let mut data8 = vec![0x0A];
        data8.extend_from_slice(&neg8);
        assert_eq!(
            decode_compact_int(&data8, 0, NULL_INT64, IntTarget::Int64).unwrap(),
            (FieldValue::Int64(Some(-10_000_000_000)), 9)
        );
    }

    #[test]
    fn decode_int32_rejects_non_null_prefix_below_zero_tag() {
        assert!(matches!(
            decode_compact_int(&[0x05], 0, NULL_INT32, IntTarget::Int32),
            Err(DecodeError::InvalidPrefix(0x05, FieldType::Int32))
        ));
        assert!(matches!(
            decode_compact_int(&[0x00], 0, NULL_INT32, IntTarget::Int32),
            Err(DecodeError::InvalidPrefix(0x00, FieldType::Int32))
        ));
    }

    #[test]
    fn decode_int32_null_type_specific() {
        assert_eq!(
            decode_compact_int(&[NULL_INT32], 0, NULL_INT32, IntTarget::Int32).unwrap(),
            (FieldValue::Int32(None), 1)
        );
    }

    #[test]
    fn decode_int_rejects_payload_wider_than_type() {
        assert!(matches!(
            decode_compact_int(&[0x08, 1, 0], 0, NULL_BYTE, IntTarget::Byte),
            Err(DecodeError::InvalidPrefix(0x08, FieldType::Byte))
        ));
        assert!(matches!(
            decode_compact_int(&[0x09, 1, 0, 0, 0], 0, NULL_INT16, IntTarget::Int16),
            Err(DecodeError::InvalidPrefix(0x09, FieldType::Int16))
        ));
        assert!(matches!(
            decode_compact_int(
                &[0x0A, 1, 0, 0, 0, 0, 0, 0, 0],
                0,
                NULL_INT32,
                IntTarget::Int32,
            ),
            Err(DecodeError::InvalidPrefix(0x0A, FieldType::Int32))
        ));
        assert!(matches!(
            decode_compact_int(&[0x0B, 1, 2, 3, 4], 0, NULL_INT64, IntTarget::Int64),
            Err(DecodeError::InvalidPrefix(0x0B, FieldType::Int64))
        ));
    }

    #[test]
    fn scalar_decoders_reject_non_null_prefixes_below_their_base() {
        assert!(matches!(
            decode_float(&[0x05], 0),
            Err(DecodeError::InvalidPrefix(0x05, FieldType::Float))
        ));
        assert!(matches!(
            decode_float(&[0x07], 0),
            Err(DecodeError::InvalidPrefix(0x07, FieldType::Float))
        ));
        assert!(matches!(
            decode_double(&[0x05], 0),
            Err(DecodeError::InvalidPrefix(0x05, FieldType::Double))
        ));
        assert!(matches!(
            decode_field(&[0x09], 0, FieldType::Date, false, false, 0),
            Err(DecodeError::InvalidPrefix(0x09, FieldType::Date))
        ));
        assert!(matches!(
            decode_field(&[0x07], 0, FieldType::DateTime, false, false, 0),
            Err(DecodeError::InvalidPrefix(0x07, FieldType::DateTime))
        ));
        assert!(matches!(
            decode_field(&[0x0B], 0, FieldType::Time, false, false, 0),
            Err(DecodeError::InvalidPrefix(0x0B, FieldType::Time))
        ));
    }

    #[test]
    fn decode_float_zero() {
        assert_eq!(
            decode_float(&[0x06], 0).unwrap(),
            (FieldValue::Float(Some(0.0)), 1)
        );
    }

    #[test]
    fn scalar_decoders_reject_payloads_wider_than_their_wire_type() {
        assert!(matches!(
            decode_float(&[0x0C], 0),
            Err(DecodeError::InvalidPrefix(0x0C, FieldType::Float))
        ));
        assert!(matches!(
            decode_double(&[0x0D], 0),
            Err(DecodeError::InvalidPrefix(0x0D, FieldType::Double))
        ));
        assert!(matches!(
            decode_field(&[0x0F], 0, FieldType::Date, false, false, 0),
            Err(DecodeError::InvalidPrefix(0x0F, FieldType::Date))
        ));
        assert!(matches!(
            decode_field(&[0x0F], 0, FieldType::DateTime, false, false, 0),
            Err(DecodeError::InvalidPrefix(0x0F, FieldType::DateTime))
        ));
        assert!(matches!(
            decode_field(&[0x11], 0, FieldType::Time, false, false, 0),
            Err(DecodeError::InvalidPrefix(0x11, FieldType::Time))
        ));
    }

    #[test]
    fn decode_double_zero() {
        assert_eq!(
            decode_double(&[0x06], 0).unwrap(),
            (FieldValue::Double(Some(0.0)), 1)
        );
    }

    #[test]
    fn decode_double_full() {
        // prefix 0x0C = 8 bytes, value = 1.0
        let mut data = vec![0x0C];
        data.extend_from_slice(&1.0f64.to_le_bytes());
        let (val, end) = decode_double(&data, 0).unwrap();
        assert_eq!(val, FieldValue::Double(Some(1.0)));
        assert_eq!(end, 9);
    }

    #[test]
    fn decode_double_null() {
        assert_eq!(
            decode_double(&[NULL_DOUBLE], 0).unwrap(),
            (FieldValue::Double(None), 1)
        );
        assert_eq!(
            decode_double(&[NULL_DOUBLE_ALT], 0).unwrap(),
            (FieldValue::Double(None), 1)
        );
    }

    #[test]
    fn decode_string_short() {
        // 0x83 = 0x80 | 3, followed by "AND"
        let data = [0x83, b'A', b'N', b'D'];
        let (val, end) = decode_string(&data, 0, NULL_VSTRING).unwrap();
        assert_eq!(val, FieldValue::String(Some("AND".to_string())));
        assert_eq!(end, 4);
    }

    #[test]
    fn decode_string_null() {
        assert_eq!(
            decode_string(&[0x00], 0, NULL_VSTRING).unwrap(),
            (FieldValue::String(None), 1)
        );
        assert_eq!(
            decode_string(&[NULL_VSTRING], 0, NULL_VSTRING).unwrap(),
            (FieldValue::String(None), 1)
        );
    }

    #[test]
    fn decode_string_long() {
        // 0x01 + u16 LE len + data
        let text = "A".repeat(200);
        let mut data = vec![0x01];
        data.extend_from_slice(&200u16.to_le_bytes());
        data.extend_from_slice(text.as_bytes());
        let (val, end) = decode_string(&data, 0, NULL_VSTRING).unwrap();
        assert_eq!(val, FieldValue::String(Some(text)));
        assert_eq!(end, 3 + 200);
    }

    #[test]
    fn decode_fixed_decimal_packed_bcd() {
        let (value, consumed) =
            decode_fixed_decimal(&[0x04, 0x09, 0x06, 0x24, 0x25, 0, 0, 0], 0).unwrap();
        assert_eq!(value, FieldValue::Decimal(Some("2425.000000".to_owned())));
        assert_eq!(consumed, 8);

        let (value, consumed) = decode_fixed_decimal(&[0x04, 0x01, 0x80, 0x24], 0).unwrap();
        assert_eq!(value, FieldValue::Decimal(Some("-24".to_owned())));
        assert_eq!(consumed, 4);
    }

    #[test]
    fn decode_date_serial() {
        // 2016-09-05 = day serial 42618 = 0xA67A
        // prefix 0x0D = 3 bytes, LE bytes: 7A A6 00
        let data = [0x0D, 0x7A, 0xA6, 0x00];
        let (val, end) = decode_field(&data, 0, FieldType::Date, false, false, 0).unwrap();
        assert_eq!(val, FieldValue::Date(Some("2016-09-05".to_string())));
        assert_eq!(end, 4);
    }

    #[test]
    fn decode_datetime_example() {
        // 2022-12-17 21:52:09 → day serial 44912 = 0x00AF70
        // centisecond 7872900 = 0x782184
        // packed = 0x00AF70782184
        // LE bytes = 84 21 78 70 AF 00
        let data = [0x0E, 0x84, 0x21, 0x78, 0x70, 0xAF, 0x00];
        let (val, end) = decode_field(&data, 0, FieldType::DateTime, false, false, 0).unwrap();
        assert_eq!(
            val,
            FieldValue::DateTime(Some("2022-12-17 21:52:09".to_string()))
        );
        assert_eq!(end, 7);
    }

    #[test]
    fn decode_float_example() {
        // Full 4-byte float: prefix 0x0B = 4-byte f32 LE
        let data = [0x0B, 0xEC, 0xF1, 0x33, 0x44];
        let (val, end) = decode_float(&data, 0).unwrap();
        let expected = f32::from_le_bytes([0xEC, 0xF1, 0x33, 0x44]);
        match val {
            FieldValue::Float(Some(v)) => assert_eq!(v, expected),
            other => panic!("expected float, got {other:?}"),
        }
        assert_eq!(end, 5);
    }

    #[test]
    fn decode_float_null() {
        assert_eq!(
            decode_float(&[NULL_FLOAT], 0).unwrap(),
            (FieldValue::Float(None), 1)
        );
    }

    #[test]
    fn decode_float_rejects_old_stripped_prefixes_and_truncation() {
        for bad in [0x07u8, 0x08, 0x09, 0x0A, 0x0C] {
            assert!(matches!(
                decode_float(&[bad, 0, 0, 0, 0], 0),
                Err(DecodeError::InvalidPrefix(p, FieldType::Float)) if p == bad
            ));
        }
        assert!(matches!(
            decode_float(&[0x0B, 1, 2, 3], 0),
            Err(DecodeError::UnexpectedEof)
        ));
    }

    #[test]
    fn decode_int_boundaries_and_truncation() {
        // 0x06 zero across all integer targets
        assert_eq!(
            decode_compact_int(&[0x06], 0, NULL_BYTE, IntTarget::Byte).unwrap(),
            (FieldValue::Byte(Some(0)), 1)
        );
        assert_eq!(
            decode_compact_int(&[0x06], 0, NULL_INT16, IntTarget::Int16).unwrap(),
            (FieldValue::Int16(Some(0)), 1)
        );
        assert_eq!(
            decode_compact_int(&[0x06], 0, NULL_INT64, IntTarget::Int64).unwrap(),
            (FieldValue::Int64(Some(0)), 1)
        );

        // Minimum signed boundaries
        let mut min32 = vec![0x09];
        min32.extend_from_slice(&i32::MIN.to_le_bytes());
        assert_eq!(
            decode_compact_int(&min32, 0, NULL_INT32, IntTarget::Int32).unwrap(),
            (FieldValue::Int32(Some(i32::MIN)), 5)
        );
        assert_eq!(
            decode_compact_int(&min32, 0, NULL_INT64, IntTarget::Int64).unwrap(),
            (FieldValue::Int64(Some(i32::MIN as i64)), 5)
        );
        let mut min64 = vec![0x0A];
        min64.extend_from_slice(&i64::MIN.to_le_bytes());
        assert_eq!(
            decode_compact_int(&min64, 0, NULL_INT64, IntTarget::Int64).unwrap(),
            (FieldValue::Int64(Some(i64::MIN)), 9)
        );

        // Truncated payloads (including former 3-byte 0x09 and 4-byte 0x0A lengths)
        assert!(matches!(
            decode_compact_int(&[0x08, 0x01], 0, NULL_INT16, IntTarget::Int16),
            Err(DecodeError::UnexpectedEof)
        ));
        assert!(matches!(
            decode_compact_int(&[0x09, 0x01, 0x02, 0x03], 0, NULL_INT32, IntTarget::Int32),
            Err(DecodeError::UnexpectedEof)
        ));
        assert!(matches!(
            decode_compact_int(
                &[0x0A, 0x01, 0x02, 0x03, 0x04],
                0,
                NULL_INT64,
                IntTarget::Int64
            ),
            Err(DecodeError::UnexpectedEof)
        ));
    }

    #[test]
    fn public_decode_field_ignores_integer_base_and_preserves_date_flag_compat() {
        let data = [0x09, 0xC0, 0xCD, 0x17, 0x00];
        assert_eq!(
            decode_field(&data, 0, FieldType::Int32, false, false, 6).unwrap(),
            (FieldValue::Int32(Some(1_560_000)), 5)
        );
        assert_eq!(
            decode_field(&data, 0, FieldType::Int32, false, false, 5).unwrap(),
            (FieldValue::Int32(Some(1_560_000)), 5)
        );
        let date_with_flag = [0x00, 0x0D, 0x7A, 0xA6, 0x00];
        assert_eq!(
            decode_field(&date_with_flag, 0, FieldType::Date, true, true, 6).unwrap(),
            (FieldValue::Date(Some("2016-09-05".to_string())), 5)
        );
    }

    #[test]
    fn day_serial_to_date_known_values() {
        // OLE day serial 1 = 1899-12-31
        assert_eq!(day_serial_to_date_str(1), "1899-12-31");
        // OLE day serial 2 = 1900-01-01
        assert_eq!(day_serial_to_date_str(2), "1900-01-01");
        // 2016-09-05 = OLE day 42618
        assert_eq!(day_serial_to_date_str(42618), "2016-09-05");
    }
}
