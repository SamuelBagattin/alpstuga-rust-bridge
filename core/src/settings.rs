//! Encoding of OpenThread's settings into the blob kept in flash.
//!
//! OpenThread stores its persistent state (active and pending datasets, network info
//! with frame counters, the SRP server's key and port…) through a key/index settings
//! API. The firmware serves it from RAM (the `openthread` crate's `RamSettings`) and
//! saves the whole set as one blob ([`crate::blob`]) when it changes.
//!
//! The blob is the list of `(key, value)` pairs in OpenThread's order, each written as
//! `key: u16 LE`, `len: u16 LE`, then `len` bytes — the same layout as `RamSettings`'s
//! buffer. Order matters: several values under one key are told apart by their index.
//! [`decode`] checks the whole list before the firmware feeds any of it to OpenThread.

/// Size of a record header.
pub const RECORD_HEADER: usize = 4;

/// Why a blob did not decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Error {
    /// The output buffer is too small.
    NoSpace,
    /// A record runs past the end of the blob.
    Truncated,
}

/// Appends `(key, value)` to `out` at `*pos`.
pub fn encode_one(out: &mut [u8], pos: &mut usize, key: u16, value: &[u8]) -> Result<(), Error> {
    let len = u16::try_from(value.len()).map_err(|_| Error::NoSpace)?;
    let end = pos.checked_add(RECORD_HEADER + value.len()).ok_or(Error::NoSpace)?;
    let dst = out.get_mut(*pos..end).ok_or(Error::NoSpace)?;
    dst[0..2].copy_from_slice(&key.to_le_bytes());
    dst[2..4].copy_from_slice(&len.to_le_bytes());
    dst[RECORD_HEADER..].copy_from_slice(value);
    *pos = end;
    Ok(())
}

/// Encodes `pairs` into `out`; returns the blob length.
pub fn encode<'a>(out: &mut [u8], pairs: impl IntoIterator<Item = (u16, &'a [u8])>) -> Result<usize, Error> {
    let mut pos = 0;
    for (key, value) in pairs {
        encode_one(out, &mut pos, key, value)?;
    }
    Ok(pos)
}

/// Iterates the records of a blob. Check it with [`validate`] first: the iterator
/// stops at the first malformed record.
pub fn decode(blob: &[u8]) -> Records<'_> {
    Records { rest: blob }
}

/// Checks that `blob` is a whole number of well-formed records; returns their count.
pub fn validate(blob: &[u8]) -> Result<usize, Error> {
    let mut rest = blob;
    let mut n = 0;
    while !rest.is_empty() {
        let (_, _, after) = split_record(rest)?;
        rest = after;
        n += 1;
    }
    Ok(n)
}

/// Iterator over `(key, value)` records.
#[derive(Debug, Clone)]
pub struct Records<'a> {
    rest: &'a [u8],
}

impl<'a> Iterator for Records<'a> {
    type Item = (u16, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let (key, value, after) = split_record(self.rest).ok()?;
        self.rest = after;
        Some((key, value))
    }
}

fn split_record(b: &[u8]) -> Result<(u16, &[u8], &[u8]), Error> {
    if b.len() < RECORD_HEADER {
        return Err(Error::Truncated);
    }
    let key = u16::from_le_bytes([b[0], b[1]]);
    let len = usize::from(u16::from_le_bytes([b[2], b[3]]));
    let body = &b[RECORD_HEADER..];
    if body.len() < len {
        return Err(Error::Truncated);
    }
    let (value, after) = body.split_at(len);
    Ok((key, value, after))
}

/// Name of an OpenThread settings key, for logs (`ot::Settings::Key`). The values
/// themselves are never logged: several of them are secrets.
pub const fn key_name(key: u16) -> &'static str {
    match key {
        0x0001 => "ActiveDataset",
        0x0002 => "PendingDataset",
        0x0003 => "NetworkInfo",
        0x0004 => "ParentInfo",
        0x0005 => "ChildInfo",
        0x0006 => "Reserved",
        0x0007 => "SlaacIidSecretKey",
        0x0008 => "DadInfo",
        0x000b => "SrpEcdsaKey",
        0x000c => "SrpClientInfo",
        0x000d => "SrpServerInfo",
        0x000f => "BrUlaPrefix",
        0x0010 => "BrOnLinkPrefixes",
        0x0011 => "BorderAgentId",
        0x0012 => "TcatCommrCert",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_keeps_order_and_duplicates() {
        let pairs: [(u16, &[u8]); 4] = [(1, b"dataset"), (3, b"netinfo"), (5, b"child-a"), (5, b"")];
        let mut buf = [0u8; 64];
        let n = encode(&mut buf, pairs).unwrap();
        assert_eq!(n, 4 * RECORD_HEADER + 7 + 7 + 7);
        assert_eq!(validate(&buf[..n]), Ok(4));
        let back: Vec<_> = decode(&buf[..n]).collect();
        assert_eq!(back, pairs.to_vec());
        // Same layout as `RamSettings`: key LE, length LE, value.
        assert_eq!(&buf[..4], &[1, 0, 7, 0]);
    }

    #[test]
    fn empty_blob_is_an_empty_list() {
        assert_eq!(validate(&[]), Ok(0));
        assert_eq!(decode(&[]).count(), 0);
    }

    #[test]
    fn truncated_blobs_are_rejected() {
        let mut buf = [0u8; 32];
        let n = encode(&mut buf, [(1u16, &b"abcdef"[..])]).unwrap();
        for cut in 1..n {
            assert_eq!(validate(&buf[..cut]), Err(Error::Truncated), "cut {cut}");
        }
        // The iterator stops instead of returning a short value.
        assert_eq!(decode(&buf[..n - 1]).count(), 0);
    }

    #[test]
    fn encoding_fails_cleanly_when_out_of_space() {
        let mut buf = [0u8; 10];
        assert_eq!(encode(&mut buf, [(1u16, &b"abcdefg"[..])]), Err(Error::NoSpace));
        let mut pos = 0;
        encode_one(&mut buf, &mut pos, 2, b"ab").unwrap();
        assert_eq!(pos, 6);
        assert_eq!(encode_one(&mut buf, &mut pos, 3, b"abc"), Err(Error::NoSpace));
        assert_eq!(pos, 6, "a failed append leaves the position alone");
    }

    #[test]
    fn key_names() {
        assert_eq!(key_name(1), "ActiveDataset");
        assert_eq!(key_name(0x0b), "SrpEcdsaKey");
        assert_eq!(key_name(0x7777), "other");
    }
}
