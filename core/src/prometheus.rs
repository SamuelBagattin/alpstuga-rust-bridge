//! `GET /metrics` (stage R6): the Prometheus text exposition format, version 0.0.4.
//!
//! Written by hand into a caller-provided sink: no allocation. Each family appears once,
//! with its `# HELP` and `# TYPE` lines, and has exactly one series (the same constant
//! labels on every series), so there are never duplicate series. Example, with the
//! constant label `device="living-room"`:
//!
//! ```text
//! # HELP alpstuga_up 1 when the subscription to the ALPSTUGA is established and at least one of its values is fresh, else 0.
//! # TYPE alpstuga_up gauge
//! alpstuga_up{device="living-room"} 1
//! # HELP alpstuga_subscription_established 1 when the Matter subscription to the ALPSTUGA is established, else 0.
//! # TYPE alpstuga_subscription_established gauge
//! alpstuga_subscription_established{device="living-room"} 1
//! # HELP alpstuga_bridge_uptime_seconds Seconds since the bridge booted.
//! # TYPE alpstuga_bridge_uptime_seconds gauge
//! alpstuga_bridge_uptime_seconds{device="living-room"} 601
//! # HELP alpstuga_temperature_celsius Temperature measured by the ALPSTUGA, in degrees Celsius.
//! # TYPE alpstuga_temperature_celsius gauge
//! alpstuga_temperature_celsius{device="living-room"} 19.46
//! …
//! ```
//!
//! **A value that is not fresh is not exported** — absent, stale, null, in error, or held
//! back by the warm-up: its family is left out entirely, so a dashboard shows a gap
//! instead of an old value presented as current. Units follow the metric names: a
//! concentration in another unit the device declared is converted when the conversion is
//! exact by definition (ppb → ppm, mg/m³ → µg/m³…), and left out otherwise (unknown unit,
//! particles/m³). An air quality of 0 (unknown) is left out too: 0 would read as "better
//! than good".

use core::fmt::{self, Write};

use crate::store::{Quantity, Reading, Snapshot, Unit, Value, write_f32, write_hundredths};

/// `Content-Type` of the response.
pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";
/// Size of the exposition without constant labels, worst case (tested). Each constant
/// label adds, on each of the 8 series, its name, its escaped value and 4 bytes.
pub const MAX_LEN_WITHOUT_LABELS: usize = 1536;

/// Metric names.
pub mod name {
    /// Device reachable with fresh data.
    pub const UP: &str = "alpstuga_up";
    /// Subscription established.
    pub const SUBSCRIPTION_ESTABLISHED: &str = "alpstuga_subscription_established";
    /// Bridge uptime.
    pub const BRIDGE_UPTIME_SECONDS: &str = "alpstuga_bridge_uptime_seconds";
    /// Temperature.
    pub const TEMPERATURE_CELSIUS: &str = "alpstuga_temperature_celsius";
    /// Relative humidity.
    pub const RELATIVE_HUMIDITY_PERCENT: &str = "alpstuga_relative_humidity_percent";
    /// CO₂ concentration.
    pub const CO2_PPM: &str = "alpstuga_co2_ppm";
    /// PM2.5 concentration.
    pub const PM25_UGM3: &str = "alpstuga_pm25_ugm3";
    /// Air quality enum.
    pub const AIR_QUALITY: &str = "alpstuga_air_quality";
}

const HELP_UP: &str =
    "1 when the subscription to the ALPSTUGA is established and at least one of its values is fresh, else 0.";
const HELP_ESTABLISHED: &str = "1 when the Matter subscription to the ALPSTUGA is established, else 0.";
const HELP_UPTIME: &str = "Seconds since the bridge booted.";

/// Metric name and help text of a quantity's family.
pub const fn family(q: Quantity) -> (&'static str, &'static str) {
    match q {
        Quantity::Temperature => {
            (name::TEMPERATURE_CELSIUS, "Temperature measured by the ALPSTUGA, in degrees Celsius.")
        }
        Quantity::RelativeHumidity => {
            (name::RELATIVE_HUMIDITY_PERCENT, "Relative humidity measured by the ALPSTUGA, in percent.")
        }
        Quantity::Co2 => (name::CO2_PPM, "CO2 concentration measured by the ALPSTUGA, in parts per million."),
        Quantity::Pm25 => {
            (name::PM25_UGM3, "PM2.5 concentration measured by the ALPSTUGA, in micrograms per cubic metre.")
        }
        Quantity::AirQuality => (
            name::AIR_QUALITY,
            "Air quality reported by the ALPSTUGA: 1 good, 2 fair, 3 moderate, 4 poor, 5 very poor, 6 extremely poor.",
        ),
    }
}

