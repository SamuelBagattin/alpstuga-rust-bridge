//! `GET /api/v1/measurements` (stage R6): the latest value of each quantity, with its
//! unit, age and staleness, and the state of the subscription, as one line of JSON.
//!
//! Written by hand into a caller-provided sink, like `/health`: no allocation, fixed
//! field order. Example (formatted here; the firmware writes it on one line):
//!
//! ```json
//! {"subscription":{"state":"established","since_s":600,"subscription_id":7,
//!   "max_interval_s":180,"retries":0,"last_failure":null,"next_attempt_in_s":null,
//!   "last_report_age_s":12},
//!  "warming_up":false,
//!  "measurements":{
//!   "temperature":{"value":19.46,"unit":"celsius","age_s":12,"stale":false,"error":null},
//!   "relative_humidity":{"value":61.9,"unit":"percent","age_s":12,"stale":false,"error":null},
//!   "co2":{"value":415,"unit":"ppm","age_s":12,"stale":false,"error":null},
//!   "pm25":{"value":8,"unit":"ug/m3","age_s":12,"stale":false,"error":null},
//!   "air_quality":{"value":1,"label":"good","unit":null,"age_s":12,"stale":false,"error":null}}}
//! ```
//!
//! Unlike `/metrics`, every value is shown, flagged rather than hidden:
//! - `value` is `null` when the device reported null (unknown) or never reported it;
//!   `age_s` is `null` only in the second case;
//! - `age_s` counts from the last report that contained the value or confirmed it;
//! - `stale` is true past max interval + 30 s without confirmation;
//! - `warming_up` is true during the minute after a (re)subscription or a device restart,
//!   when values are not trusted yet (and absent from `/metrics`);
//! - `error` is the Interaction Model status of the last report for the path (`"0x86"`),
//!   the last good value being kept in `value`;
//! - concentrations are in the unit the device declared (`unit` is `null` until its
//!   `MeasurementUnit` is known).

use core::fmt::{self, Write};

use crate::health::write_json_str;
use crate::store::{Quantity, Reading, Snapshot, Value, air_quality_label};
use crate::subscription::Status;

/// `Content-Type` of the response.
pub const CONTENT_TYPE: &str = "application/json";
/// A buffer of this size always holds the document (the worst case is tested).
pub const MAX_LEN: usize = 1024;

/// Everything the document shows.
#[derive(Clone, Copy, Debug)]
pub struct Measurements<'a> {
    /// The store, as of the request.
    pub snapshot: &'a Snapshot,
    /// The subscription, as of the request.
    pub subscription: &'a Status,
}

impl Measurements<'_> {
    /// Writes the document as one line of JSON.
    pub fn write_json<W: Write>(&self, out: &mut W) -> fmt::Result {
        let s = self.subscription;
        out.write_str("{\"subscription\":{\"state\":")?;
        write_json_str(out, s.state.as_str())?;
        write!(out, ",\"since_s\":{}", s.since_ms / 1000)?;
        out.write_str(",\"subscription_id\":")?;
        write_opt(out, s.subscription_id.map(u64::from))?;
        out.write_str(",\"max_interval_s\":")?;
        write_opt(out, s.max_interval_s.map(u64::from))?;
        write!(out, ",\"retries\":{},\"last_failure\":", s.retries)?;
        match s.last_failure {
            Some(f) => write_json_str(out, f.as_str())?,
            None => out.write_str("null")?,
        }
        out.write_str(",\"next_attempt_in_s\":")?;
        write_opt(out, s.next_attempt_in_ms.map(|ms| ms / 1000))?;
        out.write_str(",\"last_report_age_s\":")?;
        write_opt(out, s.last_report_age_ms.map(|ms| ms / 1000))?;
        write!(out, "}},\"warming_up\":{},\"measurements\":{{", self.snapshot.warming_up)?;
        for (i, q) in Quantity::ALL.iter().enumerate() {
            if i > 0 {
                out.write_char(',')?;
            }
            write_json_str(out, q.as_str())?;
            out.write_char(':')?;
            write_reading(out, self.snapshot.get(*q))?;
        }
        out.write_str("}}")
    }
}

fn write_reading<W: Write>(out: &mut W, r: &Reading) -> fmt::Result {
    out.write_str("{\"value\":")?;
    match r.value {
        Some(v) => v.write_number(out)?,
        None => out.write_str("null")?,
    }
    if r.quantity == Quantity::AirQuality {
        out.write_str(",\"label\":")?;
        match r.value {
            Some(Value::AirQuality(a)) => match air_quality_label(a) {
                Some(l) => write_json_str(out, l)?,
                None => out.write_str("null")?,
            },
            _ => out.write_str("null")?,
        }
    }
    out.write_str(",\"unit\":")?;
    match r.unit.as_str() {
        Some(u) => write_json_str(out, u)?,
        None => out.write_str("null")?,
    }
    out.write_str(",\"age_s\":")?;
    write_opt(out, r.age_ms.map(|ms| ms / 1000))?;
    write!(out, ",\"stale\":{},\"error\":", r.stale)?;
    match r.error {
        Some(e) => write!(out, "\"0x{e:02x}\"")?,
        None => out.write_str("null")?,
    }
    out.write_char('}')
}

