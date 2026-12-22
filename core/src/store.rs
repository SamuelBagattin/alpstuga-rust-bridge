//! The measurement store (stage R5): the last value of each quantity the ALPSTUGA
//! reports, with its unit, its age, and whether it can be trusted.
//!
//! The subscription glue decodes each reported attribute from TLV into a [`RawValue`]
//! and calls [`Store::apply`]; the encoders of stage R6 read a [`Snapshot`]. The store
//! never reads a clock: every call takes the monotonic milliseconds since boot (64 bits,
//! so it never wraps).
//!
//! Quantities and their Matter types (Matter 1.4, chapter 2 "Measurement and Sensing"),
//! all on endpoint 1 of the ALPSTUGA:
//! - Temperature Measurement `0x0402`, `MeasuredValue`: nullable int16, hundredths of °C;
//! - Relative Humidity Measurement `0x0405`, `MeasuredValue`: nullable uint16, hundredths
//!   of a percent (0..10000);
//! - Concentration Measurement, CO₂ `0x040D` and PM2.5 `0x042A`, `MeasuredValue`:
//!   nullable single-precision float, in the unit given by the cluster's own
//!   `MeasurementUnit` (`0x0008`), which is read from the device, never assumed;
//! - Air Quality `0x005B`, `AirQuality` (attribute `0x0000`): enum 0 (unknown) to 6
//!   (extremely poor), not nullable.
//!
//! Rules, measured on the real device with the C firmware:
//! - **null is unknown**, never 0. A value out of range or of the wrong type is rejected
//!   and changes nothing (not even the timestamp).
//! - **Staleness.** A subscription reports at least once per negotiated max interval,
//!   even when nothing changed (an empty keep-alive). A value is stale when nothing
//!   confirmed it — a report containing it, or any report of the live subscription,
//!   empty keep-alives included ([`Store::confirm`]) — for max interval + 30 s (210 s
//!   for the ALPSTUGA's 180 s). A value never received is absent, not stale.
//! - **Warm-up.** The ALPSTUGA's first values after it starts are off (+1.1 °C; 821 ppm,
//!   then 476 ppm a minute later). Nothing is published during the minute that follows
//!   an (re)established subscription. `MeasurementUnit` never changes, so the device only
//!   sends it in a full report: received outside the initial priming, it means the device
//!   restarted (and resumed the subscription by itself), and starts a new warm-up.

use core::fmt::{self, Write};

/// The ALPSTUGA's endpoint that carries the measurement clusters.
pub const ENDPOINT: u16 = 1;

/// Cluster IDs of the measured quantities.
pub mod cluster {
    /// Air Quality.
    pub const AIR_QUALITY: u32 = 0x005B;
    /// Temperature Measurement.
    pub const TEMPERATURE: u32 = 0x0402;
    /// Relative Humidity Measurement.
    pub const RELATIVE_HUMIDITY: u32 = 0x0405;
    /// Carbon Dioxide Concentration Measurement.
    pub const CO2: u32 = 0x040D;
    /// PM2.5 Concentration Measurement.
    pub const PM25: u32 = 0x042A;
}

/// `MeasuredValue` of the measurement clusters (and `AirQuality` of cluster `0x005B`).
pub const ATTR_MEASURED_VALUE: u32 = 0x0000;
/// `MeasurementUnit` of the concentration clusters.
pub const ATTR_MEASUREMENT_UNIT: u32 = 0x0008;

/// The attribute paths (cluster, attribute) of the one subscription, on [`ENDPOINT`].
pub const SUBSCRIBED_PATHS: [(u32, u32); 7] = [
    (cluster::TEMPERATURE, ATTR_MEASURED_VALUE),
    (cluster::RELATIVE_HUMIDITY, ATTR_MEASURED_VALUE),
    (cluster::CO2, ATTR_MEASURED_VALUE),
    (cluster::CO2, ATTR_MEASUREMENT_UNIT),
    (cluster::PM25, ATTR_MEASURED_VALUE),
    (cluster::PM25, ATTR_MEASUREMENT_UNIT),
    (cluster::AIR_QUALITY, ATTR_MEASURED_VALUE),
];

/// Added to the negotiated max interval before a value is stale. It covers a report's
/// trip over Thread and its MRP retransmissions (a few seconds), with room to spare.
pub const STALE_MARGIN_MS: u64 = 30_000;
/// Nothing is published for this long after a subscription is (re)established.
pub const WARMUP_MS: u64 = 60_000;

/// A measured quantity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Quantity {
    /// Temperature, °C.
    Temperature,
    /// Relative humidity, %.
    RelativeHumidity,
    /// CO₂ concentration, in the device's unit.
    Co2,
    /// PM2.5 concentration, in the device's unit.
    Pm25,
    /// Air quality, `AirQualityEnum`.
    AirQuality,
}

impl Quantity {
    /// Number of quantities.
    pub const COUNT: usize = 5;
    /// Every quantity, in a fixed order (the order of the encoders' output).
    pub const ALL: [Quantity; Self::COUNT] =
        [Quantity::Temperature, Quantity::RelativeHumidity, Quantity::Co2, Quantity::Pm25, Quantity::AirQuality];

    /// Position in [`Quantity::ALL`].
    pub const fn index(self) -> usize {
        match self {
            Quantity::Temperature => 0,
            Quantity::RelativeHumidity => 1,
            Quantity::Co2 => 2,
            Quantity::Pm25 => 3,
            Quantity::AirQuality => 4,
        }
    }

    /// Bit of this quantity in a [`Transitions`] mask.
    pub const fn bit(self) -> u8 {
        1 << self.index()
    }

