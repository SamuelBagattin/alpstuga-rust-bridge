//! The few Spinel messages `alpstuga-bridge` builds and parses itself.
//!
//! Spinel is the host ↔ radio co-processor protocol of OpenThread. The full protocol is
//! driven by the `openthread` crate; this module only covers what the bridge needs on
//! its own, before and beside that driver: reading the RCP firmware version (which the
//! driver never reads) and recognising the reset notification the RCP sends at boot.
//!
//! A frame is `header ‖ command ‖ payload`, where the command and property identifiers
//! are *packed unsigned integers* (little-endian base 128, at most 3 bytes).

/// `CMD_RESET`.
pub const CMD_RESET: u32 = 1;
/// `CMD_PROP_VALUE_GET`.
pub const CMD_PROP_VALUE_GET: u32 = 2;
/// `CMD_PROP_VALUE_IS`: the RCP's answer to a get, or an unsolicited notification.
pub const CMD_PROP_VALUE_IS: u32 = 6;

/// `PROP_LAST_STATUS`: a status code; at boot, the reset cause.
pub const PROP_LAST_STATUS: u32 = 0;
/// `PROP_PROTOCOL_VERSION`: two packed integers, major and minor.
pub const PROP_PROTOCOL_VERSION: u32 = 1;
/// `PROP_NCP_VERSION`: a NUL-terminated UTF-8 version string.
pub const PROP_NCP_VERSION: u32 = 2;
/// `SPINEL_PROP_HWADDR`: the RCP's factory EUI-64 (8 bytes).
pub const PROP_HWADDR: u32 = 8;

/// First status code of the reset range (`STATUS_RESET_POWER_ON`).
pub const STATUS_RESET_FIRST: u32 = 112;
/// One past the last status code of the reset range.
pub const STATUS_RESET_END: u32 = 128;

/// Largest value a packed unsigned integer can carry in Spinel (3 bytes).
pub const PACKED_UINT_MAX: u32 = (1 << 21) - 1;

/// Frame header: interface identifier and transaction identifier.
///
/// TID 0 marks unsolicited notifications; a request with TID `t` is answered with TID `t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Header {
    /// Interface identifier, 0..=3.
    pub iid: u8,
    /// Transaction identifier, 0..=15.
    pub tid: u8,
}

impl Header {
    /// Encodes the header byte (`0b10` flag, IID, TID).
    pub const fn to_byte(self) -> u8 {
        0x80 | ((self.iid & 0x3) << 4) | (self.tid & 0xF)
    }

    /// Decodes a header byte; `None` if the flag bits are not `0b10`.
    pub const fn from_byte(b: u8) -> Option<Self> {
        if b & 0xC0 != 0x80 {
            return None;
        }
        Some(Self { iid: (b >> 4) & 0x3, tid: b & 0xF })
    }
}

/// Why a Spinel frame could not be built or parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Error {
    /// The frame ended in the middle of a field.
    Truncated,
    /// The header byte does not carry the `0b10` flag.
    BadHeader,
    /// A packed integer is longer than 3 bytes or larger than [`PACKED_UINT_MAX`].
    BadPackedUint,
    /// The output buffer is too small.
    BufferTooSmall,
}

/// Writes `v` as a packed unsigned integer; returns the number of bytes written.
pub fn write_packed_uint(v: u32, out: &mut [u8]) -> Result<usize, Error> {
    if v > PACKED_UINT_MAX {
        return Err(Error::BadPackedUint);
    }
    let mut v = v;
    let mut n = 0;
    loop {
        let more = v >= 0x80;
        *out.get_mut(n).ok_or(Error::BufferTooSmall)? = (v as u8 & 0x7F) | if more { 0x80 } else { 0 };
        n += 1;
        v >>= 7;
        if !more {
            return Ok(n);
        }
    }
}

/// Reads a packed unsigned integer; returns the value and the number of bytes used.
pub fn read_packed_uint(data: &[u8]) -> Result<(u32, usize), Error> {
    let mut v: u32 = 0;
    for (i, &b) in data.iter().enumerate().take(3) {
        v |= u32::from(b & 0x7F) << (7 * i);
        if b & 0x80 == 0 {
            return Ok((v, i + 1));
        }
    }
    if data.len() < 3 { Err(Error::Truncated) } else { Err(Error::BadPackedUint) }
}

