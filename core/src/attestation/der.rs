//! The few DER structures the attestation verifier slices by hand.
//!
//! rs-matter-cert parses certificates but keeps the to-be-signed bytes and the outer
//! signature private, so this module cuts an X.509 certificate into those two parts.
//! Every read is bounds-checked; anything unexpected returns `None` (the host tests feed
//! it mutated and truncated certificates).

/// DER encoding of the OID ecdsa-with-SHA256 (1.2.840.10045.4.3.2), with its tag.
const ECDSA_WITH_SHA256: &[u8] = &[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02];

/// An X.509 certificate cut into what is signed and the signature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CertParts<'a> {
    /// The complete `tbsCertificate` element (tag and length included): what is signed.
    pub tbs: &'a [u8],
    /// The ECDSA signature, raw r ‖ s.
    pub signature: [u8; 64],
}

/// One DER element: its tag, its content, and the whole element.
struct Tlv<'a> {
    tag: u8,
    content: &'a [u8],
    whole: &'a [u8],
}

/// Reads the element at the start of `data`; returns it and what follows.
fn read_tlv(data: &[u8]) -> Option<(Tlv<'_>, &[u8])> {
    let tag = *data.first()?;
    if tag & 0x1F == 0x1F {
        return None; // high tag numbers never occur here
    }
    let first = *data.get(1)?;
    let (len, header): (usize, usize) = match first {
        0x00..=0x7F => (usize::from(first), 2),
        0x81 => {
            let l = usize::from(*data.get(2)?);
            if l < 0x80 {
                return None; // not the minimal encoding
            }
            (l, 3)
        }
        0x82 => {
            let l = usize::from(u16::from_be_bytes([*data.get(2)?, *data.get(3)?]));
            if l < 0x100 {
                return None;
            }
            (l, 4)
        }
        _ => return None,
    };
    let end = header.checked_add(len)?;
    let whole = data.get(..end)?;
    Some((Tlv { tag, content: &whole[header..], whole }, &data[end..]))
}

/// Cuts a DER X.509 certificate signed with ecdsa-with-SHA256.
pub fn split_certificate(cert: &[u8]) -> Option<CertParts<'_>> {
    let (outer, rest) = read_tlv(cert)?;
    if outer.tag != 0x30 || !rest.is_empty() {
        return None;
    }
    let (tbs, rest) = read_tlv(outer.content)?;
    if tbs.tag != 0x30 {
        return None;
    }
    let (alg, rest) = read_tlv(rest)?;
    // AlgorithmIdentifier: the OID alone (parameters absent, RFC 5758). One production
    // PAA of the DCL (9797A42F…) carries explicit NULL parameters; accept those too.
    let params = alg.content.strip_prefix(ECDSA_WITH_SHA256)?;
    if alg.tag != 0x30 || !(params.is_empty() || params == [0x05, 0x00]) {
        return None;
    }
    let (bits, rest) = read_tlv(rest)?;
    if bits.tag != 0x03 || !rest.is_empty() {
        return None;
    }
    let (&unused, sig_der) = bits.content.split_first()?;
    if unused != 0 {
        return None;
    }
    Some(CertParts { tbs: tbs.whole, signature: ecdsa_der_to_raw(sig_der)? })
}

/// Converts a DER `ECDSA-Sig-Value` (SEQUENCE of two INTEGERs) to raw r ‖ s, 32 bytes each.
pub fn ecdsa_der_to_raw(der: &[u8]) -> Option<[u8; 64]> {
    let (seq, rest) = read_tlv(der)?;
    if seq.tag != 0x30 || !rest.is_empty() {
        return None;
    }
    let (r, rest) = read_tlv(seq.content)?;
    let (s, rest) = read_tlv(rest)?;
    if !rest.is_empty() {
        return None;
    }
    let mut out = [0u8; 64];
    for (int, dst) in [(r, 0usize), (s, 32usize)] {
        if int.tag != 0x02 {
            return None;
        }
        let mut v = int.content;
        // A positive INTEGER: top bit clear, and one leading zero only when the next
        // byte has its top bit set.
        if v.first().is_none_or(|&b| b & 0x80 != 0) {
            return None;
        }
        if v.len() > 1 && v[0] == 0 {
            if v[1] & 0x80 == 0 {
                return None; // not the minimal encoding
            }
            v = &v[1..];
        }
        if v.len() > 32 {
            return None;
        }
        out[dst + 32 - v.len()..dst + 32].copy_from_slice(v);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_signature_pads_short_integers_and_strips_the_sign_byte() {
        // r = 0x00 0x80 ... (33 bytes, sign byte), s = 0x01 (1 byte)
        let mut der = [0u8; 2 + 2 + 33 + 2 + 1];
        der[0] = 0x30;
        der[1] = (2 + 33 + 2 + 1) as u8;
        der[2] = 0x02;
        der[3] = 33;
        der[4] = 0x00;
        der[5] = 0x80;
        der[37] = 0x02;
        der[38] = 1;
        der[39] = 0x01;
        let raw = ecdsa_der_to_raw(&der).unwrap();
        assert_eq!(raw[0], 0x80);
        assert_eq!(raw[63], 0x01);
        assert!(raw[32..63].iter().all(|&b| b == 0));
    }

    #[test]
    fn non_minimal_and_negative_integers_are_refused() {
        // Two leading zeros (non-minimal) and a negative value.
        assert!(ecdsa_der_to_raw(&[0x30, 0x07, 0x02, 0x02, 0x00, 0x01, 0x02, 0x01, 0x01]).is_none());
        assert!(ecdsa_der_to_raw(&[0x30, 0x06, 0x02, 0x01, 0x80, 0x02, 0x01, 0x01]).is_none());
        // Trailing bytes after the sequence.
        assert!(ecdsa_der_to_raw(&[0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01, 0x00]).is_none());
    }

    #[test]
    fn lengths_are_bounds_checked() {
        assert!(read_tlv(&[0x30, 0x82, 0xFF, 0xFF]).is_none());
        assert!(read_tlv(&[0x30, 0x81, 0x05]).is_none()); // non-minimal long form
        assert!(read_tlv(&[0x30]).is_none());
        assert!(read_tlv(&[]).is_none());
    }
}
