//! SNTP (RFC 4330) client packets, for the bridge's wall-clock time (stage R4).
//!
//! The S3 has no battery-backed clock. Checking a device's attestation certificates
//! needs the current time, so the firmware asks an NTP server over Ethernet at boot and
//! then every hour. Only the transmit timestamp of the answer is used (second
//! precision is plenty for certificate validity).

/// Seconds from 1900-01-01 (NTP era 0) to 1970-01-01.
pub const NTP_TO_UNIX: u64 = 2_208_988_800;
/// Answers before 2026-01-01 are refused as implausible (the firmware is younger).
pub const EARLIEST_UNIX: u64 = 1_767_225_600;
/// Length of an SNTP packet without extensions.
pub const PACKET_LEN: usize = 48;

/// Why an answer is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Error {
    /// Shorter than 48 bytes.
    Short,
    /// Not a server answer (mode 4) or broadcast (mode 5).
    NotServer,
    /// Leap indicator 3: the server's clock is not synchronised.
    Unsynchronised,
    /// Stratum 0 (kiss-o'-death) or above 15.
    Stratum,
    /// The originate timestamp is not the cookie we sent.
    WrongCookie,
    /// The time is before [`EARLIEST_UNIX`].
    Implausible,
}

/// A client request carrying `cookie` in its transmit timestamp; the server echoes it
/// in the originate timestamp of its answer.
pub fn request(cookie: u64) -> [u8; PACKET_LEN] {
    let mut p = [0u8; PACKET_LEN];
    p[0] = 0b00_100_011; // LI 0, version 4, mode 3 (client)
    p[40..48].copy_from_slice(&cookie.to_be_bytes());
    p
}

/// The server's transmit time, in Unix seconds.
pub fn parse(answer: &[u8], cookie: u64) -> Result<u64, Error> {
    if answer.len() < PACKET_LEN {
        return Err(Error::Short);
    }
    let li = answer[0] >> 6;
    let mode = answer[0] & 0x07;
    if mode != 4 && mode != 5 {
        return Err(Error::NotServer);
    }
    if li == 3 {
        return Err(Error::Unsynchronised);
    }
    if !(1..=15).contains(&answer[1]) {
        return Err(Error::Stratum);
    }
    if answer[24..32] != cookie.to_be_bytes() {
        return Err(Error::WrongCookie);
    }
    let secs = u64::from(u32::from_be_bytes([answer[40], answer[41], answer[42], answer[43]]));
    // Era 0 ends in 2036; until then the subtraction is exact.
    let unix = secs.checked_sub(NTP_TO_UNIX).ok_or(Error::Implausible)?;
    if unix < EARLIEST_UNIX {
        return Err(Error::Implausible);
    }
    Ok(unix)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(cookie: u64, unix: u64) -> [u8; PACKET_LEN] {
        let mut a = [0u8; PACKET_LEN];
        a[0] = 0b00_100_100; // LI 0, v4, server
        a[1] = 2;
        a[24..32].copy_from_slice(&cookie.to_be_bytes());
        a[40..44].copy_from_slice(&((unix + NTP_TO_UNIX) as u32).to_be_bytes());
        a
    }

    #[test]
    fn request_layout() {
        let r = request(0x0102_0304_0506_0708);
        assert_eq!(r[0], 0x23);
        assert_eq!(&r[40..48], &[1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn a_good_answer_gives_unix_time() {
        assert_eq!(parse(&answer(42, 1_797_811_200), 42), Ok(1_797_811_200));
    }

    #[test]
    fn bad_answers_are_refused() {
        assert_eq!(parse(&answer(42, 1_797_811_200)[..47], 42), Err(Error::Short));
        assert_eq!(parse(&answer(42, 1_797_811_200), 43), Err(Error::WrongCookie));
        assert_eq!(parse(&answer(42, 1_000_000_000), 42), Err(Error::Implausible));
        let mut a = answer(42, 1_797_811_200);
        a[1] = 0;
        assert_eq!(parse(&a, 42), Err(Error::Stratum));
        a[1] = 2;
        a[0] = 0b11_100_100;
        assert_eq!(parse(&a, 42), Err(Error::Unsynchronised));
        a[0] = 0b00_100_011;
        assert_eq!(parse(&a, 42), Err(Error::NotServer));
    }
}
