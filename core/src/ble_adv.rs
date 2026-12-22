//! Matter BLE advertisements (Matter Core specification, 5.4.2.5.6).
//!
//! A commissionable Matter device advertises the 16-bit service UUID `0xFFF6` with
//! eight bytes of service data:
//!
//! | byte | content                                                          |
//! |------|------------------------------------------------------------------|
//! | 0    | opcode: `0x00` = commissionable                                  |
//! | 1–2  | little-endian: discriminator (bits 0–11), advertisement version (12–15) |
//! | 3–4  | vendor ID, little-endian                                         |
//! | 5–6  | product ID, little-endian                                        |
//! | 7    | flags: bit 0 additional data (C3 present), bit 1 extended announcement |
//!
//! The bridge scans, walks the AD structures of each report and keeps the device whose
//! discriminator matches the one in its setup code: all 12 bits for a QR payload, the
//! four most significant bits for a manual pairing code.

/// The Matter BLE service, as a 16-bit UUID (service data and GATT service).
pub const MATTER_SERVICE_UUID16: u16 = 0xFFF6;

/// AD type "Service Data — 16-bit UUID".
const AD_SERVICE_DATA_16: u8 = 0x16;

/// Opcode of a commissionable advertisement.
const OPCODE_COMMISSIONABLE: u8 = 0x00;

/// What a commissionable Matter device says in its advertisement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct CommissionableAdv {
    /// The 12-bit discriminator.
    pub discriminator: u16,
    /// Advertisement version (0 today).
    pub version: u8,
    pub vendor_id: u16,
    pub product_id: u16,
    /// Additional commissioning data is available on characteristic C3.
    pub additional_data: bool,
    /// The device is not in commissioning mode but announces itself (extended
    /// announcement, Matter 1.3+): it will not accept PASE.
    pub extended_announcement: bool,
}

/// Returns the payload of the first "service data, 16-bit UUID" AD structure for
/// `uuid`, without the UUID. Stops at the first malformed structure.
pub fn find_service_data16(ad: &[u8], uuid: u16) -> Option<&[u8]> {
    let mut rest = ad;
    while let [len, tail @ ..] = rest {
        let len = usize::from(*len);
        if len == 0 {
            // Early termination: the rest is padding.
            return None;
        }
        if tail.len() < len {
            return None;
        }
        let (structure, next) = tail.split_at(len);
        if let [AD_SERVICE_DATA_16, lo, hi, data @ ..] = structure
            && u16::from_le_bytes([*lo, *hi]) == uuid
        {
            return Some(data);
        }
        rest = next;
    }
    None
}

/// Parses the eight bytes of Matter service data (after the UUID). Longer data is
/// accepted (later versions may append fields); a non-commissionable opcode is not.
pub fn parse_service_data(data: &[u8]) -> Option<CommissionableAdv> {
    let [opcode, d0, d1, v0, v1, p0, p1, flags, ..] = *data else {
        return None;
    };
    if opcode != OPCODE_COMMISSIONABLE {
        return None;
    }
    let disc_ver = u16::from_le_bytes([d0, d1]);
    Some(CommissionableAdv {
        discriminator: disc_ver & 0x0FFF,
        version: (disc_ver >> 12) as u8,
        vendor_id: u16::from_le_bytes([v0, v1]),
        product_id: u16::from_le_bytes([p0, p1]),
        additional_data: flags & 0x01 != 0,
        extended_announcement: flags & 0x02 != 0,
    })
}

/// Parses a whole advertisement (AD structures): the Matter commissionable data, if any.
pub fn parse_advertisement(ad: &[u8]) -> Option<CommissionableAdv> {
    find_service_data16(ad, MATTER_SERVICE_UUID16).and_then(parse_service_data)
}

/// The discriminator known from a setup code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Discriminator {
    /// All 12 bits (QR payload).
    Long(u16),
    /// The four most significant bits (manual pairing code).
    Short(u8),
}

