//! State of a BLE pairing attempt (stage R3), as shown in `/health`.
//!
//! An attempt goes scan → connect → BTP → PASE → read, and ends `done` or `failed`.
//! Nothing secret is part of it: no setup code, no passcode, no session key. The
//! discriminator is public (it is advertised).

use core::fmt::{self, Write};

use crate::health::write_json_str;

/// Where an attempt stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Stage {
    /// No attempt since boot.
    #[default]
    Idle,
    /// Scanning for the advertisement.
    Scanning,
    /// Connecting to the device.
    Connecting,
    /// GATT discovery, BTP handshake.
    Btp,
    /// PASE (PBKDF2 parameters, SPAKE2+).
    Pase,
    /// Reading one attribute over the PASE session.
    Reading,
    /// Commissioning over the PASE session (stage R4; details in `commissioning`).
    Commissioning,
    /// The attempt ended with the attribute read.
    Done,
    /// The attempt ended with an error; BLE was released.
    Failed,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Idle => "idle",
            Stage::Scanning => "scanning",
            Stage::Connecting => "connecting",
            Stage::Btp => "btp",
            Stage::Pase => "pase",
            Stage::Reading => "reading",
            Stage::Commissioning => "commissioning",
            Stage::Done => "done",
            Stage::Failed => "failed",
        }
    }

    /// Whether an attempt is running.
    pub fn is_active(self) -> bool {
        !matches!(self, Stage::Idle | Stage::Done | Stage::Failed)
    }
}

/// Why an attempt failed. Each variant leaves BLE released.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Failure {
    /// No matching advertisement within the scan window.
    NotFound,
    /// The connection did not complete in time.
    ConnectTimeout,
    /// The link dropped (device out of range, powered off, supervision timeout).
    Disconnected,
    /// The GATT service or one of its characteristics is missing.
    Gatt,
    /// The BTP handshake failed or timed out.
    Btp,
    /// PASE was refused by the device (wrong passcode, or commissioning window closed).
    PaseRefused,
    /// PASE did not complete in time (lost message, silent device).
    PaseTimeout,
    /// The read failed or returned no value.
    Read,
    /// Ended by the `abort` console command.
    Aborted,
    /// Commissioning failed (stage R4; the cause is in `commissioning`).
    Commissioning,
    /// Any other error of the stack.
    Internal,
}

impl Failure {
    pub fn as_str(self) -> &'static str {
        match self {
            Failure::NotFound => "not_found",
            Failure::ConnectTimeout => "connect_timeout",
            Failure::Disconnected => "disconnected",
            Failure::Gatt => "gatt",
            Failure::Btp => "btp",
            Failure::PaseRefused => "pase_refused",
            Failure::PaseTimeout => "pase_timeout",
            Failure::Read => "read",
            Failure::Aborted => "aborted",
            Failure::Commissioning => "commissioning",
            Failure::Internal => "internal",
        }
    }
}

impl Default for Status<'_> {
    fn default() -> Self {
        Self::new()
    }
}

/// What `/health` shows of the pairing attempts since boot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status<'a> {
    pub stage: Stage,
    /// Attempts started since boot.
    pub attempts: u32,
    /// Cause of the last failure, if the last attempt failed.
    pub failure: Option<Failure>,
    /// From the advertisement of the device paired with.
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    pub discriminator: Option<u16>,
    /// ATT MTU of the connection.
    pub att_mtu: Option<u16>,
    /// BTP segment size and receive window agreed in the handshake.
    pub btp_segment: Option<u16>,
    pub btp_window: Option<u8>,
    /// Durations of the last attempt, in milliseconds.
    pub scan_ms: Option<u32>,
    pub pase_ms: Option<u32>,
    pub pbkdf_ms: Option<u32>,
    pub spake_ms: Option<u32>,
    /// The attribute read over PASE (Basic Information `VendorName`).
    pub vendor_name: Option<&'a str>,
}