    /// The cluster that measures it.
    pub const fn cluster(self) -> u32 {
        match self {
            Quantity::Temperature => cluster::TEMPERATURE,
            Quantity::RelativeHumidity => cluster::RELATIVE_HUMIDITY,
            Quantity::Co2 => cluster::CO2,
            Quantity::Pm25 => cluster::PM25,
            Quantity::AirQuality => cluster::AIR_QUALITY,
        }
    }

    /// The quantity whose measured value lives at this path, if any.
    pub const fn from_path(cluster: u32, attribute: u32) -> Option<Self> {
        if attribute != ATTR_MEASURED_VALUE {
            return None;
        }
        match cluster {
            cluster::TEMPERATURE => Some(Quantity::Temperature),
            cluster::RELATIVE_HUMIDITY => Some(Quantity::RelativeHumidity),
            cluster::CO2 => Some(Quantity::Co2),
            cluster::PM25 => Some(Quantity::Pm25),
            cluster::AIR_QUALITY => Some(Quantity::AirQuality),
            _ => None,
        }
    }

    /// Key in the JSON document and in logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Quantity::Temperature => "temperature",
            Quantity::RelativeHumidity => "relative_humidity",
            Quantity::Co2 => "co2",
            Quantity::Pm25 => "pm25",
            Quantity::AirQuality => "air_quality",
        }
    }
}

/// Unit of a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Unit {
    /// Not read yet, or a `MeasurementUnit` this crate does not know.
    Unknown,
    /// Parts per million.
    Ppm,
    /// Parts per billion.
    Ppb,
    /// Parts per trillion.
    Ppt,
    /// Milligrams per cubic metre.
    MgM3,
    /// Micrograms per cubic metre.
    UgM3,
    /// Nanograms per cubic metre.
    NgM3,
    /// Particles per cubic metre.
    ParticlesM3,
    /// Becquerels per cubic metre.
    BqM3,
    /// Degrees Celsius.
    Celsius,
    /// Percent (relative humidity).
    Percent,
    /// No unit: the value is an `AirQualityEnum`.
    AirQualityEnum,
}

impl Unit {
    /// `MeasurementUnitEnum` (0..=7) → unit; [`Unit::Unknown`] for anything else.
    pub const fn from_matter(measurement_unit: i64) -> Self {
        match measurement_unit {
            0 => Unit::Ppm,
            1 => Unit::Ppb,
            2 => Unit::Ppt,
            3 => Unit::MgM3,
            4 => Unit::UgM3,
            5 => Unit::NgM3,
            6 => Unit::ParticlesM3,
            7 => Unit::BqM3,
            _ => Unit::Unknown,
        }
    }

    /// Text of the unit in the JSON document; `None` when there is none to show
    /// (unknown, or the air quality enum).
    pub const fn as_str(self) -> Option<&'static str> {
        match self {
            Unit::Unknown | Unit::AirQualityEnum => None,
            Unit::Ppm => Some("ppm"),
            Unit::Ppb => Some("ppb"),
            Unit::Ppt => Some("ppt"),
            Unit::MgM3 => Some("mg/m3"),
            Unit::UgM3 => Some("ug/m3"),
            Unit::NgM3 => Some("ng/m3"),
            Unit::ParticlesM3 => Some("particles/m3"),
            Unit::BqM3 => Some("Bq/m3"),
            Unit::Celsius => Some("celsius"),
            Unit::Percent => Some("percent"),
        }
    }
}

/// An attribute as decoded from the report's TLV by the glue, before any check.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum RawValue {
    /// TLV null.
    Null,
    /// Any TLV integer (signed or unsigned, enums included).
    Int(i64),
    /// A TLV float (the glue narrows a TLV double to `f32`: the Matter type is single).
    Float(f32),
    /// An Interaction Model status instead of data for this path (unsupported attribute,
    /// access denied…).
    Status(u8),
}

/// A checked value, in its unit.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Value {
    /// The device reported null: the measurement is unknown.
    Null,
    /// Temperature or relative humidity, in hundredths (exact, no float).
    Hundredths(i32),
    /// A concentration (finite, ≥ 0, never `-0`).
    Float(f32),
    /// `AirQualityEnum`, 0..=6.
    AirQuality(u8),
}

impl Value {
    /// Writes the value as a JSON / Prometheus number, `null` for [`Value::Null`].
    pub fn write_number<W: Write>(&self, out: &mut W) -> fmt::Result {
        match *self {
            Value::Null => out.write_str("null"),
            Value::Hundredths(h) => write_hundredths(out, h),
            Value::Float(f) => write_f32(out, f),
            Value::AirQuality(a) => write!(out, "{a}"),
        }
    }
}

/// Writes a number of hundredths as a decimal number without trailing zeros:
/// 1946 → `19.46`, 6190 → `61.9`, 10000 → `100`, -5 → `-0.05`.
pub fn write_hundredths<W: Write>(out: &mut W, h: i32) -> fmt::Result {
    let neg = h < 0;
    let abs = h.unsigned_abs();
    let (int, frac) = (abs / 100, abs % 100);
    if neg {
        out.write_char('-')?;
    }
    match frac {
        0 => write!(out, "{int}"),
        f if f % 10 == 0 => write!(out, "{int}.{}", f / 10),
        f => write!(out, "{int}.{f:02}"),
    }
}

/// Writes a finite `f32` in its shortest round-trip decimal form (`415`, `8.5`,
/// `0.4127`), which Rust never writes with an exponent: valid in JSON and in the
/// Prometheus text format alike. A non-finite value is refused (the store never holds
/// one).
pub fn write_f32<W: Write>(out: &mut W, f: f32) -> fmt::Result {
    if !f.is_finite() {
        return Err(fmt::Error);
    }
    // `-0` would be valid, but reads oddly: the store never keeps it anyway.
    let f = if f == 0.0 { 0.0 } else { f };
    write!(out, "{f}")
}

