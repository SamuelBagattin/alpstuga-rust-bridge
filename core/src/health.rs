//! The `/health` document: what the firmware reports about itself over HTTP.
//!
//! The JSON is written by hand into a caller-provided buffer: no allocation, no serde,
//! so the same code runs in the firmware and in the host tests, and the output is
//! deterministic (field order fixed, addresses in their canonical text form).
//!
//! Example (formatted here; the firmware writes it on one line):
//!
//! ```json
//! {"status":"ok","version":"0.1.0","git":"0123456789","stage":"R1","uptime_s":42,
//!  "link":{"up":true,"speed_mbps":100,"full_duplex":true,"transitions":0},
//!  "mac":"7c:4f:ad:12:34:59",
//!  "ipv4":{"address":"192.0.2.10","prefix_len":24,"gateway":"192.0.2.1"},
//!  "ipv6":["fe80::7e4f:adff:fe12:3459/64"],
//!  "thread":{"role":"leader","channel":25,"pan_id":"0x1234","ext_pan_id":"0102030405060708",
//!   "network_name":"alpstuga-bridge","dataset_fingerprint":"0011223344556677",
//!   "rloc16":"0x5c00","partition_id":305419896,"srp_server":"running",
//!   "rcp":"openthread-esp32/7101770d-a98813b; esp32h2"}}
//! ```
//!
//! `thread` is `null` until OpenThread runs. It never carries the network key, the PSKc
//! or the dataset TLVs: only fields that are visible on the air anyway, and a short
//! fingerprint of the dataset to compare it across reboots.

use core::fmt::{self, Write};
use core::net::{Ipv4Addr, Ipv6Addr};

use crate::eth::{Duplex, Negotiated};
use crate::thread::{FINGERPRINT_LEN, Role, SrpState, hex};

/// The IPv4 configuration, once DHCP has given a lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv4Status {
    /// Our address.
    pub address: Ipv4Addr,
    /// Prefix length of the subnet.
    pub prefix_len: u8,
    /// Default gateway, if the lease has one.
    pub gateway: Option<Ipv4Addr>,
}

/// An IPv6 address with its prefix length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv6Cidr {
    /// The address.
    pub address: Ipv6Addr,
    /// Prefix length.
    pub prefix_len: u8,
}

/// Size of the buffer the firmware renders `/health` into (the worst case is tested).
pub const MAX_LEN: usize = 2560;
/// Longest RCP version string the firmware keeps (Spinel `NCP_VERSION`).
pub const MAX_RCP_VERSION: usize = 128;

/// The Thread side, once OpenThread runs.
#[derive(Debug, Clone, Copy)]
pub struct ThreadStatus<'a> {
    /// Device role.
    pub role: Role,
    /// Channel of the active dataset.
    pub channel: Option<u16>,
    /// PAN ID of the active dataset.
    pub pan_id: Option<u16>,
    /// Extended PAN ID of the active dataset.
    pub ext_pan_id: Option<[u8; 8]>,
    /// Network name of the active dataset.
    pub network_name: Option<&'a str>,
    /// [`crate::thread::fingerprint`] of the active dataset TLVs.
    pub dataset_fingerprint: Option<[u8; FINGERPRINT_LEN]>,
    /// RLOC16 while attached.
    pub rloc16: Option<u16>,
    /// Partition ID while attached.
    pub partition_id: Option<u32>,
    /// SRP server state.
    pub srp_server: Option<SrpState>,
    /// RCP firmware version (Spinel `NCP_VERSION`).
    pub rcp: Option<&'a str>,
}

