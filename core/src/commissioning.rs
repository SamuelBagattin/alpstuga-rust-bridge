//! State of commissioning and of the operational (CASE) session (stage R4), for `/health`.
//!
//! Nothing secret is part of it. The fabric ID, the node IDs and the compressed fabric
//! ID are public (they are in the certificates and in the device's DNS-SD name); the
//! device's mesh address is a public address of our Thread network. No key, no IPK, no
//! certificate, no dataset.

use core::fmt::{self, Write};

use crate::health::write_json_str;

/// Where commissioning stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Stage {
    /// Nothing since boot.
    #[default]
    Idle,
    /// Over PASE: fail-safe, Basic Information, certificates, AttestationRequest, verification.
    Attestation,
    /// Over PASE: CSRRequest, AddTrustedRootCertificate, AddNOC.
    Credentials,
    /// Over PASE: SetRegulatoryConfig, AddOrUpdateThreadNetwork, ConnectNetwork.
    ThreadNetwork,
    /// BLE released; waiting for the device to appear on our Thread network.
    Joining,
    /// Looking for the device's operational address (SRP, then the stored address).
    Discovery,
    /// CASE over Thread.
    Case,
    /// CommissioningComplete over CASE.
    Completing,
    /// Commissioned; the CASE session is up.
    Done,
    /// The last commissioning attempt failed.
    Failed,
}

impl Stage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Stage::Idle => "idle",
            Stage::Attestation => "attestation",
            Stage::Credentials => "credentials",
            Stage::ThreadNetwork => "thread_network",
            Stage::Joining => "joining",
            Stage::Discovery => "discovery",
            Stage::Case => "case",
            Stage::Completing => "completing",
            Stage::Done => "done",
            Stage::Failed => "failed",
        }
    }
}

/// Why commissioning failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Failure {
    /// The bridge has no fabric (generation or loading failed).
    NoFabric,
    /// The current time is unknown (no SNTP answer): certificate validity cannot be checked.
    TimeUnknown,
    /// An attestation exchange failed (fail-safe, certificates, AttestationRequest).
    AttestationExchange,
    /// The device's attestation was refused (see `attestation`).
    AttestationRefused,
    /// The CSR was invalid or not signed by the attested device.
    Csr,
    /// AddTrustedRootCertificate or AddNOC failed.
    AddNoc,
    /// SetRegulatoryConfig, AddOrUpdateThreadNetwork or ConnectNetwork failed.
    NetworkConfig,
    /// The device was not seen on our Thread network in time.
    JoinTimeout,
    /// No operational address for the device.
    NotFound,
    /// CASE failed.
    Case,
    /// CommissioningComplete failed.
    Complete,
    /// Ended by the `abort` console command.
    Aborted,
    /// Any other error of the stack.
    Internal,
}

impl Failure {
    pub const fn as_str(self) -> &'static str {
        match self {
            Failure::NoFabric => "no_fabric",
            Failure::TimeUnknown => "time_unknown",
            Failure::AttestationExchange => "attestation_exchange",
            Failure::AttestationRefused => "attestation_refused",
            Failure::Csr => "csr",
            Failure::AddNoc => "add_noc",
            Failure::NetworkConfig => "network_config",
            Failure::JoinTimeout => "join_timeout",
            Failure::NotFound => "not_found",
            Failure::Case => "case",
            Failure::Complete => "complete",
            Failure::Aborted => "aborted",
            Failure::Internal => "internal",
        }
    }
}

/// The CASE session to the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum CaseState {
    /// Never tried since boot.
    #[default]
    None,
    /// Sigma1 sent, waiting for the handshake to finish.
    Establishing,
    /// The session is up.
    Established,
    /// The last attempt failed.
    Failed,
}

impl CaseState {
    pub const fn as_str(self) -> &'static str {
        match self {
            CaseState::None => "none",
            CaseState::Establishing => "establishing",
            CaseState::Established => "established",
            CaseState::Failed => "failed",
        }
    }
}

/// The bridge's own fabric (public identifiers only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FabricInfo {
    pub fabric_id: u64,
    pub compressed_fabric_id: u64,
    /// The bridge's node ID in it.
    pub node_id: u64,
    /// The fabric's index in the bridge's own fabric table.
    pub fabric_index: u8,
}