/// Label of an `AirQualityEnum` value, `None` outside 0..=6.
pub const fn air_quality_label(v: u8) -> Option<&'static str> {
    match v {
        0 => Some("unknown"),
        1 => Some("good"),
        2 => Some("fair"),
        3 => Some("moderate"),
        4 => Some("poor"),
        5 => Some("very_poor"),
        6 => Some("extremely_poor"),
        _ => None,
    }
}

/// What [`Store::apply`] did with an attribute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Applied {
    /// Not a path of the store.
    Ignored,
    /// Wrong type or out of range: nothing was changed.
    Invalid,
    /// An IM status was recorded for the quantity; its last value is kept.
    Error,
    /// Same value as before; its timestamp was refreshed.
    Unchanged,
    /// A new value (or the first one).
    Changed,
    /// A concentration's `MeasurementUnit` was recorded, and a warm-up started.
    Unit,
}

#[derive(Clone, Copy, Debug)]
struct Slot {
    /// `None` until a valid report (null included).
    value: Option<Value>,
    /// Last report that contained the value, or that confirmed it.
    confirmed_ms: u64,
    /// Last change of value.
    changed_ms: u64,
    /// Reports that contained the value.
    reports: u32,
    /// IM status of the last report for this path, if it was an error.
    error: Option<u8>,
    /// Stale and already reported by [`Store::update_staleness`].
    stale_latched: bool,
}

impl Slot {
    const EMPTY: Slot =
        Slot { value: None, confirmed_ms: 0, changed_ms: 0, reports: 0, error: None, stale_latched: false };
}

/// The last value of each quantity.
#[derive(Clone, Debug)]
pub struct Store {
    slots: [Slot; Quantity::COUNT],
    co2_unit: Unit,
    pm25_unit: Unit,
    max_interval_s: u16,
    stale_after_ms: u64,
    warmup_from_ms: Option<u64>,
    invalid: u32,
}

impl Default for Store {
    fn default() -> Self {
        Self::new()
    }
}

impl Store {
    /// An empty store, before any subscription.
    pub const fn new() -> Self {
        Store {
            slots: [Slot::EMPTY; Quantity::COUNT],
            co2_unit: Unit::Unknown,
            pm25_unit: Unit::Unknown,
            max_interval_s: 0,
            stale_after_ms: stale_after_ms(0),
            warmup_from_ms: None,
            invalid: 0,
        }
    }

    /// A subscription was (re)established with this max interval, as **returned by the
    /// device** (not the one requested). Starts the staleness clock at that interval and
    /// a new warm-up.
    pub fn subscription_established(&mut self, now_ms: u64, max_interval_s: u16) {
        self.max_interval_s = max_interval_s;
        self.stale_after_ms = stale_after_ms(max_interval_s);
        self.warmup_from_ms = Some(now_ms);
    }

    /// Applies one reported attribute.
    pub fn apply(&mut self, cluster: u32, attribute: u32, value: RawValue, now_ms: u64) -> Applied {
        if attribute == ATTR_MEASUREMENT_UNIT && (cluster == cluster::CO2 || cluster == cluster::PM25) {
            return self.apply_unit(cluster, value, now_ms);
        }
        let Some(q) = Quantity::from_path(cluster, attribute) else {
            return Applied::Ignored;
        };
        let slot = &mut self.slots[q.index()];
        let value = match value {
            RawValue::Status(status) => {
                slot.error = Some(status);
                return Applied::Error;
            }
            RawValue::Null if q == Quantity::AirQuality => None, // not nullable
            RawValue::Null => Some(Value::Null),
            raw => check(q, raw),
        };
        let Some(value) = value else {
            self.invalid = self.invalid.saturating_add(1);
            return Applied::Invalid;
        };
        let changed = slot.error.is_some() || !same(slot.value, value);
        slot.value = Some(value);
        slot.error = None;
        slot.confirmed_ms = now_ms;
        slot.reports = slot.reports.saturating_add(1);
        if changed {
            slot.changed_ms = now_ms;
            Applied::Changed
        } else {
            Applied::Unchanged
        }
    }

    fn apply_unit(&mut self, cluster: u32, value: RawValue, now_ms: u64) -> Applied {
        let unit = match value {
            RawValue::Status(_) => return Applied::Error, // the unit stays unknown
            RawValue::Int(u) => Unit::from_matter(u),
            RawValue::Null | RawValue::Float(_) => {
                self.invalid = self.invalid.saturating_add(1);
                return Applied::Invalid;
            }
        };
        if cluster == cluster::CO2 {
            self.co2_unit = unit;
        } else {
            self.pm25_unit = unit;
        }
        // Only a full report carries `MeasurementUnit`: the initial priming (the
        // establishment restarts the warm-up anyway) or a device that restarted.
        self.warmup_from_ms = Some(now_ms);
        Applied::Unit
    }

    /// A report of the live subscription arrived, data or empty keep-alive: every value
    /// received without error is confirmed as current. Creates no value.
    pub fn confirm(&mut self, now_ms: u64) {
        for slot in &mut self.slots {
            if slot.value.is_some() && slot.error.is_none() {
                slot.confirmed_ms = now_ms;
            }
        }
    }

    /// Whether values are held back: no subscription established yet, or less than
    /// [`WARMUP_MS`] since the last establishment or device restart.
    pub fn warming_up(&self, now_ms: u64) -> bool {
        match self.warmup_from_ms {
            None => true,
            Some(from) => now_ms.saturating_sub(from) < WARMUP_MS,
        }
    }

