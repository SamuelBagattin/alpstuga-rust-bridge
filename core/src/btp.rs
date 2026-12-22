//! The BTP handshake (Matter Core specification, 4.18.4), decoded for the logs.
//!
//! rs-matter's `Btp` builds and consumes the handshake itself. The bridge only reads
//! both packets as they go by, to log what was offered and agreed: protocol version,
//! segment size and receive window.
//!
//! Handshake request (central → C1, 9 bytes): flags `0x65`, management opcode `0x6C`,
//! four bytes of supported versions (eight 4-bit fields, highest first, 0 = unused),
//! the ATT MTU (little-endian) and the central's receive window.
//!
//! Handshake response (peripheral → C2 indication, 6 bytes): flags `0x65`, opcode
//! `0x6C`, the selected version (low 4 bits), the selected segment size
//! (little-endian) and the selected window.

/// Flags of a handshake packet: H (0x40), M (0x20), E (0x04), B (0x01).
pub const HANDSHAKE_FLAGS: u8 = 0x65;
/// Management opcode of the handshake.
pub const HANDSHAKE_OPCODE: u8 = 0x6C;

/// What a central offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct HandshakeRequest {
    /// The highest supported version.
    pub max_version: u8,
    pub att_mtu: u16,
    pub window: u8,
}

/// What the peripheral selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct HandshakeResponse {
    pub version: u8,
    /// Largest BTP segment (bytes), at most ATT MTU − 3.
    pub segment_size: u16,
    pub window: u8,
}

pub fn parse_request(p: &[u8]) -> Option<HandshakeRequest> {
    let [HANDSHAKE_FLAGS, HANDSHAKE_OPCODE, v0, _, _, _, m0, m1, window, ..] = *p else {
        return None;
    };
    Some(HandshakeRequest { max_version: v0 & 0x0F, att_mtu: u16::from_le_bytes([m0, m1]), window })
}

pub fn parse_response(p: &[u8]) -> Option<HandshakeResponse> {
    let [HANDSHAKE_FLAGS, HANDSHAKE_OPCODE, version, s0, s1, window, ..] = *p else {
        return None;
    };
    Some(HandshakeResponse { version: version & 0x0F, segment_size: u16::from_le_bytes([s0, s1]), window })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request() {
        // version 4 only, MTU 247, window 6
        let p = [0x65, 0x6C, 0x04, 0x00, 0x00, 0x00, 0xF7, 0x00, 0x06];
        assert_eq!(parse_request(&p), Some(HandshakeRequest { max_version: 4, att_mtu: 247, window: 6 }));
    }

    #[test]
    fn response() {
        let p = [0x65, 0x6C, 0x04, 0xF4, 0x00, 0x06];
        assert_eq!(parse_response(&p), Some(HandshakeResponse { version: 4, segment_size: 244, window: 6 }));
    }

    #[test]
    fn not_a_handshake() {
        // a data segment (B flag only)
        assert_eq!(parse_response(&[0x05, 0x00, 0x01, 0x02, 0x03, 0x04]), None);
        assert_eq!(parse_response(&[0x65, 0x6C, 0x04]), None);
        assert_eq!(parse_request(&[0x65, 0x6C, 0x04, 0, 0, 0, 0xF7, 0x00]), None);
    }
}