/// The commissioned device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub node_id: u64,
    pub vendor_id: u16,
    pub product_id: u16,
    /// Its operational IPv6 address on our Thread network, if known.
    pub address: Option<[u8; 16]>,
    /// Its RLOC16 when it was last seen in the neighbour table.
    pub rloc16: Option<u16>,
}

/// What `/health` shows.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Status {
    pub stage: Stage,
    pub failure: Option<Failure>,
    pub fabric: Option<FabricInfo>,
    pub device: Option<DeviceInfo>,
    /// `"verified"`, or the refusal's name, for the last attestation.
    pub attestation: Option<&'static str>,
    pub case: CaseState,
    /// CASE sessions established since boot.
    pub case_sessions: u32,
    /// Durations of the last attempt, in milliseconds.
    pub attestation_ms: Option<u32>,
    pub join_ms: Option<u32>,
    pub case_ms: Option<u32>,
    /// CPU time of the last CASE handshake, and its longest single blocking step.
    pub case_cpu_ms: Option<u32>,
    pub case_block_ms: Option<u32>,
}

impl Status {
    /// Nothing yet (usable in a `static`).
    pub const fn new() -> Self {
        Status {
            stage: Stage::Idle,
            failure: None,
            fabric: None,
            device: None,
            attestation: None,
            case: CaseState::None,
            case_sessions: 0,
            attestation_ms: None,
            join_ms: None,
            case_ms: None,
            case_cpu_ms: None,
            case_block_ms: None,
        }
    }

    /// Writes the JSON object (no surrounding key). IDs are hexadecimal strings, as
    /// Matter tools print them.
    pub fn write_json<W: Write>(&self, out: &mut W) -> fmt::Result {
        out.write_str("{\"stage\":")?;
        write_json_str(out, self.stage.as_str())?;
        out.write_str(",\"failure\":")?;
        write_str_opt(out, self.failure.map(Failure::as_str))?;
        out.write_str(",\"fabric\":")?;
        match &self.fabric {
            Some(f) => write!(
                out,
                "{{\"fabric_id\":\"{:016X}\",\"compressed_fabric_id\":\"{:016X}\",\"node_id\":\"{:016X}\",\"fabric_index\":{}}}",
                f.fabric_id, f.compressed_fabric_id, f.node_id, f.fabric_index
            )?,
            None => out.write_str("null")?,
        }
        out.write_str(",\"device\":")?;
        match &self.device {
            Some(d) => {
                write!(
                    out,
                    "{{\"node_id\":\"{:016X}\",\"vendor_id\":{},\"product_id\":{},\"address\":",
                    d.node_id, d.vendor_id, d.product_id
                )?;
                match d.address {
                    Some(a) => {
                        out.write_char('"')?;
                        write_ipv6(out, &a)?;
                        out.write_char('"')?;
                    }
                    None => out.write_str("null")?,
                }
                out.write_str(",\"rloc16\":")?;
                match d.rloc16 {
                    Some(r) => write!(out, "\"0x{r:04x}\"")?,
                    None => out.write_str("null")?,
                }
                out.write_char('}')?;
            }
            None => out.write_str("null")?,
        }
        out.write_str(",\"attestation\":")?;
        write_str_opt(out, self.attestation)?;
        out.write_str(",\"case\":")?;
        write_json_str(out, self.case.as_str())?;
        write!(out, ",\"case_sessions\":{}", self.case_sessions)?;
        for (k, v) in [
            ("attestation_ms", self.attestation_ms),
            ("join_ms", self.join_ms),
            ("case_ms", self.case_ms),
            ("case_cpu_ms", self.case_cpu_ms),
            ("case_block_ms", self.case_block_ms),
        ] {
            write!(out, ",\"{k}\":")?;
            match v {
                Some(v) => write!(out, "{v}")?,
                None => out.write_str("null")?,
            }
        }
        out.write_char('}')
    }
}

fn write_str_opt<W: Write>(out: &mut W, v: Option<&str>) -> fmt::Result {
    match v {
        Some(s) => write_json_str(out, s),
        None => out.write_str("null"),
    }
}

/// Writes an IPv6 address in its RFC 5952 form (`core::net` does the compression).
pub fn write_ipv6<W: Write>(out: &mut W, a: &[u8; 16]) -> fmt::Result {
    write!(out, "{}", core::net::Ipv6Addr::from(*a))
}