    /// Unit of a quantity: fixed for temperature, humidity and air quality, read from
    /// the device for the concentrations.
    pub fn unit(&self, q: Quantity) -> Unit {
        match q {
            Quantity::Temperature => Unit::Celsius,
            Quantity::RelativeHumidity => Unit::Percent,
            Quantity::Co2 => self.co2_unit,
            Quantity::Pm25 => self.pm25_unit,
            Quantity::AirQuality => Unit::AirQualityEnum,
        }
    }

    /// The negotiated max interval (0 until a subscription is established).
    pub fn max_interval_s(&self) -> u16 {
        self.max_interval_s
    }

    /// How long a value stays fresh without confirmation.
    pub fn stale_after(&self) -> u64 {
        self.stale_after_ms
    }

    /// Attributes rejected since boot (wrong type, out of range).
    pub fn invalid_count(&self) -> u32 {
        self.invalid
    }

    fn is_stale(&self, slot: &Slot, now_ms: u64) -> bool {
        slot.value.is_some() && now_ms.saturating_sub(slot.confirmed_ms) > self.stale_after_ms
    }

    /// One quantity, as of `now_ms`.
    pub fn reading(&self, q: Quantity, now_ms: u64) -> Reading {
        let slot = &self.slots[q.index()];
        Reading {
            quantity: q,
            value: slot.value,
            unit: self.unit(q),
            age_ms: slot.value.map(|_| now_ms.saturating_sub(slot.confirmed_ms)),
            stale: self.is_stale(slot, now_ms),
            error: slot.error,
            reports: slot.reports,
            changed_age_ms: slot.value.map(|_| now_ms.saturating_sub(slot.changed_ms)),
        }
    }

    /// Every quantity, as of `now_ms`: what the encoders read.
    pub fn snapshot(&self, now_ms: u64) -> Snapshot {
        Snapshot { readings: Quantity::ALL.map(|q| self.reading(q, now_ms)), warming_up: self.warming_up(now_ms) }
    }

    /// Which quantities became stale, and which became fresh again, since the last call
    /// (for the logs: each transition is reported once).
    pub fn update_staleness(&mut self, now_ms: u64) -> Transitions {
        let mut t = Transitions::default();
        for q in Quantity::ALL {
            let stale = self.is_stale(&self.slots[q.index()], now_ms);
            let fresh = self.slots[q.index()].value.is_some() && !stale;
            let slot = &mut self.slots[q.index()];
            if stale && !slot.stale_latched {
                slot.stale_latched = true;
                t.newly_stale |= q.bit();
            } else if fresh && slot.stale_latched {
                slot.stale_latched = false;
                t.refreshed |= q.bit();
            }
        }
        t
    }
}

/// Staleness delay for a negotiated max interval: `max * 1000 + 30 s`.
pub const fn stale_after_ms(max_interval_s: u16) -> u64 {
    max_interval_s as u64 * 1000 + STALE_MARGIN_MS
}

/// Checks a non-null, non-status raw value against the quantity's type and range.
fn check(q: Quantity, raw: RawValue) -> Option<Value> {
    match (q, raw) {
        // int16 hundredths; the spec's range is -273.15 °C to 327.67 °C.
        (Quantity::Temperature, RawValue::Int(i)) if (-27315..=32767).contains(&i) => Some(Value::Hundredths(i as i32)),
        // uint16 hundredths, 0 to 100 %.
        (Quantity::RelativeHumidity, RawValue::Int(i)) if (0..=10000).contains(&i) => Some(Value::Hundredths(i as i32)),
        // A concentration is a float in the device's unit, never negative. A TLV integer
        // is accepted too (an encoder may shorten a whole number).
        (Quantity::Co2 | Quantity::Pm25, RawValue::Float(f)) => concentration(f),
        (Quantity::Co2 | Quantity::Pm25, RawValue::Int(i)) if (0..=1 << 24).contains(&i) => concentration(i as f32),
        (Quantity::AirQuality, RawValue::Int(i)) if (0..=6).contains(&i) => Some(Value::AirQuality(i as u8)),
        _ => None,
    }
}

fn concentration(f: f32) -> Option<Value> {
    if !f.is_finite() || f < 0.0 {
        return None;
    }
    Some(Value::Float(if f == 0.0 { 0.0 } else { f }))
}

fn same(old: Option<Value>, new: Value) -> bool {
    match (old, new) {
        (Some(Value::Float(a)), Value::Float(b)) => a.to_bits() == b.to_bits(),
        (Some(a), b) => a == b,
        (None, _) => false,
    }
}

/// One quantity, as the encoders see it.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Reading {
    /// Which quantity.
    pub quantity: Quantity,
    /// Last valid value (null included); `None` if never received since boot.
    pub value: Option<Value>,
    /// Its unit.
    pub unit: Unit,
    /// Time since the value was last reported or confirmed; `None` if never received.
    pub age_ms: Option<u64>,
    /// Not confirmed for longer than max interval + 30 s.
    pub stale: bool,
    /// IM status of the last report for this path, if it was an error.
    pub error: Option<u8>,
    /// Reports that contained the value since boot.
    pub reports: u32,
    /// Time since the value last changed; `None` if never received.
    pub changed_age_ms: Option<u64>,
}

impl Reading {
    /// Whether the value is fresh: received, confirmed recently, and the last report for
    /// its path was not an error. A fresh value may still be null.
    pub fn is_fresh(&self) -> bool {
        self.value.is_some() && !self.stale && self.error.is_none()
    }

    /// Whether the value may be published as a current number: fresh, not null, and the
    /// store is not warming up.
    pub fn publishable(&self, warming_up: bool) -> bool {
        !warming_up && self.is_fresh() && !matches!(self.value, Some(Value::Null))
    }
}