/// Why a set of constant labels was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum LabelError {
    /// A name does not match `[a-zA-Z_][a-zA-Z0-9_]*`.
    InvalidName,
    /// A name starts with `__` (reserved for Prometheus).
    ReservedName,
    /// The same name twice.
    Duplicate,
}

/// Labels put on every series (e.g. `device="living-room"`), checked once. Values are
/// free text: they are escaped on output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConstLabels<'a>(&'a [(&'a str, &'a str)]);

impl<'a> ConstLabels<'a> {
    /// No labels.
    pub const NONE: ConstLabels<'static> = ConstLabels(&[]);

    /// Checks the label names.
    pub fn new(pairs: &'a [(&'a str, &'a str)]) -> Result<Self, LabelError> {
        for (i, (n, _)) in pairs.iter().enumerate() {
            if !valid_label_name(n) {
                return Err(LabelError::InvalidName);
            }
            if n.starts_with("__") {
                return Err(LabelError::ReservedName);
            }
            if pairs[..i].iter().any(|(m, _)| m == n) {
                return Err(LabelError::Duplicate);
            }
        }
        Ok(ConstLabels(pairs))
    }

    fn write<W: Write>(&self, out: &mut W) -> fmt::Result {
        if self.0.is_empty() {
            return Ok(());
        }
        out.write_char('{')?;
        for (i, (n, v)) in self.0.iter().enumerate() {
            if i > 0 {
                out.write_char(',')?;
            }
            out.write_str(n)?;
            out.write_str("=\"")?;
            write_label_value(out, v)?;
            out.write_char('"')?;
        }
        out.write_char('}')
    }
}

fn valid_label_name(n: &str) -> bool {
    let mut chars = n.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Writes a label value with the escapes of the text format: `\` → `\\`, `"` → `\"`,
/// line feed → `\n`.
pub fn write_label_value<W: Write>(out: &mut W, v: &str) -> fmt::Result {
    let mut start = 0;
    for (i, c) in v.char_indices() {
        let esc = match c {
            '\\' => "\\\\",
            '"' => "\\\"",
            '\n' => "\\n",
            _ => continue,
        };
        out.write_str(&v[start..i])?;
        out.write_str(esc)?;
        start = i + c.len_utf8();
    }
    out.write_str(&v[start..])
}

/// Everything `/metrics` exports.
#[derive(Clone, Copy, Debug)]
pub struct Exposition<'a> {
    /// The store, as of the scrape.
    pub snapshot: &'a Snapshot,
    /// Whether the subscription is established.
    pub subscription_established: bool,
    /// Milliseconds since the bridge booted.
    pub uptime_ms: u64,
    /// Labels put on every series.
    pub labels: ConstLabels<'a>,
}

/// A sample value in the metric's unit.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Sample {
    Int(u64),
    Hundredths(i32),
    Float(f32),
}

impl Exposition<'_> {
    /// Writes the exposition. Lines end with `\n`, including the last one.
    pub fn write<W: Write>(&self, out: &mut W) -> fmt::Result {
        let up = self.subscription_established && self.snapshot.any_fresh();
        self.family(out, name::UP, HELP_UP, Sample::Int(up as u64))?;
        self.family(out, name::SUBSCRIPTION_ESTABLISHED, HELP_ESTABLISHED, Sample::Int(self.subscription_established as u64))?;
        self.family(out, name::BRIDGE_UPTIME_SECONDS, HELP_UPTIME, Sample::Int(self.uptime_ms / 1000))?;
        for q in Quantity::ALL {
            let r = self.snapshot.get(q);
            if let Some(sample) = sample_of(r, self.snapshot.warming_up) {
                let (name, help) = family(q);
                self.family(out, name, help, sample)?;
            }
        }
        Ok(())
    }

    fn family<W: Write>(&self, out: &mut W, name: &str, help: &str, sample: Sample) -> fmt::Result {
        write!(out, "# HELP {name} {help}\n# TYPE {name} gauge\n{name}")?;
        self.labels.write(out)?;
        out.write_char(' ')?;
        match sample {
            Sample::Int(v) => write!(out, "{v}")?,
            Sample::Hundredths(h) => write_hundredths(out, h)?,
            Sample::Float(f) => write_f32(out, f)?,
        }
        out.write_char('\n')
    }
}

