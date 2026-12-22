//! Thread network facts the bridge reports, without ever exposing its secrets.
//!
//! An OpenThread **active operational dataset** is a list of MeshCoP TLVs (Thread 1.3,
//! section 8.10). Two of them are secrets — the network key and the PSKc — and the
//! whole TLV list therefore is one too. This module:
//!
//! - summarises a dataset into its **public** fields only (channel, PAN ID, extended
//!   PAN ID, network name, mesh-local prefix — all of them visible on the air anyway),
//!   with flags saying whether the secrets are present, never their bytes;
//! - computes a short **fingerprint** (the first 8 bytes of a SHA-256 over the TLVs),
//!   so two datasets can be compared across reboots without printing either. The
//!   network key alone has 128 random bits, so the fingerprint cannot be inverted.
//!
//! It also names the device roles and the SRP server states for logs and `/health`.

use sha2::{Digest, Sha256};

/// MeshCoP TLV types used here (Thread 1.3, table 8-2).
mod tlv {
    pub const CHANNEL: u8 = 0;
    pub const PAN_ID: u8 = 1;
    pub const EXT_PAN_ID: u8 = 2;
    pub const NETWORK_NAME: u8 = 3;
    pub const PSKC: u8 = 4;
    pub const NETWORK_KEY: u8 = 5;
    pub const MESH_LOCAL_PREFIX: u8 = 7;
    pub const ACTIVE_TIMESTAMP: u8 = 14;
}

/// Longest network name (Thread 1.3, 8.10.1.4).
pub const MAX_NETWORK_NAME: usize = 16;

/// The public part of a dataset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DatasetSummary {
    /// Channel (page 0: 11–26).
    pub channel: Option<u16>,
    /// IEEE 802.15.4 PAN ID.
    pub pan_id: Option<u16>,
    /// Extended PAN ID.
    pub ext_pan_id: Option<[u8; 8]>,
    /// Network name bytes (`name_len` of them are valid).
    name: [u8; MAX_NETWORK_NAME],
    name_len: u8,
    /// Mesh-local prefix (a /64).
    pub mesh_local_prefix: Option<[u8; 8]>,
    /// Active timestamp, seconds part.
    pub active_timestamp_s: Option<u64>,
    /// Whether the dataset carries a network key (its bytes are never kept).
    pub has_network_key: bool,
    /// Whether the dataset carries a PSKc (its bytes are never kept).
    pub has_pskc: bool,
}

impl DatasetSummary {
    /// The network name, if present and valid UTF-8.
    pub fn network_name(&self) -> Option<&str> {
        if self.name_len == 0 {
            return None;
        }
        core::str::from_utf8(&self.name[..usize::from(self.name_len)]).ok()
    }

    /// Whether the dataset is complete enough to form or join a network: channel,
    /// PAN ID, extended PAN ID, network key, mesh-local prefix and an active timestamp.
    pub fn is_complete(&self) -> bool {
        self.channel.is_some()
            && self.pan_id.is_some()
            && self.ext_pan_id.is_some()
            && self.mesh_local_prefix.is_some()
            && self.active_timestamp_s.is_some()
            && self.has_network_key
    }
}

/// Why a TLV list did not parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum DatasetError {
    /// A TLV runs past the end of the list.
    Truncated,
    /// A known TLV has the wrong length.
    BadLength(u8),
}