/// The DNS-SD instance name of a node's operational service, `<CFID>-<NodeID>`, upper
/// case hexadecimal (Matter 1.4, §4.3.2.1).
pub fn operational_instance(compressed_fabric_id: u64, node_id: u64) -> heapless::String<33> {
    let mut s = heapless::String::new();
    let _ = write!(s, "{compressed_fabric_id:016X}-{node_id:016X}");
    s
}

/// MRP parameters from a Matter operational service's TXT record: `SII`, `SAI` (ms) and
/// `SAT` (ms), each a length-prefixed `key=value` string (RFC 6763). Unknown or
/// malformed entries are skipped; a truncated record ends the parse.
pub fn parse_mrp_txt(mut txt: &[u8]) -> (Option<u32>, Option<u32>, Option<u16>) {
    let (mut sii, mut sai, mut sat) = (None, None, None);
    while let Some((&n, rest)) = txt.split_first() {
        let n = usize::from(n);
        let Some(entry) = rest.get(..n) else { break };
        txt = &rest[n..];
        let Ok(s) = core::str::from_utf8(entry) else { continue };
        match s.split_once('=') {
            Some(("SII", v)) => sii = v.parse().ok(),
            Some(("SAI", v)) => sai = v.parse().ok(),
            Some(("SAT", v)) => sat = v.parse().ok(),
            _ => {}
        }
    }
    (sii, sai, sat)
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::string::String;

    #[test]
    fn idle_status_is_valid_json() {
        let mut s = String::new();
        Status::new().write_json(&mut s).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["stage"], "idle");
        assert!(v["fabric"].is_null());
        assert_eq!(v["case"], "none");
    }

    #[test]
    fn full_status_is_valid_json() {
        let st = Status {
            stage: Stage::Done,
            fabric: Some(FabricInfo {
                fabric_id: 0x1122_3344_5566_7788,
                compressed_fabric_id: 0xA1B2_C3D4_E5F6_0718,
                node_id: 1,
                fabric_index: 1,
            }),
            device: Some(DeviceInfo {
                node_id: 2,
                vendor_id: 0x117C,
                product_id: 0x3001,
                address: Some([0xfd, 0x11, 0x22, 0x33, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01]),
                rloc16: Some(0x2c01),
            }),
            attestation: Some("verified"),
            case: CaseState::Established,
            case_sessions: 1,
            case_ms: Some(2100),
            ..Status::new()
        };
        let mut s = String::new();
        st.write_json(&mut s).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["fabric"]["fabric_id"], "1122334455667788");
        assert_eq!(v["device"]["node_id"], "0000000000000002");
        assert_eq!(v["device"]["address"], "fd11:2233::1");
        assert_eq!(v["device"]["rloc16"], "0x2c01");
        assert_eq!(v["attestation"], "verified");
        assert_eq!(v["case_ms"], 2100);
        assert!(v["join_ms"].is_null());
    }

    #[test]
    fn mrp_txt_is_parsed_and_junk_skipped() {
        let mut txt = std::vec::Vec::new();
        for e in ["SII=5000", "SAI=300", "T=0", "SAT=4000", "SAI=x"] {
            txt.push(e.len() as u8);
            txt.extend_from_slice(e.as_bytes());
        }
        // "SAI=x" does not parse: the earlier value is replaced by None.
        assert_eq!(parse_mrp_txt(&txt), (Some(5000), None, Some(4000)));
        assert_eq!(parse_mrp_txt(&[]), (None, None, None));
        // A length running past the end stops the parse without panicking.
        assert_eq!(parse_mrp_txt(&[8, b'S', b'I', b'I', b'=', b'1']), (None, None, None));
        let mut t2 = std::vec![8u8];
        t2.extend_from_slice(b"SII=1000");
        t2.push(200);
        assert_eq!(parse_mrp_txt(&t2), (Some(1000), None, None));
    }

    #[test]
    fn instance_name_is_upper_case_hex() {
        assert_eq!(operational_instance(0x87E1_B004_E235_A130, 0x8FC7_7724_01CD_0696).as_str(), "87E1B004E235A130-8FC7772401CD0696");
    }
}
