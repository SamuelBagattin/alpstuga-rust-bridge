//! Matter onboarding payloads (Matter Core specification, 5.1): the QR code payload
//! (`MT:` + base38) and the 11- or 21-digit manual pairing code.
//!
//! The passcode is a secret. [`SetupCode`] never shows it: its `Debug` and `defmt`
//! output print the discriminator and the IDs only, and the passcode is read through
//! [`SetupCode::passcode`] at the one place that hands it to PASE.

use core::fmt;

use crate::ble_adv::Discriminator;

/// A parsed onboarding payload.
#[derive(Clone, PartialEq, Eq)]
pub struct SetupCode {
    passcode: u32,
    /// The discriminator: long from a QR payload, short from a manual code.
    pub discriminator: Discriminator,
    /// Vendor and product IDs, when the payload carries them.
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    /// QR only: discovery capabilities (bit 0 soft-AP, bit 1 BLE, bit 2 on-network).
    pub discovery: Option<u8>,
}

impl SetupCode {
    /// The setup passcode. Never log it.
    pub fn passcode(&self) -> u32 {
        self.passcode
    }

    /// Which kind of payload it came from.
    pub fn kind(&self) -> &'static str {
        match self.discriminator {
            Discriminator::Long(_) => "QR payload",
            Discriminator::Short(_) => "manual code",
        }
    }
}

impl fmt::Debug for SetupCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SetupCode")
            .field("passcode", &"<redacted>")
            .field("discriminator", &self.discriminator)
            .field("vendor_id", &self.vendor_id)
            .field("product_id", &self.product_id)
            .field("discovery", &self.discovery)
            .finish()
    }
}

#[cfg(feature = "defmt")]
impl defmt::Format for SetupCode {
    fn format(&self, f: defmt::Formatter<'_>) {
        defmt::write!(
            f,
            "SetupCode {{ passcode: <redacted>, discriminator: {}, vendor_id: {}, product_id: {} }}",
            self.discriminator,
            self.vendor_id,
            self.product_id
        )
    }
}

/// Why a payload was rejected. Carries nothing of the payload itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Error {
    /// Neither `MT:` nor 11/21 digits.
    Format,
    /// A character outside the base38 alphabet, or a bad chunk length.
    Base38,
    /// Unsupported QR version.
    Version,
    /// The Verhoeff check digit does not match.
    CheckDigit,
    /// The passcode is out of range or one of the forbidden values.
    Passcode,
}

/// Parses a QR payload (`MT:…`) or a manual pairing code (dashes and spaces allowed).
pub fn parse(s: &str) -> Result<SetupCode, Error> {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix("MT:") {
        parse_qr(rest)
    } else {
        parse_manual(s)
    }
}

const BASE38: &[u8; 38] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ-.";

/// The 88 bits of the QR payload, without the optional TLV that may follow.
const QR_BYTES: usize = 11;

fn parse_qr(text: &str) -> Result<SetupCode, Error> {
    let mut bytes = [0u8; QR_BYTES];
    let mut n = 0;
    for chunk in text.as_bytes().chunks(5) {
        let mut value: u32 = 0;
        for &c in chunk.iter().rev() {
            let d = BASE38.iter().position(|&b| b == c).ok_or(Error::Base38)? as u32;
            value = value * 38 + d;
        }
        let len = match chunk.len() {
            5 => 3,
            4 => 2,
            2 => 1,
            _ => return Err(Error::Base38),
        };
        for b in value.to_le_bytes().iter().take(len) {
            if n < QR_BYTES {
                bytes[n] = *b;
            }
            n += 1;
        }
    }
    if n < QR_BYTES {
        return Err(Error::Format);
    }
    let mut bits = BitReader { bytes: &bytes, pos: 0 };
    let version = bits.take(3);
    let vendor_id = bits.take(16) as u16;
    let product_id = bits.take(16) as u16;
    let _flow = bits.take(2);
    let discovery = bits.take(8) as u8;
    let discriminator = bits.take(12) as u16;
    let passcode = bits.take(27);
    if version != 0 {
        return Err(Error::Version);
    }
    check_passcode(passcode)?;
    Ok(SetupCode {
        passcode,
        discriminator: Discriminator::Long(discriminator),
        vendor_id: Some(vendor_id),
        product_id: Some(product_id),
        discovery: Some(discovery),
    })
}

struct BitReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl BitReader<'_> {
    /// Reads `n` bits, least significant first.
    fn take(&mut self, n: usize) -> u32 {
        let mut v = 0u32;
        for i in 0..n {
            let bit = (self.bytes[(self.pos + i) / 8] >> ((self.pos + i) % 8)) & 1;
            v |= u32::from(bit) << i;
        }
        self.pos += n;
        v
    }
}

fn parse_manual(s: &str) -> Result<SetupCode, Error> {
    let mut digits = [0u8; 21];
    let mut n = 0;
    for c in s.bytes() {
        match c {
            b'0'..=b'9' => {
                if n == digits.len() {
                    return Err(Error::Format);
                }
                digits[n] = c - b'0';
                n += 1;
            }
            b'-' | b' ' => {}
            _ => return Err(Error::Format),
        }
    }
    if n != 11 && n != 21 {
        return Err(Error::Format);
    }
    let digits = &digits[..n];
    let (body, check) = digits.split_at(n - 1);
    if verhoeff_check_digit(body) != check[0] {
        return Err(Error::CheckDigit);
    }
    let num = |r: core::ops::Range<usize>| digits[r].iter().fold(0u32, |a, &d| a * 10 + u32::from(d));
    let chunk1 = num(0..1);
    let chunk2 = num(1..6);
    let chunk3 = num(6..10);
    let vid_pid_present = chunk1 & 0b100 != 0;
    if vid_pid_present != (n == 21) {
        return Err(Error::Format);
    }
    let short = (((chunk1 & 0b11) << 2) | (chunk2 >> 14)) as u8;
    let passcode = (chunk2 & 0x3FFF) | (chunk3 << 14);
    check_passcode(passcode)?;
    let (vendor_id, product_id) = if n == 21 {
        (Some(num(10..15) as u16), Some(num(15..20) as u16))
    } else {
        (None, None)
    };
    Ok(SetupCode { passcode, discriminator: Discriminator::Short(short), vendor_id, product_id, discovery: None })
}