/// Summarises a dataset TLV list. Unknown TLVs are skipped; known ones must have
/// their specified length.
pub fn summarize(tlvs: &[u8]) -> Result<DatasetSummary, DatasetError> {
    let mut s = DatasetSummary::default();
    let mut rest = tlvs;
    while !rest.is_empty() {
        let (&t, after) = rest.split_first().ok_or(DatasetError::Truncated)?;
        let (&len, after) = after.split_first().ok_or(DatasetError::Truncated)?;
        // MeshCoP extended length (0xFF + u16) is not used in operational datasets.
        let len = usize::from(len);
        if after.len() < len {
            return Err(DatasetError::Truncated);
        }
        let (v, after) = after.split_at(len);
        let exact = |n: usize| if len == n { Ok(()) } else { Err(DatasetError::BadLength(t)) };
        match t {
            tlv::CHANNEL => {
                exact(3)?;
                s.channel = Some(u16::from_be_bytes([v[1], v[2]]));
            }
            tlv::PAN_ID => {
                exact(2)?;
                s.pan_id = Some(u16::from_be_bytes([v[0], v[1]]));
            }
            tlv::EXT_PAN_ID => {
                exact(8)?;
                s.ext_pan_id = Some(v.try_into().map_err(|_| DatasetError::BadLength(t))?);
            }
            tlv::NETWORK_NAME => {
                if len > MAX_NETWORK_NAME {
                    return Err(DatasetError::BadLength(t));
                }
                s.name[..len].copy_from_slice(v);
                s.name_len = len as u8;
            }
            tlv::PSKC => {
                exact(16)?;
                s.has_pskc = true;
            }
            tlv::NETWORK_KEY => {
                exact(16)?;
                s.has_network_key = true;
            }
            tlv::MESH_LOCAL_PREFIX => {
                exact(8)?;
                s.mesh_local_prefix = Some(v.try_into().map_err(|_| DatasetError::BadLength(t))?);
            }
            tlv::ACTIVE_TIMESTAMP => {
                exact(8)?;
                // 48-bit seconds, 15-bit ticks, 1-bit authoritative flag.
                let raw = u64::from_be_bytes(v.try_into().map_err(|_| DatasetError::BadLength(t))?);
                s.active_timestamp_s = Some(raw >> 16);
            }
            _ => {}
        }
        rest = after;
    }
    Ok(s)
}

/// Length of a [`fingerprint`] in bytes.
pub const FINGERPRINT_LEN: usize = 8;

/// First 8 bytes of SHA-256 over the TLV list, as written by OpenThread.
pub fn fingerprint(tlvs: &[u8]) -> [u8; FINGERPRINT_LEN] {
    let digest = Sha256::digest(tlvs);
    let mut out = [0u8; FINGERPRINT_LEN];
    out.copy_from_slice(&digest[..FINGERPRINT_LEN]);
    out
}

/// Lower-case hex of `bytes` into `out` (which must be twice as long); returns the text.
pub fn hex<'a>(bytes: &[u8], out: &'a mut [u8]) -> &'a str {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let n = bytes.len().min(out.len() / 2);
    for (i, b) in bytes[..n].iter().enumerate() {
        out[2 * i] = DIGITS[usize::from(b >> 4)];
        out[2 * i + 1] = DIGITS[usize::from(b & 0x0F)];
    }
    // Only ASCII hex digits were written.
    core::str::from_utf8(&out[..2 * n]).unwrap_or("")
}

/// A Thread device role (`otDeviceRole`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Role {
    /// Thread is off.
    Disabled,
    /// Thread is on but attached to no partition.
    Detached,
    /// End device or sleepy end device.
    Child,
    /// Router.
    Router,
    /// Leader of its partition.
    Leader,
}

impl Role {
    /// From the numeric `otDeviceRole` (0 disabled … 4 leader); `None` if unknown.
    pub const fn from_ot(v: u32) -> Option<Self> {
        Some(match v {
            0 => Self::Disabled,
            1 => Self::Detached,
            2 => Self::Child,
            3 => Self::Router,
            4 => Self::Leader,
            _ => return None,
        })
    }

    /// The name OpenThread's CLI prints (`state`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Detached => "detached",
            Self::Child => "child",
            Self::Router => "router",
            Self::Leader => "leader",
        }
    }
}

/// State of the SRP server (`otSrpServerState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum SrpState {
    /// Not enabled.
    Disabled,
    /// Enabled and serving.
    Running,
    /// Enabled but stopped (another server is preferred in the network data, or the
    /// device is not attached).
    Stopped,
}

impl SrpState {
    /// From the numeric `otSrpServerState` (0 disabled, 1 running, 2 stopped).
    pub const fn from_ot(v: u32) -> Option<Self> {
        Some(match v {
            0 => Self::Disabled,
            1 => Self::Running,
            2 => Self::Stopped,
            _ => return None,
        })
    }