/// Every quantity at one instant.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Snapshot {
    /// In the order of [`Quantity::ALL`].
    pub readings: [Reading; Quantity::COUNT],
    /// See [`Store::warming_up`].
    pub warming_up: bool,
}

impl Snapshot {
    /// One quantity.
    pub fn get(&self, q: Quantity) -> &Reading {
        &self.readings[q.index()]
    }

    /// Whether at least one value is fresh (warm-up aside): the device is talking.
    pub fn any_fresh(&self) -> bool {
        self.readings.iter().any(Reading::is_fresh)
    }
}

/// Staleness transitions since the last [`Store::update_staleness`]; bit = [`Quantity::bit`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Transitions {
    /// Quantities that just became stale.
    pub newly_stale: u8,
    /// Quantities that became fresh again.
    pub refreshed: u8,
}

#[cfg(test)]
mod tests {
    use super::*;
    use cluster::*;

    const ALL_BITS: u8 = (1 << Quantity::COUNT) - 1;

    fn int(s: &mut Store, c: u32, a: u32, v: i64, now: u64) -> Applied {
        s.apply(c, a, RawValue::Int(v), now)
    }
    fn mv(s: &mut Store, c: u32, v: i64, now: u64) -> Applied {
        int(s, c, ATTR_MEASURED_VALUE, v, now)
    }
    fn float(s: &mut Store, c: u32, v: f32, now: u64) -> Applied {
        s.apply(c, ATTR_MEASURED_VALUE, RawValue::Float(v), now)
    }
    fn null(s: &mut Store, c: u32, now: u64) -> Applied {
        s.apply(c, ATTR_MEASURED_VALUE, RawValue::Null, now)
    }
    fn status(s: &mut Store, c: u32, st: u8, now: u64) -> Applied {
        s.apply(c, ATTR_MEASURED_VALUE, RawValue::Status(st), now)
    }
    fn num(s: &Store, q: Quantity) -> String {
        let mut out = String::new();
        s.reading(q, 0).value.unwrap().write_number(&mut out).unwrap();
        out
    }

    /// The initial report the ALPSTUGA gave the C firmware (stage 5b).
    fn initial_report(s: &mut Store, now: u64) {
        mv(s, TEMPERATURE, 1946, now);
        mv(s, RELATIVE_HUMIDITY, 6190, now);
        int(s, CO2, ATTR_MEASUREMENT_UNIT, 0, now);
        float(s, CO2, 415.0, now);
        int(s, PM25, ATTR_MEASUREMENT_UNIT, 4, now);
        float(s, PM25, 8.0, now);
        mv(s, AIR_QUALITY, 1, now);
    }

    #[test]
    fn real_values_convert() {
        let mut s = Store::new();
        assert_eq!(mv(&mut s, TEMPERATURE, 1946, 10), Applied::Changed);
        assert_eq!(mv(&mut s, RELATIVE_HUMIDITY, 6190, 10), Applied::Changed);
        assert_eq!(int(&mut s, CO2, ATTR_MEASUREMENT_UNIT, 0, 10), Applied::Unit);
        assert_eq!(s.unit(Quantity::Co2), Unit::Ppm);
        assert_eq!(float(&mut s, CO2, 415.0, 10), Applied::Changed);
        assert_eq!(s.reading(Quantity::Co2, 10).unit, Unit::Ppm);
        assert_eq!(int(&mut s, PM25, ATTR_MEASUREMENT_UNIT, 4, 10), Applied::Unit);
        assert_eq!(s.unit(Quantity::Pm25), Unit::UgM3);
        assert_eq!(float(&mut s, PM25, 8.0, 10), Applied::Changed);
        assert_eq!(mv(&mut s, AIR_QUALITY, 1, 10), Applied::Changed);
        assert_eq!(num(&s, Quantity::Temperature), "19.46");
        assert_eq!(num(&s, Quantity::RelativeHumidity), "61.9");
        assert_eq!(num(&s, Quantity::Co2), "415");
        assert_eq!(num(&s, Quantity::Pm25), "8");
        assert_eq!(num(&s, Quantity::AirQuality), "1");
        assert_eq!(air_quality_label(1), Some("good"));
    }

    #[test]
    fn negative_decimal_and_boundary_values() {
        let mut s = Store::new();
        mv(&mut s, TEMPERATURE, -525, 1);
        assert_eq!(num(&s, Quantity::Temperature), "-5.25");
        mv(&mut s, TEMPERATURE, -5, 1);
        assert_eq!(num(&s, Quantity::Temperature), "-0.05");
        mv(&mut s, TEMPERATURE, -50, 1);
        assert_eq!(num(&s, Quantity::Temperature), "-0.5");
        int(&mut s, PM25, ATTR_MEASUREMENT_UNIT, 4, 1);
        float(&mut s, PM25, 8.5, 1);
        assert_eq!(num(&s, Quantity::Pm25), "8.5");
        float(&mut s, PM25, 412.7, 1);
        assert_eq!(num(&s, Quantity::Pm25), "412.7");
        // A concentration sent as a TLV integer is accepted; its unit is not assumed.
        assert_eq!(mv(&mut s, CO2, 400, 1), Applied::Changed);
        assert_eq!(num(&s, Quantity::Co2), "400");
        assert_eq!(s.reading(Quantity::Co2, 1).unit, Unit::Unknown);
        // The spec's exact bounds.
        assert_eq!(mv(&mut s, TEMPERATURE, -27315, 1), Applied::Changed);
        assert_eq!(num(&s, Quantity::Temperature), "-273.15");
        assert_eq!(mv(&mut s, TEMPERATURE, 32767, 1), Applied::Changed);
        assert_eq!(mv(&mut s, RELATIVE_HUMIDITY, 0, 1), Applied::Changed);
        assert_eq!(num(&s, Quantity::RelativeHumidity), "0");
        assert_eq!(mv(&mut s, RELATIVE_HUMIDITY, 10000, 1), Applied::Changed);
        assert_eq!(num(&s, Quantity::RelativeHumidity), "100");
        assert_eq!(mv(&mut s, AIR_QUALITY, 0, 1), Applied::Changed);
        assert_eq!(mv(&mut s, AIR_QUALITY, 6, 1), Applied::Changed);
        // Negative zero is kept as plain zero.
        assert_eq!(float(&mut s, CO2, -0.0, 1), Applied::Changed);
        assert_eq!(num(&s, Quantity::Co2), "0");
    }