fn write_opt<W: Write>(out: &mut W, v: Option<u64>) -> fmt::Result {
    match v {
        Some(v) => write!(out, "{v}"),
        None => out.write_str("null"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::FixedBuf;
    use crate::store::{ATTR_MEASURED_VALUE, ATTR_MEASUREMENT_UNIT, RawValue, Store, cluster};
    use crate::subscription::{Event, Subscription};

    fn render(snapshot: &Snapshot, subscription: &Status) -> String {
        let mut s = String::new();
        Measurements { snapshot, subscription }.write_json(&mut s).unwrap();
        s
    }

    /// A store and a subscription driven the way the firmware does, through the real
    /// state machine: subscribed at 1 s with 180 s, then a report at `report_ms`.
    fn live(report_ms: u64) -> (Store, Subscription) {
        let mut sub = Subscription::default();
        let mut store = Store::new();
        let mut rng = || 0u32;
        sub.handle(0, Event::Start, &mut rng);
        sub.handle(500, Event::CaseEstablished, &mut rng);
        let priming = [
            (cluster::TEMPERATURE, ATTR_MEASURED_VALUE, RawValue::Int(1946)),
            (cluster::RELATIVE_HUMIDITY, ATTR_MEASURED_VALUE, RawValue::Int(6190)),
            (cluster::CO2, ATTR_MEASUREMENT_UNIT, RawValue::Int(0)),
            (cluster::CO2, ATTR_MEASURED_VALUE, RawValue::Float(415.0)),
            (cluster::PM25, ATTR_MEASUREMENT_UNIT, RawValue::Int(4)),
            (cluster::PM25, ATTR_MEASURED_VALUE, RawValue::Float(8.0)),
            (cluster::AIR_QUALITY, ATTR_MEASURED_VALUE, RawValue::Int(1)),
        ];
        for (c, a, v) in priming {
            store.apply(c, a, v, 900);
        }
        let acts = sub.handle(1_000, Event::SubscribeEstablished { subscription_id: 7, max_interval_s: 180 }, &mut rng);
        assert!(acts.as_slice().contains(&crate::subscription::Action::StoreEstablished { max_interval_s: 180 }));
        store.subscription_established(1_000, 180);
        sub.handle(report_ms, Event::Report { subscription_id: 7 }, &mut rng);
        store.confirm(report_ms);
        (store, sub)
    }

    #[test]
    fn established_document_is_exact_and_valid_json() {
        let (store, sub) = live(589_000);
        let now = 601_000;
        let s = render(&store.snapshot(now), &sub.status(now));
        assert_eq!(
            s,
            r#"{"subscription":{"state":"established","since_s":600,"subscription_id":7,"max_interval_s":180,"retries":0,"last_failure":null,"next_attempt_in_s":null,"last_report_age_s":12},"warming_up":false,"measurements":{"temperature":{"value":19.46,"unit":"celsius","age_s":12,"stale":false,"error":null},"relative_humidity":{"value":61.9,"unit":"percent","age_s":12,"stale":false,"error":null},"co2":{"value":415,"unit":"ppm","age_s":12,"stale":false,"error":null},"pm25":{"value":8,"unit":"ug/m3","age_s":12,"stale":false,"error":null},"air_quality":{"value":1,"label":"good","unit":null,"age_s":12,"stale":false,"error":null}}}"#
        );
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["measurements"]["temperature"]["value"], 19.46);
        assert_eq!(v["measurements"]["co2"]["value"], 415);
    }

    #[test]
    fn before_anything() {
        let store = Store::new();
        let sub = Subscription::default();
        let s = render(&store.snapshot(5_000), &sub.status(5_000));
        assert_eq!(
            s,
            r#"{"subscription":{"state":"idle","since_s":5,"subscription_id":null,"max_interval_s":null,"retries":0,"last_failure":null,"next_attempt_in_s":null,"last_report_age_s":null},"warming_up":true,"measurements":{"temperature":{"value":null,"unit":"celsius","age_s":null,"stale":false,"error":null},"relative_humidity":{"value":null,"unit":"percent","age_s":null,"stale":false,"error":null},"co2":{"value":null,"unit":null,"age_s":null,"stale":false,"error":null},"pm25":{"value":null,"unit":null,"age_s":null,"stale":false,"error":null},"air_quality":{"value":null,"label":null,"unit":null,"age_s":null,"stale":false,"error":null}}}"#
        );
        serde_json::from_str::<serde_json::Value>(&s).unwrap();
    }

    #[test]
    fn stale_values_are_flagged_and_lost_state_shown() {
        let (store, mut sub) = live(1_000);
        let mut rng = || u32::MAX;
        // Reports stop: stale at 211 s, lost at 254 s, retry 5 s later at most.
        let acts = sub.handle(254_000, Event::TimerFired { token: 4 }, &mut rng);
        assert!(!acts.is_empty());
        let now = 255_000;
        let v: serde_json::Value = serde_json::from_str(&render(&store.snapshot(now), &sub.status(now))).unwrap();
        assert_eq!(v["subscription"]["state"], "lost");
        assert_eq!(v["subscription"]["last_failure"], "liveness_timeout");
        assert_eq!(v["subscription"]["retries"], 1);
        assert_eq!(v["subscription"]["next_attempt_in_s"], 3, "4.999 s, floored");
        assert_eq!(v["subscription"]["subscription_id"], 7, "kept while lost");
        for q in Quantity::ALL {
            let m = &v["measurements"][q.as_str()];
            assert_eq!(m["stale"], true, "{q:?}");
            assert_eq!(m["age_s"], 254, "{q:?}");
            assert!(!m["value"].is_null(), "the last value stays visible: {q:?}");
        }
    }

    #[test]
    fn null_error_and_unknown_unit() {
        let (mut store, sub) = live(1_000);
        assert!(!store.warming_up(100_000));
        store.apply(cluster::TEMPERATURE, ATTR_MEASURED_VALUE, RawValue::Null, 100_000);
        store.apply(cluster::PM25, ATTR_MEASURED_VALUE, RawValue::Status(0x86), 100_000);
        store.apply(cluster::CO2, ATTR_MEASUREMENT_UNIT, RawValue::Int(42), 100_000); // unknown unit
        let s = render(&store.snapshot(101_000), &sub.status(101_000));
        assert!(s.contains(r#""temperature":{"value":null,"unit":"celsius","age_s":1,"stale":false,"error":null}"#), "{s}");
        assert!(s.contains(r#""pm25":{"value":8,"unit":"ug/m3","age_s":100,"stale":false,"error":"0x86"}"#), "{s}");
        assert!(s.contains(r#""co2":{"value":415,"unit":null,"#), "{s}");
        assert!(s.contains(r#""warming_up":true"#), "a MeasurementUnit restarted the warm-up: {s}");
        serde_json::from_str::<serde_json::Value>(&s).unwrap();
    }

    #[test]
    fn air_quality_unknown_keeps_its_label() {
        let (mut store, sub) = live(1_000);
        store.apply(cluster::AIR_QUALITY, ATTR_MEASURED_VALUE, RawValue::Int(0), 1_000);
        let s = render(&store.snapshot(1_000), &sub.status(1_000));
        assert!(s.contains(r#""air_quality":{"value":0,"label":"unknown","unit":null"#), "{s}");
    }

    #[test]
    fn worst_case_fits_and_small_buffer_fails() {
        let mut store = Store::new();
        store.apply(cluster::TEMPERATURE, ATTR_MEASURED_VALUE, RawValue::Int(-27315), 0);
        store.apply(cluster::RELATIVE_HUMIDITY, ATTR_MEASURED_VALUE, RawValue::Int(9999), 0);
        store.apply(cluster::CO2, ATTR_MEASUREMENT_UNIT, RawValue::Int(6), 0);
        store.apply(cluster::CO2, ATTR_MEASURED_VALUE, RawValue::Float(f32::MAX), 0);
        store.apply(cluster::PM25, ATTR_MEASUREMENT_UNIT, RawValue::Int(6), 0);
        store.apply(cluster::PM25, ATTR_MEASURED_VALUE, RawValue::Float(f32::MIN_POSITIVE), 0);
        store.apply(cluster::AIR_QUALITY, ATTR_MEASURED_VALUE, RawValue::Int(6), 0);
        for q in Quantity::ALL {
            store.apply(q.cluster(), ATTR_MEASURED_VALUE, RawValue::Status(0xff), 0);
        }
        let snap = store.snapshot(u64::MAX);
        let status = Status {
            state: crate::subscription::State::Established,
            since_ms: u64::MAX,
            subscription_id: Some(u32::MAX),
            max_interval_s: Some(u16::MAX),
            retries: u32::MAX,
            last_failure: Some(crate::subscription::Failure::SubscribeFailed),
            next_attempt_in_ms: Some(u64::MAX),
            last_report_age_ms: Some(u64::MAX),
            established_count: u32::MAX,
            lost_count: u32::MAX,
        };
        let doc = Measurements { snapshot: &snap, subscription: &status };
        let mut buf = [0u8; MAX_LEN];
        let mut out = FixedBuf::new(&mut buf);
        doc.write_json(&mut out).unwrap();
        assert!(out.len() < MAX_LEN, "{}", out.len());
        serde_json::from_str::<serde_json::Value>(out.as_str()).unwrap();
        let mut small = [0u8; 100];
        assert!(doc.write_json(&mut FixedBuf::new(&mut small)).is_err());
    }
}