impl Discriminator {
    /// Whether an advertised 12-bit discriminator matches.
    pub fn matches(self, advertised: u16) -> bool {
        match self {
            Discriminator::Long(d) => d & 0x0FFF == advertised & 0x0FFF,
            Discriminator::Short(d) => u16::from(d & 0x0F) == (advertised >> 8) & 0x0F,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Flags, then service data 0xFFF6: commissionable, discriminator 3840 (0xF00),
    /// version 0, VID 0xFFF1, PID 0x8000, no flags (CHIP's test device). The AD length
    /// byte (0x0B = 11) covers the type, the UUID and the eight data bytes.
    const TEST_ADV: [u8; 15] = [
        0x02, 0x01, 0x06, // flags
        0x0B, 0x16, 0xF6, 0xFF, 0x00, 0x00, 0x0F, 0xF1, 0xFF, 0x00, 0x80, 0x00, // service data
    ];

    #[test]
    fn parses_a_commissionable_advertisement() {
        let adv = parse_advertisement(&TEST_ADV).expect("matter adv");
        assert_eq!(
            adv,
            CommissionableAdv {
                discriminator: 0xF00,
                version: 0,
                vendor_id: 0xFFF1,
                product_id: 0x8000,
                additional_data: false,
                extended_announcement: false,
            }
        );
    }

    #[test]
    fn reads_version_vendor_product_and_flags() {
        // discriminator 0x123, version 1, VID 0x117C, PID 0x3001, both flags
        let ad = [0x0B, 0x16, 0xF6, 0xFF, 0x00, 0x23, 0x11, 0x7C, 0x11, 0x01, 0x30, 0x03];
        let adv = parse_advertisement(&ad).unwrap();
        assert_eq!(adv.discriminator, 0x123);
        assert_eq!(adv.version, 1);
        assert_eq!(adv.vendor_id, 0x117C);
        assert_eq!(adv.product_id, 0x3001);
        assert!(adv.additional_data);
        assert!(adv.extended_announcement);
    }

    #[test]
    fn skips_other_structures_and_uuids() {
        // name "x", service data for 0x180F (Battery Service), then the Matter data
        let ad = [
            0x02, 0x09, b'x', //
            0x04, 0x16, 0x0F, 0x18, 0x40, //
            0x0B, 0x16, 0xF6, 0xFF, 0x00, 0x00, 0x0F, 0xF1, 0xFF, 0x00, 0x80, 0x00,
        ];
        assert_eq!(parse_advertisement(&ad).unwrap().discriminator, 0xF00);
        assert_eq!(find_service_data16(&ad, 0x180F), Some(&[0x40][..]));
    }

    #[test]
    fn rejects_malformed_or_foreign_data() {
        // truncated structure
        assert_eq!(parse_advertisement(&[0x0B, 0x16, 0xF6, 0xFF, 0x00]), None);
        // too short service data
        assert_eq!(parse_advertisement(&[0x05, 0x16, 0xF6, 0xFF, 0x00, 0x00]), None);
        // opcode other than commissionable
        assert_eq!(
            parse_advertisement(&[0x0B, 0x16, 0xF6, 0xFF, 0x01, 0x00, 0x0F, 0xF1, 0xFF, 0x00, 0x80, 0x00]),
            None
        );
        // early termination before the Matter structure
        assert_eq!(
            parse_advertisement(&[0x00, 0x0B, 0x16, 0xF6, 0xFF, 0x00, 0x00, 0x0F, 0xF1, 0xFF, 0x00, 0x80, 0x00]),
            None
        );
        // empty
        assert_eq!(parse_advertisement(&[]), None);
    }

    #[test]
    fn long_and_short_discriminators() {
        assert!(Discriminator::Long(0xF00).matches(0xF00));
        assert!(!Discriminator::Long(0xF00).matches(0xF01));
        assert!(Discriminator::Short(0xF).matches(0xF00));
        assert!(Discriminator::Short(0xF).matches(0xFFF));
        assert!(!Discriminator::Short(0xF).matches(0xE00));
        // version bits never count
        assert!(Discriminator::Long(0x123).matches(0x1123));
    }
}