    #[test]
    fn null_is_unknown_never_zero() {
        let mut s = Store::new();
        assert_eq!(null(&mut s, TEMPERATURE, 5), Applied::Changed);
        let r = s.reading(Quantity::Temperature, 5);
        assert_eq!(r.value, Some(Value::Null));
        assert!(r.is_fresh(), "a reported null is fresh");
        assert!(!r.publishable(false), "but never published as a number");
        assert_eq!(null(&mut s, TEMPERATURE, 6), Applied::Unchanged);
        assert_eq!(mv(&mut s, TEMPERATURE, 2000, 7), Applied::Changed);
        assert_eq!(null(&mut s, TEMPERATURE, 8), Applied::Changed);
        assert_eq!(null(&mut s, CO2, 8), Applied::Changed);
        assert_eq!(null(&mut s, PM25, 8), Applied::Changed);
        assert_eq!(null(&mut s, RELATIVE_HUMIDITY, 8), Applied::Changed);
        // AirQuality is not nullable: a null is rejected and changes nothing.
        assert_eq!(null(&mut s, AIR_QUALITY, 8), Applied::Invalid);
        assert_eq!(s.reading(Quantity::AirQuality, 8).value, None);
        assert_eq!(s.invalid_count(), 1);
        let mut out = String::new();
        Value::Null.write_number(&mut out).unwrap();
        assert_eq!(out, "null");
    }

    #[test]
    fn out_of_range_and_wrong_type_change_nothing() {
        let mut s = Store::new();
        initial_report(&mut s, 100);
        let before = s.snapshot(150);
        assert_eq!(mv(&mut s, TEMPERATURE, -27316, 200), Applied::Invalid);
        assert_eq!(mv(&mut s, TEMPERATURE, -32768, 200), Applied::Invalid);
        assert_eq!(mv(&mut s, TEMPERATURE, 32768, 200), Applied::Invalid);
        assert_eq!(mv(&mut s, RELATIVE_HUMIDITY, 10001, 200), Applied::Invalid);
        assert_eq!(mv(&mut s, RELATIVE_HUMIDITY, -1, 200), Applied::Invalid);
        assert_eq!(float(&mut s, CO2, -1.0, 200), Applied::Invalid);
        assert_eq!(float(&mut s, CO2, f32::NAN, 200), Applied::Invalid);
        assert_eq!(float(&mut s, PM25, f32::INFINITY, 200), Applied::Invalid);
        assert_eq!(mv(&mut s, CO2, -1, 200), Applied::Invalid);
        assert_eq!(mv(&mut s, AIR_QUALITY, 7, 200), Applied::Invalid);
        assert_eq!(mv(&mut s, AIR_QUALITY, -1, 200), Applied::Invalid);
        // Wrong types: a float temperature, a float air quality, a null or float unit.
        assert_eq!(float(&mut s, TEMPERATURE, 19.0, 200), Applied::Invalid);
        assert_eq!(float(&mut s, AIR_QUALITY, 1.0, 200), Applied::Invalid);
        assert_eq!(s.apply(CO2, ATTR_MEASUREMENT_UNIT, RawValue::Null, 200), Applied::Invalid);
        assert_eq!(s.apply(PM25, ATTR_MEASUREMENT_UNIT, RawValue::Float(4.0), 200), Applied::Invalid);
        assert_eq!(s.invalid_count(), 15);
        // Nothing moved, timestamps included.
        assert_eq!(s.snapshot(150), before);
        assert_eq!(s.reading(Quantity::Temperature, 100).age_ms, Some(0));
        assert_eq!(s.unit(Quantity::Pm25), Unit::UgM3);
    }

    #[test]
    fn unchanged_refreshes_without_changing() {
        let mut s = Store::new();
        initial_report(&mut s, 1000);
        assert_eq!(float(&mut s, CO2, 415.0, 5000), Applied::Unchanged);
        let r = s.reading(Quantity::Co2, 5000);
        assert_eq!(r.age_ms, Some(0));
        assert_eq!(r.changed_age_ms, Some(4000));
        assert_eq!(r.reports, 2);
        assert_eq!(float(&mut s, CO2, 416.0, 6000), Applied::Changed);
        assert_eq!(s.reading(Quantity::Co2, 6000).changed_age_ms, Some(0));
    }

    #[test]
    fn unit_after_value_is_read_never_assumed() {
        let mut s = Store::new();
        float(&mut s, CO2, 390.0, 1);
        assert_eq!(s.reading(Quantity::Co2, 1).unit, Unit::Unknown);
        int(&mut s, CO2, ATTR_MEASUREMENT_UNIT, 1, 2); // ppb: ppm is not assumed
        assert_eq!(s.reading(Quantity::Co2, 2).unit, Unit::Ppb);
        // A unit the spec does not define stays unknown.
        assert_eq!(int(&mut s, PM25, ATTR_MEASUREMENT_UNIT, 8, 3), Applied::Unit);
        assert_eq!(s.unit(Quantity::Pm25), Unit::Unknown);
        // Units of the fixed quantities.
        assert_eq!(s.unit(Quantity::Temperature), Unit::Celsius);
        assert_eq!(s.unit(Quantity::RelativeHumidity), Unit::Percent);
        assert_eq!(s.unit(Quantity::AirQuality), Unit::AirQualityEnum);
    }