impl ThreadStatus<'_> {
    /// Writes the `thread` object.
    pub fn write_json<W: Write>(&self, out: &mut W) -> fmt::Result {
        out.write_str("{\"role\":")?;
        write_json_str(out, self.role.as_str())?;
        out.write_str(",\"channel\":")?;
        write_opt(out, self.channel.map(|c| c as u64))?;
        out.write_str(",\"pan_id\":")?;
        match self.pan_id {
            Some(p) => write!(out, "\"0x{p:04x}\"")?,
            None => out.write_str("null")?,
        }
        out.write_str(",\"ext_pan_id\":")?;
        write_hex_opt(out, self.ext_pan_id.as_ref().map(|x| &x[..]))?;
        out.write_str(",\"network_name\":")?;
        match self.network_name {
            Some(n) => write_json_str(out, n)?,
            None => out.write_str("null")?,
        }
        out.write_str(",\"dataset_fingerprint\":")?;
        write_hex_opt(out, self.dataset_fingerprint.as_ref().map(|x| &x[..]))?;
        out.write_str(",\"rloc16\":")?;
        match self.rloc16 {
            Some(r) => write!(out, "\"0x{r:04x}\"")?,
            None => out.write_str("null")?,
        }
        out.write_str(",\"partition_id\":")?;
        write_opt(out, self.partition_id.map(u64::from))?;
        out.write_str(",\"srp_server\":")?;
        match self.srp_server {
            Some(s) => write_json_str(out, s.as_str())?,
            None => out.write_str("null")?,
        }
        out.write_str(",\"rcp\":")?;
        match self.rcp {
            Some(r) => write_json_str(out, r)?,
            None => out.write_str("null")?,
        }
        out.write_char('}')
    }
}

fn write_opt<W: Write>(out: &mut W, v: Option<u64>) -> fmt::Result {
    match v {
        Some(v) => write!(out, "{v}"),
        None => out.write_str("null"),
    }
}

fn write_hex_opt<W: Write>(out: &mut W, v: Option<&[u8]>) -> fmt::Result {
    match v {
        Some(bytes) => {
            let mut buf = [0u8; 2 * 16];
            out.write_char('"')?;
            for chunk in bytes.chunks(16) {
                out.write_str(hex(chunk, &mut buf))?;
            }
            out.write_char('"')
        }
        None => out.write_str("null"),
    }
}

/// Everything `/health` reports.
#[derive(Debug, Clone, Copy)]
pub struct Health<'a> {
    /// Crate version.
    pub version: &'a str,
    /// Short git revision of the build.
    pub git: &'a str,
    /// Development stage of the firmware (`"R1"`…).
    pub stage: &'a str,
    /// Seconds since boot.
    pub uptime_s: u64,
    /// Negotiated mode while the Ethernet link is up, `None` while it is down.
    pub link: Option<Negotiated>,
    /// Number of up↔down link transitions since boot.
    pub link_transitions: u32,
    /// Our Ethernet MAC address.
    pub mac: [u8; 6],
    /// IPv4 configuration, `None` until DHCP has given a lease.
    pub ipv4: Option<Ipv4Status>,
    /// Our IPv6 addresses (link-local first, then the others), possibly empty.
    pub ipv6: &'a [Ipv6Cidr],
    /// The Thread side, `None` until OpenThread runs.
    pub thread: Option<ThreadStatus<'a>>,
    /// BLE pairing attempts (stage R3), `None` when BLE is down.
    pub pairing: Option<&'a crate::pairing::Status<'a>>,
    /// Unix time from SNTP (stage R4), `None` until the first answer.
    pub time_unix: Option<u64>,
    /// Commissioning and the CASE session (stage R4), `None` when BLE or Matter is down.
    pub commissioning: Option<&'a crate::commissioning::Status>,
}