/// Builds `CMD_PROP_VALUE_GET(prop)` (before HDLC framing); returns its length.
pub fn prop_value_get(header: Header, prop: u32, out: &mut [u8]) -> Result<usize, Error> {
    *out.first_mut().ok_or(Error::BufferTooSmall)? = header.to_byte();
    let mut n = 1;
    n += write_packed_uint(CMD_PROP_VALUE_GET, out.get_mut(n..).ok_or(Error::BufferTooSmall)?)?;
    n += write_packed_uint(prop, out.get_mut(n..).ok_or(Error::BufferTooSmall)?)?;
    Ok(n)
}

/// A decoded frame. For property commands (`GET`, `SET`, `IS`), `prop` and `value` are
/// split out; for other commands `prop` is `None` and `value` is the whole payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Frame<'a> {
    /// Frame header.
    pub header: Header,
    /// Command identifier.
    pub cmd: u32,
    /// Property identifier, for property commands.
    pub prop: Option<u32>,
    /// Remaining payload.
    pub value: &'a [u8],
}

impl<'a> Frame<'a> {
    /// Parses an unframed Spinel message (HDLC already removed).
    pub fn parse(data: &'a [u8]) -> Result<Self, Error> {
        let (&h, rest) = data.split_first().ok_or(Error::Truncated)?;
        let header = Header::from_byte(h).ok_or(Error::BadHeader)?;
        let (cmd, used) = read_packed_uint(rest)?;
        let rest = &rest[used..];
        // Property commands: GET (2), SET (3), INSERT (4), REMOVE (5), IS (6), INSERTED (7), REMOVED (8).
        if (2..=8).contains(&cmd) {
            let (prop, used) = read_packed_uint(rest)?;
            Ok(Self { header, cmd, prop: Some(prop), value: &rest[used..] })
        } else {
            Ok(Self { header, cmd, prop: None, value: rest })
        }
    }

    /// If this is `PROP_VALUE_IS(LAST_STATUS)`, the status code.
    pub fn last_status(&self) -> Option<u32> {
        (self.cmd == CMD_PROP_VALUE_IS && self.prop == Some(PROP_LAST_STATUS))
            .then(|| read_packed_uint(self.value).ok().map(|(v, _)| v))
            .flatten()
    }

    /// If this is `PROP_VALUE_IS(NCP_VERSION)`, the version string.
    pub fn ncp_version(&self) -> Option<&'a str> {
        (self.cmd == CMD_PROP_VALUE_IS && self.prop == Some(PROP_NCP_VERSION)).then(|| utf8_z(self.value)).flatten()
    }

    /// If this is `PROP_VALUE_IS(HWADDR)`, the EUI-64.
    pub fn hwaddr(&self) -> Option<[u8; 8]> {
        if self.cmd != CMD_PROP_VALUE_IS || self.prop != Some(PROP_HWADDR) {
            return None;
        }
        self.value.get(..8)?.try_into().ok()
    }
}

/// `true` if `status` is one of the reset causes the RCP reports after booting.
pub const fn is_reset_status(status: u32) -> bool {
    status >= STATUS_RESET_FIRST && status < STATUS_RESET_END
}