    #[test]
    fn unit_table() {
        let expected = [
            Unit::Ppm,
            Unit::Ppb,
            Unit::Ppt,
            Unit::MgM3,
            Unit::UgM3,
            Unit::NgM3,
            Unit::ParticlesM3,
            Unit::BqM3,
        ];
        for (i, u) in expected.iter().enumerate() {
            assert_eq!(Unit::from_matter(i as i64), *u);
        }
        assert_eq!(Unit::from_matter(8), Unit::Unknown);
        assert_eq!(Unit::from_matter(-1), Unit::Unknown);
        assert_eq!(Unit::UgM3.as_str(), Some("ug/m3"));
        assert_eq!(Unit::Unknown.as_str(), None);
        assert_eq!(air_quality_label(0), Some("unknown"));
        assert_eq!(air_quality_label(4), Some("poor"));
        assert_eq!(air_quality_label(6), Some("extremely_poor"));
        assert_eq!(air_quality_label(7), None);
    }

    #[test]
    fn status_error() {
        let mut s = Store::new();
        initial_report(&mut s, 10);
        assert_eq!(status(&mut s, PM25, 0x86, 20), Applied::Error); // UnsupportedAttribute
        let r = s.reading(Quantity::Pm25, 20);
        assert_eq!(r.error, Some(0x86));
        assert_eq!(r.value, Some(Value::Float(8.0)), "the last value is kept");
        assert!(!r.is_fresh() && !r.publishable(false));
        // A quantity in error is not confirmed by a keep-alive.
        s.confirm(500);
        assert_eq!(s.reading(Quantity::Pm25, 500).age_ms, Some(490));
        assert_eq!(s.reading(Quantity::Co2, 500).age_ms, Some(0));
        // The same value as before the error counts as a change (the error is cleared).
        assert_eq!(float(&mut s, PM25, 8.0, 600), Applied::Changed);
        assert_eq!(s.reading(Quantity::Pm25, 600).error, None);
        // An error for a quantity never received.
        let mut t = Store::new();
        assert_eq!(status(&mut t, CO2, 0xC3, 1), Applied::Error);
        let r = t.reading(Quantity::Co2, 1);
        assert_eq!((r.value, r.error, r.age_ms, r.stale), (None, Some(0xC3), None, false));
        // An error on a unit leaves it unknown and starts no warm-up.
        assert_eq!(t.apply(CO2, ATTR_MEASUREMENT_UNIT, RawValue::Status(0x86), 1), Applied::Error);
        assert_eq!(t.unit(Quantity::Co2), Unit::Unknown);
        assert_eq!(t.warmup_from_ms, None);
    }

    #[test]
    fn ignored_paths() {
        let mut s = Store::new();
        assert_eq!(int(&mut s, 0x0006, 0x0000, 1, 1), Applied::Ignored); // On/Off
        assert_eq!(int(&mut s, TEMPERATURE, 0x0001, 0, 1), Applied::Ignored); // MinMeasuredValue
        assert_eq!(int(&mut s, TEMPERATURE, ATTR_MEASUREMENT_UNIT, 0, 1), Applied::Ignored);
        assert_eq!(Quantity::from_path(AIR_QUALITY, 0x0000), Some(Quantity::AirQuality));
        assert_eq!(Quantity::from_path(CO2, ATTR_MEASUREMENT_UNIT), None);
        assert_eq!(s.invalid_count(), 0);
        // Every subscribed path is one the store understands.
        for (c, a) in SUBSCRIBED_PATHS {
            assert_ne!(s.apply(c, a, RawValue::Status(0x86), 1), Applied::Ignored, "{c:#x}/{a:#x}");
        }
    }

    #[test]
    fn staleness_delay() {
        assert_eq!(stale_after_ms(180), 210_000);
        assert_eq!(stale_after_ms(0), STALE_MARGIN_MS);
        assert_eq!(stale_after_ms(3600), 3_630_000);
        assert_eq!(stale_after_ms(u16::MAX), 65_535_000 + 30_000);
        let mut s = Store::new();
        s.subscription_established(0, 180);
        assert_eq!(s.max_interval_s(), 180);
        assert_eq!(s.stale_after(), 210_000);
    }

    #[test]
    fn freshness() {
        let mut s = Store::new();
        s.subscription_established(0, 180);
        assert_eq!(s.reading(Quantity::Co2, 0).value, None);
        assert!(!s.reading(Quantity::Co2, 0).stale, "absent is not stale");
        initial_report(&mut s, 1000);
        assert!(!s.reading(Quantity::Co2, 1000 + 210_000).stale, "exactly at the threshold");
        assert!(s.reading(Quantity::Co2, 1000 + 210_001).stale);
        assert!(!s.reading(Quantity::Co2, 500).stale, "clock earlier than the report");
        assert_eq!(s.reading(Quantity::Co2, 500).age_ms, Some(0));
        // A keep-alive confirms everything received.
        s.confirm(200_000);
        assert!(!s.reading(Quantity::Co2, 400_000).stale);
        assert!(!s.reading(Quantity::Temperature, 400_000).stale);
        assert_eq!(s.reading(Quantity::Temperature, 400_000).age_ms, Some(200_000));
        // A keep-alive creates no value.
        let mut t = Store::new();
        t.confirm(5);
        assert_eq!(t.reading(Quantity::Co2, 5).value, None);
        assert!(!t.snapshot(5).any_fresh());
    }