impl Health<'_> {
    /// Writes the document as one line of JSON.
    pub fn write_json<W: Write>(&self, out: &mut W) -> fmt::Result {
        out.write_str("{\"status\":\"ok\",\"version\":")?;
        write_json_str(out, self.version)?;
        out.write_str(",\"git\":")?;
        write_json_str(out, self.git)?;
        out.write_str(",\"stage\":")?;
        write_json_str(out, self.stage)?;
        write!(out, ",\"uptime_s\":{}", self.uptime_s)?;

        match self.link {
            Some(mode) => write!(
                out,
                ",\"link\":{{\"up\":true,\"speed_mbps\":{},\"full_duplex\":{},\"transitions\":{}}}",
                mode.speed.mbps(),
                mode.duplex == Duplex::Full,
                self.link_transitions
            )?,
            None => write!(
                out,
                ",\"link\":{{\"up\":false,\"speed_mbps\":null,\"full_duplex\":null,\"transitions\":{}}}",
                self.link_transitions
            )?,
        }

        let m = self.mac;
        write!(
            out,
            ",\"mac\":\"{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}\"",
            m[0], m[1], m[2], m[3], m[4], m[5]
        )?;

        match self.ipv4 {
            Some(v4) => {
                write!(out, ",\"ipv4\":{{\"address\":\"{}\",\"prefix_len\":{},\"gateway\":", v4.address, v4.prefix_len)?;
                match v4.gateway {
                    Some(gw) => write!(out, "\"{gw}\"}}")?,
                    None => out.write_str("null}")?,
                }
            }
            None => out.write_str(",\"ipv4\":null")?,
        }

        out.write_str(",\"ipv6\":[")?;
        for (i, a) in self.ipv6.iter().enumerate() {
            if i > 0 {
                out.write_char(',')?;
            }
            write!(out, "\"{}/{}\"", a.address, a.prefix_len)?;
        }
        out.write_str("],\"thread\":")?;
        match &self.thread {
            Some(t) => t.write_json(out)?,
            None => out.write_str("null")?,
        }
        out.write_str(",\"pairing\":")?;
        match self.pairing {
            Some(p) => p.write_json(out)?,
            None => out.write_str("null")?,
        }
        match self.time_unix {
            Some(t) => write!(out, ",\"time\":{{\"synced\":true,\"unix\":{t}}}")?,
            None => out.write_str(",\"time\":{\"synced\":false,\"unix\":null}")?,
        }
        out.write_str(",\"commissioning\":")?;
        match self.commissioning {
            Some(c) => c.write_json(out)?,
            None => out.write_str("null")?,
        }
        out.write_char('}')
    }
}

/// Writes `s` as a JSON string literal (quotes included), escaping what RFC 8259
/// requires: `"`, `\` and control characters.
pub fn write_json_str<W: Write>(out: &mut W, s: &str) -> fmt::Result {
    out.write_char('"')?;
    let mut start = 0;
    for (i, c) in s.char_indices() {
        let escape = match c {
            '"' => Some("\\\""),
            '\\' => Some("\\\\"),
            '\n' => Some("\\n"),
            '\r' => Some("\\r"),
            '\t' => Some("\\t"),
            c if (c as u32) < 0x20 => None,
            _ => continue,
        };
        out.write_str(&s[start..i])?;
        match escape {
            Some(e) => out.write_str(e)?,
            None => write!(out, "\\u{:04x}", c as u32)?,
        }
        start = i + c.len_utf8();
    }
    out.write_str(&s[start..])?;
    out.write_char('"')
}