    /// Lower-case name, as in OpenThread's CLI (`srp server state`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Running => "running",
            Self::Stopped => "stopped",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A dataset as OpenThread writes it (`dataset init new` then `dataset active -x`),
    /// with made-up test values — not any real network's.
    fn sample() -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&[0x0e, 8, 0, 0, 0, 0, 0, 1, 0, 0]); // active timestamp 1 s
        v.extend_from_slice(&[0x00, 3, 0, 0, 25]); // channel 25
        v.extend_from_slice(&[0x35, 6, 0, 4, 0, 0x1f, 0xff, 0xe0]); // channel mask (skipped)
        v.extend_from_slice(&[0x02, 8, 1, 2, 3, 4, 5, 6, 7, 8]); // ext PAN ID
        v.extend_from_slice(&[0x07, 8, 0xfd, 0, 0, 0, 0, 0, 0, 1]); // mesh-local prefix
        v.extend_from_slice(&[0x05, 16]); // network key (test bytes)
        v.extend_from_slice(&[0xAA; 16]);
        v.extend_from_slice(&[0x03, 15]); // network name
        v.extend_from_slice(b"alpstuga-bridge");
        v.extend_from_slice(&[0x01, 2, 0x12, 0x34]); // PAN ID
        v.extend_from_slice(&[0x04, 16]); // PSKc (test bytes)
        v.extend_from_slice(&[0xBB; 16]);
        v.extend_from_slice(&[0x0c, 4, 0x02, 0xa0, 0xf7, 0xf8]); // security policy (skipped)
        v
    }

    #[test]
    fn summary_has_the_public_fields_and_only_flags_for_secrets() {
        let s = summarize(&sample()).unwrap();
        assert_eq!(s.channel, Some(25));
        assert_eq!(s.pan_id, Some(0x1234));
        assert_eq!(s.ext_pan_id, Some([1, 2, 3, 4, 5, 6, 7, 8]));
        assert_eq!(s.network_name(), Some("alpstuga-bridge"));
        assert_eq!(s.mesh_local_prefix, Some([0xfd, 0, 0, 0, 0, 0, 0, 1]));
        assert_eq!(s.active_timestamp_s, Some(1));
        assert!(s.has_network_key && s.has_pskc && s.is_complete());
        // The secret bytes appear nowhere in the summary.
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("170") && !dbg.contains("187"), "{dbg}");
    }

    #[test]
    fn empty_and_partial_datasets() {
        let s = summarize(&[]).unwrap();
        assert_eq!(s, DatasetSummary::default());
        assert!(!s.is_complete());
        // Only a timestamp (what `dataset init new` lacks nothing of, but a partial
        // import could): not complete.
        let s = summarize(&[0x0e, 8, 0, 0, 0, 0, 0, 1, 0, 0]).unwrap();
        assert!(!s.is_complete());
    }

    #[test]
    fn malformed_lists_are_rejected() {
        assert_eq!(summarize(&[0x00]), Err(DatasetError::Truncated));
        assert_eq!(summarize(&[0x00, 3, 0, 0]), Err(DatasetError::Truncated));
        assert_eq!(summarize(&[0x00, 2, 0, 25]), Err(DatasetError::BadLength(0)));
        assert_eq!(summarize(&[0x05, 15]).err(), Some(DatasetError::Truncated));
        let mut long_name = vec![0x03, 17];
        long_name.extend_from_slice(&[b'a'; 17]);
        assert_eq!(summarize(&long_name), Err(DatasetError::BadLength(3)));
    }

    #[test]
    fn fingerprint_is_stable_and_sensitive_to_every_byte() {
        let d = sample();
        let fp = fingerprint(&d);
        assert_eq!(fp, fingerprint(&d.clone()));
        // Known SHA-256 prefix of the empty input.
        assert_eq!(fingerprint(&[]), [0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14]);
        // Changing one byte of the (secret) key changes the fingerprint.
        let mut other = d.clone();
        let key_at = other.windows(2).position(|w| w == [0x05, 16]).unwrap() + 2;
        other[key_at] ^= 1;
        assert_ne!(fingerprint(&other), fp);
    }

    #[test]
    fn hex_renders_lower_case() {
        let mut buf = [0u8; 16];
        assert_eq!(hex(&[0x00, 0x9f, 0xab, 0xff], &mut buf), "009fabff");
        assert_eq!(hex(&[1, 2, 3], &mut [0u8; 4]), "0102");
    }

    #[test]
    fn roles_and_srp_states_match_openthread_numbering() {
        assert_eq!(Role::from_ot(4).map(Role::as_str), Some("leader"));
        assert_eq!(Role::from_ot(1).map(Role::as_str), Some("detached"));
        assert_eq!(Role::from_ot(5), None);
        assert_eq!(SrpState::from_ot(1).map(SrpState::as_str), Some("running"));
        assert_eq!(SrpState::from_ot(2), Some(SrpState::Stopped));
        assert_eq!(SrpState::from_ot(9), None);
    }
}