impl Status<'_> {
    /// No attempt yet (usable in a `static`).
    pub const fn new() -> Self {
        Status {
            stage: Stage::Idle,
            attempts: 0,
            failure: None,
            vendor_id: None,
            product_id: None,
            discriminator: None,
            att_mtu: None,
            btp_segment: None,
            btp_window: None,
            scan_ms: None,
            pase_ms: None,
            pbkdf_ms: None,
            spake_ms: None,
            vendor_name: None,
        }
    }

    /// Writes the JSON object (no surrounding key).
    pub fn write_json<W: Write>(&self, out: &mut W) -> fmt::Result {
        out.write_str("{\"stage\":")?;
        write_json_str(out, self.stage.as_str())?;
        write!(out, ",\"attempts\":{}", self.attempts)?;
        out.write_str(",\"failure\":")?;
        match self.failure {
            Some(f) => write_json_str(out, f.as_str())?,
            None => out.write_str("null")?,
        }
        write_opt(out, "vendor_id", self.vendor_id)?;
        write_opt(out, "product_id", self.product_id)?;
        write_opt(out, "discriminator", self.discriminator)?;
        write_opt(out, "att_mtu", self.att_mtu)?;
        write_opt(out, "btp_segment", self.btp_segment)?;
        write_opt(out, "btp_window", self.btp_window)?;
        write_opt(out, "scan_ms", self.scan_ms)?;
        write_opt(out, "pase_ms", self.pase_ms)?;
        write_opt(out, "pbkdf_ms", self.pbkdf_ms)?;
        write_opt(out, "spake_ms", self.spake_ms)?;
        out.write_str(",\"vendor_name\":")?;
        match self.vendor_name {
            Some(v) => write_json_str(out, v)?,
            None => out.write_str("null")?,
        }
        out.write_char('}')
    }
}

fn write_opt<W: Write, T: fmt::Display>(out: &mut W, key: &str, v: Option<T>) -> fmt::Result {
    write!(out, ",\"{key}\":")?;
    match v {
        Some(v) => write!(out, "{v}"),
        None => out.write_str("null"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::string::String;

    #[test]
    fn idle_status_is_all_null() {
        let mut s = String::new();
        Status::default().write_json(&mut s).unwrap();
        assert_eq!(
            s,
            "{\"stage\":\"idle\",\"attempts\":0,\"failure\":null,\"vendor_id\":null,\"product_id\":null,\
             \"discriminator\":null,\"att_mtu\":null,\"btp_segment\":null,\"btp_window\":null,\
             \"scan_ms\":null,\"pase_ms\":null,\"pbkdf_ms\":null,\"spake_ms\":null,\"vendor_name\":null}"
        );
    }

    #[test]
    fn done_status_carries_values_and_escapes_the_name() {
        let st = Status {
            stage: Stage::Done,
            attempts: 2,
            failure: None,
            vendor_id: Some(0x117C),
            product_id: Some(0x3001),
            discriminator: Some(3840),
            att_mtu: Some(247),
            btp_segment: Some(244),
            btp_window: Some(6),
            scan_ms: Some(1200),
            pase_ms: Some(900),
            pbkdf_ms: Some(30),
            spake_ms: Some(400),
            vendor_name: Some("IKEA \"of\" Sweden"),
        };
        let mut s = String::new();
        st.write_json(&mut s).unwrap();
        assert!(s.starts_with("{\"stage\":\"done\",\"attempts\":2,\"failure\":null,\"vendor_id\":4476,"));
        assert!(s.contains("\"btp_window\":6,"));
        assert!(s.ends_with("\"vendor_name\":\"IKEA \\\"of\\\" Sweden\"}"));
    }

    #[test]
    fn failure_is_named() {
        let st = Status { stage: Stage::Failed, attempts: 1, failure: Some(Failure::PaseRefused), ..Default::default() };
        let mut s = String::new();
        st.write_json(&mut s).unwrap();
        assert!(s.starts_with("{\"stage\":\"failed\",\"attempts\":1,\"failure\":\"pase_refused\","));
        assert!(Stage::Pase.is_active());
        assert!(!Stage::Failed.is_active());
    }
}