/// A `fmt::Write` sink over a fixed byte buffer. Writing past the end fails with
/// `fmt::Error` instead of truncating silently.
pub struct FixedBuf<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> FixedBuf<'a> {
    /// An empty sink over `buf`.
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    /// What has been written so far.
    pub fn as_str(&self) -> &str {
        // Only whole `&str`s are ever copied in, so the prefix is valid UTF-8.
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }

    /// Number of bytes written.
    pub fn len(&self) -> usize {
        self.len
    }

    /// `true` if nothing has been written.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Write for FixedBuf<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let end = self.len.checked_add(s.len()).ok_or(fmt::Error)?;
        let dst = self.buf.get_mut(self.len..end).ok_or(fmt::Error)?;
        dst.copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eth::Speed;

    fn sample<'a>(ipv6: &'a [Ipv6Cidr]) -> Health<'a> {
        Health {
            version: "0.1.0",
            git: "0123456789",
            stage: "R1",
            uptime_s: 42,
            link: Some(Negotiated { speed: Speed::Mbps100, duplex: Duplex::Full }),
            link_transitions: 2,
            mac: [0x7c, 0x4f, 0xad, 0x12, 0x34, 0x59],
            ipv4: Some(Ipv4Status {
                address: Ipv4Addr::new(192, 0, 2, 10),
                prefix_len: 24,
                gateway: Some(Ipv4Addr::new(192, 0, 2, 1)),
            }),
            ipv6,
            thread: None,
            pairing: None,
            time_unix: None,
            commissioning: None,
        }
    }

    fn thread_sample() -> ThreadStatus<'static> {
        ThreadStatus {
            role: Role::Leader,
            channel: Some(25),
            pan_id: Some(0x1234),
            ext_pan_id: Some([1, 2, 3, 4, 5, 6, 7, 8]),
            network_name: Some("alpstuga-bridge"),
            dataset_fingerprint: Some([0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77]),
            rloc16: Some(0x5c00),
            partition_id: Some(0x1234_5678),
            srp_server: Some(SrpState::Running),
            rcp: Some("openthread-esp32/7101770d-a98813b; esp32h2"),
        }
    }

    fn render(h: &Health) -> String {
        let mut s = String::new();
        h.write_json(&mut s).unwrap();
        s
    }

    #[test]
    fn full_document_is_exact_and_valid_json() {
        let v6 = [
            Ipv6Cidr { address: "fe80::7e4f:adff:fe12:3459".parse().unwrap(), prefix_len: 64 },
            Ipv6Cidr { address: "2001:db8:1:2:7e4f:adff:fe12:3459".parse().unwrap(), prefix_len: 64 },
        ];
        let s = render(&sample(&v6));
        assert_eq!(
            s,
            r#"{"status":"ok","version":"0.1.0","git":"0123456789","stage":"R1","uptime_s":42,"link":{"up":true,"speed_mbps":100,"full_duplex":true,"transitions":2},"mac":"7c:4f:ad:12:34:59","ipv4":{"address":"192.0.2.10","prefix_len":24,"gateway":"192.0.2.1"},"ipv6":["fe80::7e4f:adff:fe12:3459/64","2001:db8:1:2:7e4f:adff:fe12:3459/64"],"thread":null,"pairing":null,"time":{"synced":false,"unix":null},"commissioning":null}"#
        );
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["ipv6"].as_array().unwrap().len(), 2);
        assert_eq!(v["link"]["speed_mbps"], 100);
    }

    #[test]
    fn pairing_section_is_valid_json() {
        let mut h = sample(&[]);
        let p = crate::pairing::Status {
            stage: crate::pairing::Stage::Done,
            attempts: 1,
            vendor_id: Some(0x117C),
            vendor_name: Some("IKEA of Sweden"),
            ..Default::default()
        };
        h.pairing = Some(&p);
        let s = render(&h);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["pairing"]["stage"], "done");
        assert_eq!(v["pairing"]["vendor_id"], 4476);
        assert_eq!(v["pairing"]["vendor_name"], "IKEA of Sweden");
        assert!(v["pairing"]["failure"].is_null());
    }

    #[test]
    fn thread_section_is_exact_and_valid_json() {
        let mut h = sample(&[]);
        h.thread = Some(thread_sample());
        let s = render(&h);
        assert!(
            s.ends_with(r#""ipv6":[],"thread":{"role":"leader","channel":25,"pan_id":"0x1234","ext_pan_id":"0102030405060708","network_name":"alpstuga-bridge","dataset_fingerprint":"0011223344556677","rloc16":"0x5c00","partition_id":305419896,"srp_server":"running","rcp":"openthread-esp32/7101770d-a98813b; esp32h2"},"pairing":null,"time":{"synced":false,"unix":null},"commissioning":null}"#),
            "{s}"
        );
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["thread"]["role"], "leader");
        assert_eq!(v["thread"]["channel"], 25);
    }

    #[test]
    fn thread_detached_without_dataset() {
        let mut h = sample(&[]);
        h.thread = Some(ThreadStatus {
            role: Role::Detached,
            channel: None,
            pan_id: None,
            ext_pan_id: None,
            network_name: None,
            dataset_fingerprint: None,
            rloc16: None,
            partition_id: None,
            srp_server: None,
            rcp: None,
        });
        let v: serde_json::Value = serde_json::from_str(&render(&h)).unwrap();
        let t = &v["thread"];
        assert_eq!(t["role"], "detached");
        for k in ["channel", "pan_id", "ext_pan_id", "network_name", "dataset_fingerprint", "rloc16", "partition_id", "srp_server", "rcp"] {
            assert!(t[k].is_null(), "{k}");
        }
    }

    #[test]
    fn nothing_configured_yet() {
        let mut h = sample(&[]);
        h.link = None;
        h.ipv4 = None;
        let s = render(&h);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["link"]["up"], false);
        assert!(v["link"]["speed_mbps"].is_null());
        assert!(v["ipv4"].is_null());
        assert_eq!(v["ipv6"], serde_json::json!([]));
        assert_eq!(v["link"]["transitions"], 2);
    }

    #[test]
    fn lease_without_gateway() {
        let mut h = sample(&[]);
        h.ipv4 = Some(Ipv4Status { address: Ipv4Addr::new(10, 0, 0, 2), prefix_len: 8, gateway: None });
        let v: serde_json::Value = serde_json::from_str(&render(&h)).unwrap();
        assert!(v["ipv4"]["gateway"].is_null());
        assert_eq!(v["ipv4"]["prefix_len"], 8);
    }

    #[test]
    fn strings_are_escaped() {
        let mut h = sample(&[]);
        h.git = "a\"b\\c\nd\u{1}é";
        let s = render(&h);
        assert!(s.contains(r#""git":"a\"b\\c\nd\u0001é""#), "{s}");
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["git"], "a\"b\\c\nd\u{1}é");
    }

    #[test]
    fn fixed_buffer_fails_instead_of_truncating() {
        let v6 = [Ipv6Cidr { address: Ipv6Addr::LOCALHOST, prefix_len: 128 }];
        let h = sample(&v6);
        let expected = render(&h);

        let mut big = [0u8; 512];
        let mut out = FixedBuf::new(&mut big);
        h.write_json(&mut out).unwrap();
        assert_eq!(out.as_str(), expected);
        assert_eq!(out.len(), expected.len());

        let mut small = [0u8; 64];
        let mut out = FixedBuf::new(&mut small);
        assert!(h.write_json(&mut out).is_err());
        assert!(out.len() <= 64);
    }

    #[test]
    fn worst_case_fits_the_firmware_buffer() {
        // The firmware renders into 2.5 KiB; 8 IPv6 addresses of maximal text length
        // (39 characters), the Thread section with a maximal name and a long RCP
        // version, plus everything else must fit.
        let max = Ipv6Cidr {
            address: "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff".parse().unwrap(),
            prefix_len: 128,
        };
        let v6 = [max; 8];
        let mut h = sample(&v6);
        h.uptime_s = u64::MAX;
        h.link_transitions = u32::MAX;
        h.git = "0123456789abcdef-dirty";
        let mut t = thread_sample();
        t.network_name = Some("\"\"\"\"\"\"\"\"\"\"\"\"\"\"\"\"");
        t.partition_id = Some(u32::MAX);
        let rcp = "x".repeat(MAX_RCP_VERSION);
        t.rcp = Some(&rcp);
        h.thread = Some(t);
        let name = "\"".repeat(32);
        let p = crate::pairing::Status {
            stage: crate::pairing::Stage::Connecting,
            attempts: u32::MAX,
            failure: Some(crate::pairing::Failure::ConnectTimeout),
            vendor_id: Some(u16::MAX),
            product_id: Some(u16::MAX),
            discriminator: Some(u16::MAX),
            att_mtu: Some(u16::MAX),
            btp_segment: Some(u16::MAX),
            btp_window: Some(u8::MAX),
            scan_ms: Some(u32::MAX),
            pase_ms: Some(u32::MAX),
            pbkdf_ms: Some(u32::MAX),
            spake_ms: Some(u32::MAX),
            vendor_name: Some(&name),
        };
        h.pairing = Some(&p);
        h.time_unix = Some(u64::MAX);
        let c = crate::commissioning::Status {
            stage: crate::commissioning::Stage::ThreadNetwork,
            failure: Some(crate::commissioning::Failure::AttestationExchange),
            fabric: Some(crate::commissioning::FabricInfo {
                fabric_id: u64::MAX,
                compressed_fabric_id: u64::MAX,
                node_id: u64::MAX,
                fabric_index: u8::MAX,
            }),
            device: Some(crate::commissioning::DeviceInfo {
                node_id: u64::MAX,
                vendor_id: u16::MAX,
                product_id: u16::MAX,
                address: Some([0xff; 16]),
                rloc16: Some(u16::MAX),
            }),
            attestation: Some("attestation_signature"),
            case: crate::commissioning::CaseState::Establishing,
            case_sessions: u32::MAX,
            attestation_ms: Some(u32::MAX),
            join_ms: Some(u32::MAX),
            case_ms: Some(u32::MAX),
            case_cpu_ms: Some(u32::MAX),
            case_block_ms: Some(u32::MAX),
        };
        h.commissioning = Some(&c);
        let mut buf = [0u8; MAX_LEN];
        let mut out = FixedBuf::new(&mut buf);
        h.write_json(&mut out).unwrap();
        assert!(out.len() < MAX_LEN, "{}", out.len());
    }
}