    #[test]
    fn keepalive_confirms_a_reported_null() {
        let mut s = Store::new();
        s.subscription_established(0, 60);
        null(&mut s, CO2, 0);
        s.confirm(80_000);
        let r = s.reading(Quantity::Co2, 160_000);
        assert!(!r.stale && r.is_fresh());
        assert!(s.reading(Quantity::Co2, 170_001).stale);
    }

    #[test]
    fn staleness_transitions() {
        let mut s = Store::new();
        s.subscription_established(0, 180);
        assert_eq!(s.update_staleness(0), Transitions::default(), "nothing received, nothing stale");
        initial_report(&mut s, 1000);
        assert_eq!(s.update_staleness(100_000), Transitions::default());
        // Only CO2 is reported afterwards (no keep-alive confirms the others here).
        float(&mut s, CO2, 420.0, 150_000);
        let t = s.update_staleness(1000 + 210_001);
        assert_eq!(t, Transitions { newly_stale: ALL_BITS & !Quantity::Co2.bit(), refreshed: 0 });
        // Reported once.
        assert_eq!(s.update_staleness(300_000), Transitions::default());
        // Then CO2 goes stale in turn.
        assert_eq!(s.update_staleness(150_000 + 210_001).newly_stale, Quantity::Co2.bit());
        // A report brings back what it contains; a keep-alive brings back the rest.
        initial_report(&mut s, 500_000);
        assert_eq!(s.update_staleness(500_001), Transitions { newly_stale: 0, refreshed: ALL_BITS });
        assert!(!s.reading(Quantity::Pm25, 500_001).stale);
        // Errors: a stale value that turns into an error is not "refreshed".
        status(&mut s, PM25, 0x86, 600_000);
        assert_eq!(s.update_staleness(500_000 + 210_001).newly_stale, ALL_BITS);
        float(&mut s, PM25, 9.0, 800_000);
        assert_eq!(s.update_staleness(800_000).refreshed, Quantity::Pm25.bit());
    }

    #[test]
    fn warmup_after_establishment() {
        let mut s = Store::new();
        assert!(s.warming_up(0), "nothing is published before a subscription");
        initial_report(&mut s, 10_000); // priming (carries MeasurementUnit)
        s.subscription_established(10_100, 180);
        let snap = s.snapshot(10_100);
        assert!(snap.warming_up);
        assert!(snap.get(Quantity::Co2).is_fresh());
        assert!(!snap.get(Quantity::Co2).publishable(snap.warming_up));
        assert!(s.warming_up(10_100 + WARMUP_MS - 1));
        assert!(!s.warming_up(10_100 + WARMUP_MS));
        let snap = s.snapshot(10_100 + WARMUP_MS);
        assert!(snap.get(Quantity::Co2).publishable(snap.warming_up));
        // A clock earlier than the establishment is still warming up.
        assert!(s.warming_up(10_000));
    }

    #[test]
    fn measurement_unit_outside_priming_restarts_the_warmup() {
        let mut s = Store::new();
        initial_report(&mut s, 0);
        s.subscription_established(0, 180);
        assert!(!s.warming_up(120_000));
        // Plain reports and keep-alives do not restart it.
        float(&mut s, CO2, 480.0, 120_000);
        s.confirm(150_000);
        assert!(!s.warming_up(150_000));
        // The device restarted and resumed the subscription by itself: a full report,
        // same subscription, no event on our side, start-up values (+1.1 °C, 821 ppm).
        mv(&mut s, TEMPERATURE, 2056, 200_000);
        assert_eq!(int(&mut s, CO2, ATTR_MEASUREMENT_UNIT, 0, 200_000), Applied::Unit);
        float(&mut s, CO2, 821.0, 200_000);
        let snap = s.snapshot(200_000);
        assert!(snap.warming_up);
        assert!(!snap.get(Quantity::Co2).publishable(snap.warming_up));
        assert!(!snap.get(Quantity::Temperature).publishable(snap.warming_up));
        // A minute later the device sends its settled value.
        float(&mut s, CO2, 476.0, 260_000);
        let snap = s.snapshot(260_000);
        assert!(!snap.warming_up);
        assert_eq!(snap.get(Quantity::Co2).value, Some(Value::Float(476.0)));
        assert!(snap.get(Quantity::Co2).publishable(false));
    }

    #[test]
    fn snapshot_order_and_any_fresh() {
        let mut s = Store::new();
        s.subscription_established(0, 180);
        initial_report(&mut s, 0);
        let snap = s.snapshot(1000);
        for (i, q) in Quantity::ALL.iter().enumerate() {
            assert_eq!(snap.readings[i].quantity, *q);
            assert_eq!(q.index(), i);
            assert_eq!(Quantity::from_path(q.cluster(), ATTR_MEASURED_VALUE), Some(*q));
        }
        assert!(snap.any_fresh());
        assert!(!s.snapshot(210_001).any_fresh());
    }

    #[test]
    fn number_formats() {
        let f = |h: i32| {
            let mut s = String::new();
            write_hundredths(&mut s, h).unwrap();
            s
        };
        assert_eq!(f(0), "0");
        assert_eq!(f(1), "0.01");
        assert_eq!(f(10), "0.1");
        assert_eq!(f(-1), "-0.01");
        assert_eq!(f(-100), "-1");
        assert_eq!(f(i32::MIN), "-21474836.48");
        let g = |v: f32| {
            let mut s = String::new();
            write_f32(&mut s, v).map(|_| s)
        };
        assert_eq!(g(1e-7).unwrap(), "0.0000001");
        assert_eq!(g(f32::MAX).unwrap().len(), 39);
        assert!(g(f32::NAN).is_err() && g(f32::NEG_INFINITY).is_err());
        assert_eq!(g(-0.0).unwrap(), "0");
    }
}