/// Reads a NUL-terminated UTF-8 string (Spinel type `U`); a missing terminator is
/// tolerated. `None` if the bytes are not valid UTF-8.
pub fn utf8_z(data: &[u8]) -> Option<&str> {
    let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
    core::str::from_utf8(&data[..end]).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_round_trip() {
        let h = Header { iid: 0, tid: 1 };
        assert_eq!(h.to_byte(), 0x81);
        assert_eq!(Header::from_byte(0x81), Some(h));
        assert_eq!(Header::from_byte(0xA5), Some(Header { iid: 2, tid: 5 }));
        assert_eq!(Header::from_byte(0x41), None);
        assert_eq!(Header::from_byte(0x01), None);
    }

    #[test]
    fn packed_uint_examples_from_the_spec() {
        // Spinel spec, "Packed Unsigned Integer": 0x7F → 7F, 0x80 → 80 01, 0x3FFF → FF 7F, 0x4000 → 80 80 01.
        for (v, bytes) in [(0u32, &[0x00][..]), (0x7F, &[0x7F]), (0x80, &[0x80, 0x01]), (0x3FFF, &[0xFF, 0x7F]), (0x4000, &[0x80, 0x80, 0x01])] {
            let mut out = [0u8; 4];
            let n = write_packed_uint(v, &mut out).unwrap();
            assert_eq!(&out[..n], bytes, "encode {v:#x}");
            assert_eq!(read_packed_uint(bytes), Ok((v, bytes.len())), "decode {v:#x}");
        }
    }

    #[test]
    fn packed_uint_limits() {
        let mut out = [0u8; 4];
        assert_eq!(write_packed_uint(PACKED_UINT_MAX, &mut out), Ok(3));
        assert_eq!(write_packed_uint(PACKED_UINT_MAX + 1, &mut out), Err(Error::BadPackedUint));
        assert_eq!(read_packed_uint(&[0x80, 0x80, 0x80, 0x01]), Err(Error::BadPackedUint));
        assert_eq!(read_packed_uint(&[0x80]), Err(Error::Truncated));
        assert_eq!(read_packed_uint(&[]), Err(Error::Truncated));
    }

    #[test]
    fn builds_ncp_version_request() {
        let mut out = [0u8; 8];
        let n = prop_value_get(Header { iid: 0, tid: 1 }, PROP_NCP_VERSION, &mut out).unwrap();
        assert_eq!(&out[..n], &[0x81, 0x02, 0x02]);
        assert_eq!(prop_value_get(Header { iid: 0, tid: 1 }, PROP_NCP_VERSION, &mut out[..2]), Err(Error::BufferTooSmall));
    }

    #[test]
    fn parses_ncp_version_answer() {
        let mut data = vec![0x81, 0x06, 0x02];
        data.extend_from_slice(b"openthread-esp32/7101770d-a98813b; esp32h2;  2026-12-14 13:33:52 UTC\0");
        let f = Frame::parse(&data).unwrap();
        assert_eq!(f.header, Header { iid: 0, tid: 1 });
        assert_eq!(f.ncp_version(), Some("openthread-esp32/7101770d-a98813b; esp32h2;  2026-12-14 13:33:52 UTC"));
        assert_eq!(f.last_status(), None);
    }

    #[test]
    fn parses_reset_notification() {
        // Unsolicited (TID 0) PROP_VALUE_IS(LAST_STATUS) = STATUS_RESET_POWER_ON (112).
        let f = Frame::parse(&[0x80, 0x06, 0x00, 0x70]).unwrap();
        assert_eq!(f.header.tid, 0);
        assert_eq!(f.last_status(), Some(112));
        assert!(is_reset_status(112));
        assert!(!is_reset_status(0));
        assert!(!is_reset_status(STATUS_RESET_END));
    }

    #[test]
    fn rejects_malformed_frames() {
        assert_eq!(Frame::parse(&[]), Err(Error::Truncated));
        assert_eq!(Frame::parse(&[0x01, 0x06, 0x00]), Err(Error::BadHeader));
        assert_eq!(Frame::parse(&[0x81, 0x06]), Err(Error::Truncated));
        let f = Frame::parse(&[0x81, CMD_RESET as u8]).unwrap();
        assert_eq!((f.cmd, f.prop, f.value), (CMD_RESET, None, &[][..]));
    }

    #[test]
    fn hwaddr_answer() {
        let raw = [0x81, 0x06, 0x08, 0x74, 0x4d, 0xbd, 0xff, 0xfe, 0x60, 0x01, 0x02];
        let f = Frame::parse(&raw).unwrap();
        assert_eq!(f.hwaddr(), Some([0x74, 0x4d, 0xbd, 0xff, 0xfe, 0x60, 0x01, 0x02]));
        assert_eq!(f.ncp_version(), None);
        // Too short, or another property: none.
        assert_eq!(Frame::parse(&raw[..9]).unwrap().hwaddr(), None);
        assert_eq!(Frame::parse(&[0x81, 0x06, 0x02, b'v', 0]).unwrap().hwaddr(), None);
    }

    #[test]
    fn utf8_z_handles_terminator_and_garbage() {
        assert_eq!(utf8_z(b"abc\0def"), Some("abc"));
        assert_eq!(utf8_z(b"abc"), Some("abc"));
        assert_eq!(utf8_z(&[0xFF, 0x00]), None);
    }
}
