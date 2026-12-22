//! Decoding of one attribute value of a subscription report (stage R5), for the store.
//!
//! A report carries each attribute as a TLV element (the `Data` field of an
//! `AttributeDataIB`). The store takes a [`RawValue`]; this module maps the TLV value
//! types onto it, so the firmware glue holds no decoding logic of its own:
//! - signed and unsigned integers (`int16`, `uint16`, `enum8`, …) → [`RawValue::Int`];
//! - a float → [`RawValue::Float`], a double narrowed to `f32`;
//! - null → [`RawValue::Null`].
//!
//! Anything else (booleans, strings, containers, an unsigned 64-bit value beyond `i64`)
//! is not a value any subscribed attribute can take: it is reported as
//! [`Unsupported`], and the glue logs it and counts it like an invalid value.

use rs_matter_tlv::{TLVElement, TLVValueType};

use crate::store::RawValue;

/// A TLV element that is not an integer, a float or null, or is malformed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Unsupported;

/// Decodes the value of one attribute.
pub fn raw_value(data: &TLVElement<'_>) -> Result<RawValue, Unsupported> {
    let control = data.control().map_err(|_| Unsupported)?;
    match control.value_type {
        TLVValueType::S8 | TLVValueType::S16 | TLVValueType::S32 | TLVValueType::S64 => {
            data.i64().map(RawValue::Int).map_err(|_| Unsupported)
        }
        TLVValueType::U8 | TLVValueType::U16 | TLVValueType::U32 | TLVValueType::U64 => {
            let v = data.u64().map_err(|_| Unsupported)?;
            i64::try_from(v).map(RawValue::Int).map_err(|_| Unsupported)
        }
        TLVValueType::F32 => data.f32().map(RawValue::Float).map_err(|_| Unsupported),
        TLVValueType::F64 => data.f64().map(|v| RawValue::Float(v as f32)).map_err(|_| Unsupported),
        TLVValueType::Null => Ok(RawValue::Null),
        _ => Err(Unsupported),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(bytes: &[u8]) -> Result<RawValue, Unsupported> {
        raw_value(&TLVElement::new(bytes))
    }

    #[test]
    fn integers() {
        // Anonymous tags: the control byte is the value type.
        assert_eq!(dec(&[0x00, 0xFE]), Ok(RawValue::Int(-2))); // int8
        assert_eq!(dec(&[0x01, 0x9A, 0x07]), Ok(RawValue::Int(1946))); // int16: 19.46 °C
        assert_eq!(dec(&[0x01, 0x00, 0x80]), Ok(RawValue::Int(-32768))); // int16 min
        assert_eq!(dec(&[0x04, 0x03]), Ok(RawValue::Int(3))); // enum8 / uint8
        assert_eq!(dec(&[0x05, 0x2E, 0x18]), Ok(RawValue::Int(6190))); // uint16: 61.90 %
        assert_eq!(dec(&[0x06, 0x01, 0x00, 0x00, 0x00]), Ok(RawValue::Int(1)));
        assert_eq!(dec(&[0x07, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x7F]), Ok(RawValue::Int(i64::MAX)));
    }

    #[test]
    fn unsigned_beyond_i64_is_unsupported() {
        assert_eq!(dec(&[0x07, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]), Err(Unsupported));
    }

    #[test]
    fn floats() {
        let f = 412.7f32.to_le_bytes();
        assert_eq!(dec(&[0x0A, f[0], f[1], f[2], f[3]]), Ok(RawValue::Float(412.7)));
        let d = 3.5f64.to_le_bytes();
        let mut b = [0u8; 9];
        b[0] = 0x0B;
        b[1..].copy_from_slice(&d);
        assert_eq!(dec(&b), Ok(RawValue::Float(3.5)));
    }

    #[test]
    fn null() {
        assert_eq!(dec(&[0x14]), Ok(RawValue::Null));
    }

    #[test]
    fn context_tag_is_skipped() {
        // Context tag 2 (the `Data` field of an AttributeDataIB), int16.
        assert_eq!(dec(&[0x21, 0x02, 0x9A, 0x07]), Ok(RawValue::Int(1946)));
        // Context tag 2, null.
        assert_eq!(dec(&[0x34, 0x02]), Ok(RawValue::Null));
    }

    #[test]
    fn other_types_and_garbage() {
        assert_eq!(dec(&[0x08]), Err(Unsupported)); // false
        assert_eq!(dec(&[0x09]), Err(Unsupported)); // true
        assert_eq!(dec(&[0x0C, 0x01, b'a']), Err(Unsupported)); // UTF-8 string
        assert_eq!(dec(&[0x15, 0x18]), Err(Unsupported)); // empty structure
        assert_eq!(dec(&[]), Err(Unsupported));
        assert_eq!(dec(&[0x01, 0x9A]), Err(Unsupported)); // truncated int16
        assert_eq!(dec(&[0x0A, 0x00]), Err(Unsupported)); // truncated float
        assert_eq!(dec(&[0xFF]), Err(Unsupported));
    }
}