/// Passcodes the specification forbids (5.1.7.1).
const FORBIDDEN: [u32; 12] = [
    0, 11111111, 22222222, 33333333, 44444444, 55555555, 66666666, 77777777, 88888888, 99999999, 12345678,
    87654321,
];

fn check_passcode(p: u32) -> Result<(), Error> {
    if p == 0 || p > 99_999_998 || FORBIDDEN.contains(&p) {
        Err(Error::Passcode)
    } else {
        Ok(())
    }
}

/// Verhoeff check digit of `digits` (most significant first).
fn verhoeff_check_digit(digits: &[u8]) -> u8 {
    const D: [[u8; 10]; 10] = [
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        [1, 2, 3, 4, 0, 6, 7, 8, 9, 5],
        [2, 3, 4, 0, 1, 7, 8, 9, 5, 6],
        [3, 4, 0, 1, 2, 8, 9, 5, 6, 7],
        [4, 0, 1, 2, 3, 9, 5, 6, 7, 8],
        [5, 9, 8, 7, 6, 0, 4, 3, 2, 1],
        [6, 5, 9, 8, 7, 1, 0, 4, 3, 2],
        [7, 6, 5, 9, 8, 2, 1, 0, 4, 3],
        [8, 7, 6, 5, 9, 3, 2, 1, 0, 4],
        [9, 8, 7, 6, 5, 4, 3, 2, 1, 0],
    ];
    const P: [[u8; 10]; 8] = [
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        [1, 5, 7, 6, 2, 8, 3, 0, 9, 4],
        [5, 8, 0, 3, 7, 9, 6, 1, 4, 2],
        [8, 9, 1, 6, 0, 4, 3, 5, 2, 7],
        [9, 4, 5, 3, 1, 2, 6, 8, 7, 0],
        [4, 2, 8, 6, 5, 7, 3, 9, 0, 1],
        [2, 7, 9, 3, 8, 0, 6, 4, 1, 5],
        [7, 0, 4, 6, 9, 1, 3, 2, 5, 8],
    ];
    const INV: [u8; 10] = [0, 4, 3, 2, 1, 5, 6, 7, 8, 9];
    let mut c = 0usize;
    for (i, &d) in digits.iter().rev().enumerate() {
        c = usize::from(D[c][usize::from(P[(i + 1) % 8][usize::from(d)])]);
    }
    INV[c]
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::format;

    // CHIP's public test device: passcode 20202021, discriminator 3840, VID 0xFFF1,
    // PID 0x8000 (connectedhomeip docs). Not a real device's code.
    const TEST_QR: &str = "MT:Y.K9042C00KA0648G00";
    const TEST_MANUAL: &str = "34970112332";

    #[test]
    fn parses_chip_test_qr_payload() {
        let c = parse(TEST_QR).unwrap();
        assert_eq!(c.passcode(), 20202021);
        assert_eq!(c.discriminator, Discriminator::Long(3840));
        assert_eq!(c.vendor_id, Some(0xFFF1));
        assert_eq!(c.product_id, Some(0x8000));
        assert_eq!(c.kind(), "QR payload");
    }

    #[test]
    fn parses_chip_test_manual_code_with_or_without_dashes() {
        for s in [TEST_MANUAL, "3497-011-2332", " 3497 011 2332 "] {
            let c = parse(s).unwrap();
            assert_eq!(c.passcode(), 20202021);
            assert_eq!(c.discriminator, Discriminator::Short(15));
            assert_eq!(c.vendor_id, None);
        }
        // The short discriminator matches the long one of the same device.
        assert!(Discriminator::Short(15).matches(3840));
    }

    #[test]
    fn rejects_a_bad_check_digit_and_bad_formats() {
        assert_eq!(parse("34970112333"), Err(Error::CheckDigit));
        assert_eq!(parse("3497011233"), Err(Error::Format));
        assert_eq!(parse("MT:Y.K9042C00KA0648G0"), Err(Error::Base38));
        assert_eq!(parse("MT:y.K9042C00KA0648G00"), Err(Error::Base38));
        assert_eq!(parse("MT:Y.K90"), Err(Error::Format));
        assert_eq!(parse("hello"), Err(Error::Format));
    }

    #[test]
    fn verhoeff_known_value() {
        // 236 → check digit 3 (the classic example).
        assert_eq!(verhoeff_check_digit(&[2, 3, 6]), 3);
        assert_eq!(verhoeff_check_digit(&[3, 4, 9, 7, 0, 1, 1, 2, 3, 3]), 2);
    }

    #[test]
    fn forbidden_passcodes() {
        assert_eq!(check_passcode(12345678), Err(Error::Passcode));
        assert_eq!(check_passcode(99999999), Err(Error::Passcode));
        assert_eq!(check_passcode(20202021), Ok(()));
    }

    #[test]
    fn debug_never_shows_the_passcode() {
        let c = parse(TEST_QR).unwrap();
        let s = format!("{c:?}");
        assert!(!s.contains("20202021"), "{s}");
        assert!(s.contains("<redacted>"));
    }
}