/// The sample of a quantity in its metric's unit, or `None` when it must not be exported.
fn sample_of(r: &Reading, warming_up: bool) -> Option<Sample> {
    if !r.publishable(warming_up) {
        return None;
    }
    match (r.quantity, r.value?) {
        (Quantity::Temperature | Quantity::RelativeHumidity, Value::Hundredths(h)) => Some(Sample::Hundredths(h)),
        // Single precision, like the attribute, so the shortest decimal form stays short;
        // a division by an exact power of ten is correctly rounded (415000 ppb → 415).
        (Quantity::Co2, Value::Float(f)) => finite(match r.unit {
            Unit::Ppm => f,
            Unit::Ppb => f / 1e3,
            Unit::Ppt => f / 1e6,
            _ => return None,
        }),
        (Quantity::Pm25, Value::Float(f)) => finite(match r.unit {
            Unit::UgM3 => f,
            Unit::MgM3 => f * 1e3,
            Unit::NgM3 => f / 1e3,
            _ => return None,
        }),
        (Quantity::AirQuality, Value::AirQuality(a)) if a > 0 => Some(Sample::Int(a.into())),
        _ => None,
    }
}

fn finite(v: f32) -> Option<Sample> {
    v.is_finite().then_some(Sample::Float(v))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::FixedBuf;
    use crate::store::{ATTR_MEASURED_VALUE, ATTR_MEASUREMENT_UNIT, RawValue, Store, cluster};
    use std::collections::HashSet;

    fn settled_store() -> Store {
        let mut s = Store::new();
        let priming = [
            (cluster::TEMPERATURE, ATTR_MEASURED_VALUE, RawValue::Int(1946)),
            (cluster::RELATIVE_HUMIDITY, ATTR_MEASURED_VALUE, RawValue::Int(6190)),
            (cluster::CO2, ATTR_MEASUREMENT_UNIT, RawValue::Int(0)),
            (cluster::CO2, ATTR_MEASURED_VALUE, RawValue::Float(415.0)),
            (cluster::PM25, ATTR_MEASUREMENT_UNIT, RawValue::Int(4)),
            (cluster::PM25, ATTR_MEASURED_VALUE, RawValue::Float(8.5)),
            (cluster::AIR_QUALITY, ATTR_MEASURED_VALUE, RawValue::Int(1)),
        ];
        for (c, a, v) in priming {
            s.apply(c, a, v, 900);
        }
        s.subscription_established(1_000, 180);
        s.confirm(589_000);
        s
    }

    fn render(snapshot: &Snapshot, established: bool, labels: ConstLabels) -> String {
        let mut s = String::new();
        Exposition { snapshot, subscription_established: established, uptime_ms: 601_500, labels }.write(&mut s).unwrap();
        s
    }

    const FULL: &str = "\
# HELP alpstuga_up 1 when the subscription to the ALPSTUGA is established and at least one of its values is fresh, else 0.
# TYPE alpstuga_up gauge
alpstuga_up{device=\"living-room\"} 1
# HELP alpstuga_subscription_established 1 when the Matter subscription to the ALPSTUGA is established, else 0.
# TYPE alpstuga_subscription_established gauge
alpstuga_subscription_established{device=\"living-room\"} 1
# HELP alpstuga_bridge_uptime_seconds Seconds since the bridge booted.
# TYPE alpstuga_bridge_uptime_seconds gauge
alpstuga_bridge_uptime_seconds{device=\"living-room\"} 601
# HELP alpstuga_temperature_celsius Temperature measured by the ALPSTUGA, in degrees Celsius.
# TYPE alpstuga_temperature_celsius gauge
alpstuga_temperature_celsius{device=\"living-room\"} 19.46
# HELP alpstuga_relative_humidity_percent Relative humidity measured by the ALPSTUGA, in percent.
# TYPE alpstuga_relative_humidity_percent gauge
alpstuga_relative_humidity_percent{device=\"living-room\"} 61.9
# HELP alpstuga_co2_ppm CO2 concentration measured by the ALPSTUGA, in parts per million.
# TYPE alpstuga_co2_ppm gauge
alpstuga_co2_ppm{device=\"living-room\"} 415
# HELP alpstuga_pm25_ugm3 PM2.5 concentration measured by the ALPSTUGA, in micrograms per cubic metre.
# TYPE alpstuga_pm25_ugm3 gauge
alpstuga_pm25_ugm3{device=\"living-room\"} 8.5
# HELP alpstuga_air_quality Air quality reported by the ALPSTUGA: 1 good, 2 fair, 3 moderate, 4 poor, 5 very poor, 6 extremely poor.
# TYPE alpstuga_air_quality gauge
alpstuga_air_quality{device=\"living-room\"} 1
";

    /// A parsed sample: name, labels in order, value.
    type ParsedSample = (String, Vec<(String, String)>, f64);

    /// A strict reading of the text format, independent of the encoder: every line is a
    /// `# HELP`, a `# TYPE` or a sample; HELP and TYPE come once per family, before its
    /// samples; names and label names are valid; label values are properly escaped; no
    /// series appears twice. Returns (name, labels, value) of each sample.
    fn strict_parse(text: &str) -> Vec<ParsedSample> {
        assert!(text.is_empty() || text.ends_with('\n'), "last line must end with a line feed");
        let valid_name = |n: &str| {
            let mut c = n.chars();
            matches!(c.next(), Some(x) if x.is_ascii_alphabetic() || x == '_' || x == ':')
                && c.all(|x| x.is_ascii_alphanumeric() || x == '_' || x == ':')
        };
        let (mut helps, mut types, mut series) = (HashSet::new(), HashSet::new(), HashSet::new());
        let mut sampled: HashSet<String> = HashSet::new();
        let mut samples = Vec::new();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("# HELP ") {
                let (name, help) = rest.split_once(' ').expect("HELP has a text");
                assert!(valid_name(name) && !help.is_empty() && !help.contains('\\'), "{line}");
                assert!(helps.insert(name.to_string()), "HELP twice: {name}");
                assert!(!sampled.contains(name), "HELP after samples: {name}");
                continue;
            }
            if let Some(rest) = line.strip_prefix("# TYPE ") {
                let (name, ty) = rest.split_once(' ').expect("TYPE has a type");
                assert!(valid_name(name), "{line}");
                assert_eq!(ty, "gauge", "{line}");
                assert!(types.insert(name.to_string()), "TYPE twice: {name}");
                assert!(!sampled.contains(name), "TYPE after samples: {name}");
                continue;
            }
            assert!(!line.starts_with('#'), "unexpected comment: {line}");
            let name_end = line.find(['{', ' ']).expect("sample has a value");
            let name = &line[..name_end];
            assert!(valid_name(name), "{line}");
            assert!(types.contains(name) && helps.contains(name), "sample before its TYPE/HELP: {line}");
            let mut rest = &line[name_end..];
            let mut labels = Vec::new();
            if let Some(r) = rest.strip_prefix('{') {
                let mut chars = r.char_indices().peekable();
                loop {
                    let start = chars.peek().expect("unterminated labels").0;
                    let eq = loop {
                        let (i, c) = chars.next().expect("label without =");
                        if c == '=' {
                            break i;
                        }
                    };
                    let lname = &r[start..eq];
                    assert!(valid_name(lname) && !lname.contains(':'), "label name {lname:?}");
                    assert_eq!(chars.next().map(|x| x.1), Some('"'), "label value not quoted");
                    let mut value = String::new();
                    loop {
                        match chars.next().expect("unterminated label value").1 {
                            '"' => break,
                            '\\' => match chars.next().expect("dangling escape").1 {
                                '\\' => value.push('\\'),
                                '"' => value.push('"'),
                                'n' => value.push('\n'),
                                c => panic!("invalid escape \\{c}"),
                            },
                            '\n' => panic!("raw line feed in a label value"),
                            c => value.push(c),
                        }
                    }
                    labels.push((lname.to_string(), value));
                    match chars.next().expect("labels not closed") {
                        (_, ',') => continue,
                        (i, '}') => {
                            rest = &r[i + 1..];
                            break;
                        }
                        (_, c) => panic!("unexpected {c:?} after a label"),
                    }
                }
            }
            let value = rest.strip_prefix(' ').expect("one space before the value");
            assert!(!value.contains(' '), "no timestamp expected: {line}");
            let v: f64 = value.parse().unwrap_or_else(|_| panic!("value {value:?}"));
            let mut key: Vec<_> = labels.clone();
            key.sort();
            assert!(series.insert((name.to_string(), key)), "duplicate series: {line}");
            sampled.insert(name.to_string());
            samples.push((name.to_string(), labels, v));
        }
        assert_eq!(helps, types, "every family has HELP and TYPE");
        assert_eq!(helps, sampled, "no family without a sample");
        samples
    }

    /// The same text through a real parser (the `prometheus-parse` crate). It skips lines
    /// it cannot read, so the sample count is compared too.
    fn parse_real(text: &str) -> prometheus_parse::Scrape {
        let scrape = prometheus_parse::Scrape::parse(text.lines().map(|l| Ok(l.to_string()))).unwrap();
        let sample_lines = text.lines().filter(|l| !l.starts_with('#')).count();
        assert_eq!(scrape.samples.len(), sample_lines, "a line was not understood");
        for s in &scrape.samples {
            assert!(matches!(s.value, prometheus_parse::Value::Gauge(_)), "{s:?}");
        }
        scrape
    }

    #[test]
    fn full_exposition_is_exact_and_parses() {
        let snap = settled_store().snapshot(601_000);
        let pairs = [("device", "living-room")];
        let text = render(&snap, true, ConstLabels::new(&pairs).unwrap());
        assert_eq!(text, FULL);
        let samples = strict_parse(&text);
        assert_eq!(samples.len(), 8);
        let scrape = parse_real(&text);
        let get = |n: &str| match scrape.samples.iter().find(|s| s.metric == n).unwrap().value {
            prometheus_parse::Value::Gauge(v) => v,
            _ => unreachable!(),
        };
        assert_eq!(get(name::TEMPERATURE_CELSIUS), 19.46);
        assert_eq!(get(name::CO2_PPM), 415.0);
        assert_eq!(get(name::PM25_UGM3), 8.5);
        assert_eq!(scrape.docs[name::AIR_QUALITY], family(Quantity::AirQuality).1);
        assert_eq!(scrape.samples[0].labels.get("device"), Some("living-room"));
    }

    #[test]
    fn without_labels() {
        let snap = settled_store().snapshot(601_000);
        let text = render(&snap, true, ConstLabels::NONE);
        assert!(text.contains("\nalpstuga_up 1\n"), "{text}");
        assert!(text.contains("\nalpstuga_co2_ppm 415\n"), "{text}");
        assert_eq!(strict_parse(&text).len(), 8);
        parse_real(&text);
    }

    #[test]
    fn stale_values_are_omitted() {
        let mut store = settled_store();
        // Only CO2 keeps being reported; the others are not confirmed for 210 s.
        store.apply(cluster::CO2, ATTR_MEASURED_VALUE, RawValue::Float(430.0), 700_000);
        let snap = store.snapshot(589_000 + 210_001);
        let text = render(&snap, true, ConstLabels::NONE);
        let names: Vec<String> = strict_parse(&text).into_iter().map(|s| s.0).collect();
        assert_eq!(names, [name::UP, name::SUBSCRIPTION_ESTABLISHED, name::BRIDGE_UPTIME_SECONDS, name::CO2_PPM]);
        assert!(text.contains("\nalpstuga_up 1\n"));
        assert!(!text.contains("temperature"), "not even HELP/TYPE: {text}");
        parse_real(&text);
        // Everything stale: the device is down, the subscription not yet declared lost.
        let snap = store.snapshot(700_000 + 210_001);
        let text = render(&snap, true, ConstLabels::NONE);
        assert_eq!(strict_parse(&text).len(), 3);
        assert!(text.contains("\nalpstuga_up 0\n"), "{text}");
        assert!(text.contains("\nalpstuga_subscription_established 1\n"), "{text}");
    }

    #[test]
    fn warming_up_values_are_omitted() {
        let store = settled_store();
        let snap = store.snapshot(60_999);
        assert!(snap.warming_up);
        let text = render(&snap, true, ConstLabels::NONE);
        let samples = strict_parse(&text);
        assert_eq!(samples.len(), 3, "{text}");
        assert_eq!(samples[0], (name::UP.to_string(), vec![], 1.0), "the device is up, its values settle");
        assert_eq!(strict_parse(&render(&store.snapshot(61_000), true, ConstLabels::NONE)).len(), 8);
    }

    #[test]
    fn nothing_yet() {
        let snap = Store::new().snapshot(5_000);
        let text = render(&snap, false, ConstLabels::NONE);
        assert_eq!(
            text,
            "\
# HELP alpstuga_up 1 when the subscription to the ALPSTUGA is established and at least one of its values is fresh, else 0.
# TYPE alpstuga_up gauge
alpstuga_up 0
# HELP alpstuga_subscription_established 1 when the Matter subscription to the ALPSTUGA is established, else 0.
# TYPE alpstuga_subscription_established gauge
alpstuga_subscription_established 0
# HELP alpstuga_bridge_uptime_seconds Seconds since the bridge booted.
# TYPE alpstuga_bridge_uptime_seconds gauge
alpstuga_bridge_uptime_seconds 601
"
        );
        parse_real(&text);
        // Fresh values but no subscription (lost, values not yet stale): up is 0.
        let text = render(&settled_store().snapshot(100_000), false, ConstLabels::NONE);
        assert!(text.contains("\nalpstuga_up 0\n"), "{text}");
    }

    #[test]
    fn null_error_and_unknown_values_are_omitted() {
        let mut store = settled_store();
        store.apply(cluster::TEMPERATURE, ATTR_MEASURED_VALUE, RawValue::Null, 590_000);
        store.apply(cluster::RELATIVE_HUMIDITY, ATTR_MEASURED_VALUE, RawValue::Status(0x86), 590_000);
        store.apply(cluster::AIR_QUALITY, ATTR_MEASURED_VALUE, RawValue::Int(0), 590_000);
        let text = render(&store.snapshot(601_000), true, ConstLabels::NONE);
        let names: Vec<String> = strict_parse(&text).into_iter().map(|s| s.0).collect();
        assert_eq!(names, [name::UP, name::SUBSCRIPTION_ESTABLISHED, name::BRIDGE_UPTIME_SECONDS, name::CO2_PPM, name::PM25_UGM3]);
    }

    #[test]
    fn units_are_converted_or_omitted() {
        let render_with = |co2_unit: i64, co2: f32, pm_unit: i64, pm: f32| {
            let mut s = settled_store();
            s.apply(cluster::CO2, ATTR_MEASURED_VALUE, RawValue::Float(co2), 590_000);
            s.apply(cluster::PM25, ATTR_MEASURED_VALUE, RawValue::Float(pm), 590_000);
            // The units come in a full report (which restarts the warm-up)…
            s.apply(cluster::CO2, ATTR_MEASUREMENT_UNIT, RawValue::Int(co2_unit), 590_000);
            s.apply(cluster::PM25, ATTR_MEASUREMENT_UNIT, RawValue::Int(pm_unit), 590_000);
            // …so render once it is over.
            let text = render(&s.snapshot(650_000), true, ConstLabels::NONE);
            strict_parse(&text);
            parse_real(&text);
            text
        };
        let t = render_with(1, 415_000.0, 3, 0.5); // ppb, mg/m3
        assert!(t.contains("\nalpstuga_co2_ppm 415\n"), "{t}");
        assert!(t.contains("\nalpstuga_pm25_ugm3 500\n"), "{t}");
        let t = render_with(2, 412_700_000.0, 5, 8_500.0); // ppt, ng/m3
        assert!(t.contains("\nalpstuga_co2_ppm 412.7\n"), "{t}");
        assert!(t.contains("\nalpstuga_pm25_ugm3 8.5\n"), "{t}");
        let t = render_with(42, 415.0, 6, 1000.0); // unknown unit, particles/m3: never guessed
        assert!(!t.contains("co2") && !t.contains("pm25"), "{t}");
        let t = render_with(0, 415.0, 3, f32::MAX); // mg/m3 → µg/m3 overflows: omitted
        assert!(t.contains("alpstuga_co2_ppm 415\n") && !t.contains("pm25"), "{t}");
    }

    #[test]
    fn label_values_are_escaped() {
        let snap = settled_store().snapshot(601_000);
        let pairs = [("device", "a\\b\"c\nd é}{,="), ("room", "")];
        let text = render(&snap, true, ConstLabels::new(&pairs).unwrap());
        assert!(text.contains("alpstuga_up{device=\"a\\\\b\\\"c\\nd é}{,=\",room=\"\"} 1\n"), "{text}");
        let samples = strict_parse(&text);
        assert_eq!(samples.len(), 8);
        for (_, labels, _) in &samples {
            assert_eq!(labels[0], ("device".to_string(), "a\\b\"c\nd é}{,=".to_string()));
            assert_eq!(labels[1], ("room".to_string(), String::new()));
        }
        let scrape = parse_real(&text);
        assert_eq!(scrape.samples[0].labels.get("device"), Some("a\\b\"c\nd é}{,="));
    }

    #[test]
    fn label_names_are_checked() {
        assert_eq!(ConstLabels::new(&[("device", "x"), ("_ok", "y"), ("A9", "z")]).map(|_| ()), Ok(()));
        assert_eq!(ConstLabels::new(&[("9device", "x")]), Err(LabelError::InvalidName));
        assert_eq!(ConstLabels::new(&[("de-vice", "x")]), Err(LabelError::InvalidName));
        assert_eq!(ConstLabels::new(&[("de:vice", "x")]), Err(LabelError::InvalidName));
        assert_eq!(ConstLabels::new(&[("", "x")]), Err(LabelError::InvalidName));
        assert_eq!(ConstLabels::new(&[("é", "x")]), Err(LabelError::InvalidName));
        assert_eq!(ConstLabels::new(&[("__name__", "x")]), Err(LabelError::ReservedName));
        assert_eq!(ConstLabels::new(&[("a", "x"), ("a", "y")]), Err(LabelError::Duplicate));
    }

    #[test]
    fn help_texts_need_no_escaping() {
        for t in [HELP_UP, HELP_ESTABLISHED, HELP_UPTIME].into_iter().chain(Quantity::ALL.map(|q| family(q).1)) {
            assert!(t.is_ascii() && !t.contains('\\') && !t.contains('\n'), "{t}");
        }
    }

    #[test]
    fn worst_case_fits_and_small_buffer_fails() {
        let mut store = settled_store();
        store.apply(cluster::TEMPERATURE, ATTR_MEASURED_VALUE, RawValue::Int(-27315), 590_000);
        store.apply(cluster::RELATIVE_HUMIDITY, ATTR_MEASURED_VALUE, RawValue::Int(9999), 590_000);
        store.apply(cluster::CO2, ATTR_MEASURED_VALUE, RawValue::Float(f32::MAX), 590_000);
        store.apply(cluster::PM25, ATTR_MEASURED_VALUE, RawValue::Float(f32::MIN_POSITIVE), 590_000);
        store.apply(cluster::AIR_QUALITY, ATTR_MEASURED_VALUE, RawValue::Int(6), 590_000);
        let snap = store.snapshot(600_000);
        let exp = Exposition {
            snapshot: &snap,
            subscription_established: true,
            uptime_ms: u64::MAX,
            labels: ConstLabels::NONE,
        };
        let mut buf = [0u8; MAX_LEN_WITHOUT_LABELS];
        let mut out = FixedBuf::new(&mut buf);
        exp.write(&mut out).unwrap();
        assert!(out.len() < MAX_LEN_WITHOUT_LABELS, "{}", out.len());
        assert_eq!(strict_parse(out.as_str()).len(), 8);
        let mut small = [0u8; 200];
        assert!(exp.write(&mut FixedBuf::new(&mut small)).is_err());
    }
}
