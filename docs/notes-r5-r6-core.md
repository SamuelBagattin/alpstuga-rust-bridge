# Notes: hardware-independent logic of R5 and R6, and the R7 CI

_Written 2026-12-21, during R4 (commissioning). Everything here is pure
`core/` logic, tested on the host; at the time of writing none of it had run on the
board. The R5 and R6 firmware work wires it to rs-matter and picoserve._

The reference is the C firmware's store, subscription and publication code
and their host tests (unpublished). Its applicable test cases are
ported.

## What is in `core/`

| Module | Stage | Role |
|---|---|---|
| `store` | R5 | Last value of each quantity: type and range checks, units read from the device, null, staleness, warm-up |
| `subscription` | R5 | Liveness and resubscription as a state machine: events in, actions out, no I/O, no clock |
| `api_json` | R6 | `GET /api/v1/measurements`, one line of JSON |
| `prometheus` | R6 | `GET /metrics`, Prometheus text format 0.0.4 |

Both encoders write into any `core::fmt::Write`; the firmware uses `health::FixedBuf`
over a static buffer. The CI workflow is `.github/workflows/ci.yml` at the
repository root.

### Public API (signatures)

```rust
// store
pub const ENDPOINT: u16 = 1;
pub mod cluster { AIR_QUALITY = 0x005B, TEMPERATURE = 0x0402, RELATIVE_HUMIDITY = 0x0405, CO2 = 0x040D, PM25 = 0x042A }
pub const ATTR_MEASURED_VALUE: u32 = 0x0000;
pub const ATTR_MEASUREMENT_UNIT: u32 = 0x0008;
pub const SUBSCRIBED_PATHS: [(u32, u32); 7];     // (cluster, attribute) on ENDPOINT
pub const STALE_MARGIN_MS: u64 = 30_000;
pub const WARMUP_MS: u64 = 60_000;
pub enum Quantity { Temperature, RelativeHumidity, Co2, Pm25, AirQuality }
    pub const COUNT: usize; pub const ALL: [Quantity; 5];
    pub const fn index(self) -> usize; pub const fn bit(self) -> u8; pub const fn cluster(self) -> u32;
    pub const fn from_path(cluster: u32, attribute: u32) -> Option<Self>; pub const fn as_str(self) -> &'static str;
pub enum Unit { Unknown, Ppm, Ppb, Ppt, MgM3, UgM3, NgM3, ParticlesM3, BqM3, Celsius, Percent, AirQualityEnum }
    pub const fn from_matter(measurement_unit: i64) -> Self; pub const fn as_str(self) -> Option<&'static str>;
pub enum RawValue { Null, Int(i64), Float(f32), Status(u8) }
pub enum Value { Null, Hundredths(i32), Float(f32), AirQuality(u8) }
    pub fn write_number<W: Write>(&self, out: &mut W) -> fmt::Result;
pub fn write_hundredths<W: Write>(out: &mut W, h: i32) -> fmt::Result;
pub fn write_f32<W: Write>(out: &mut W, f: f32) -> fmt::Result;
pub const fn air_quality_label(v: u8) -> Option<&'static str>;
pub const fn stale_after_ms(max_interval_s: u16) -> u64;
pub enum Applied { Ignored, Invalid, Error, Unchanged, Changed, Unit }
pub struct Store;
    pub const fn new() -> Self;
    pub fn subscription_established(&mut self, now_ms: u64, max_interval_s: u16);
    pub fn apply(&mut self, cluster: u32, attribute: u32, value: RawValue, now_ms: u64) -> Applied;
    pub fn confirm(&mut self, now_ms: u64);
    pub fn warming_up(&self, now_ms: u64) -> bool;
    pub fn unit(&self, q: Quantity) -> Unit;
    pub fn max_interval_s(&self) -> u16; pub fn stale_after(&self) -> u64; pub fn invalid_count(&self) -> u32;
    pub fn reading(&self, q: Quantity, now_ms: u64) -> Reading;
    pub fn snapshot(&self, now_ms: u64) -> Snapshot;
    pub fn update_staleness(&mut self, now_ms: u64) -> Transitions;
pub struct Reading { quantity, value: Option<Value>, unit, age_ms: Option<u64>, stale: bool, error: Option<u8>, reports: u32, changed_age_ms: Option<u64> }
    pub fn is_fresh(&self) -> bool; pub fn publishable(&self, warming_up: bool) -> bool;
pub struct Snapshot { readings: [Reading; 5], warming_up: bool }      // Copy
    pub fn get(&self, q: Quantity) -> &Reading; pub fn any_fresh(&self) -> bool;
pub struct Transitions { newly_stale: u8, refreshed: u8 }

// subscription
pub const MIN_INTERVAL_S: u16 = 60; pub const MAX_INTERVAL_S: u16 = 180;
pub const LIVENESS_MARGIN_MS: u64 = 73_000; pub const BACKOFF_BASE_MS: u64 = 5_000;
pub const BACKOFF_CAP_MS: u64 = 300_000; pub const ATTEMPT_TIMEOUT_MS: u64 = 90_000;
pub struct Config { min_interval_s, max_interval_s, liveness_margin_ms, backoff_base_ms, backoff_cap_ms, attempt_timeout_ms }
    pub const DEFAULT: Config;
    pub const fn liveness_timeout_ms(&self, max_interval_s: u16) -> u64;
    pub const fn backoff_cap(&self, retry: u32) -> u64;
    pub const fn backoff_delay(&self, retry: u32, random: u32) -> u64;
pub enum State { Idle, Connecting, Established, Lost }     // as_str
pub enum Failure { CaseFailed, SubscribeFailed, AttemptTimeout, LivenessTimeout }   // as_str
pub enum Event { Start, Stop, CaseEstablished, CaseFailed,
                 SubscribeEstablished { subscription_id: u32, max_interval_s: u16 }, SubscribeFailed,
                 Report { subscription_id: u32 }, TimerFired { token: u32 } }
pub enum Action { StartCase, DropSession,
                  SendSubscribe { min_interval_s: u16, max_interval_s: u16, keep_subscriptions: bool },
                  ArmTimer { token: u32, after_ms: u64 }, CancelTimer,
                  StoreEstablished { max_interval_s: u16 }, StoreConfirm }
pub struct Actions;   pub const CAPACITY: usize = 3; pub fn as_slice(&self) -> &[Action]; pub fn is_empty(&self) -> bool; // &Actions: IntoIterator
pub trait RandomSource { fn next_u32(&mut self) -> u32; }   // implemented for any FnMut() -> u32
pub struct Subscription;
    pub const fn new(cfg: Config) -> Self;    // Default = Config::DEFAULT
    pub fn handle<R: RandomSource + ?Sized>(&mut self, now_ms: u64, event: Event, rng: &mut R) -> Actions;
    pub fn state(&self) -> State; pub fn config(&self) -> &Config;
    pub fn status(&self, now_ms: u64) -> Status;
pub struct Status { state, since_ms, subscription_id: Option<u32>, max_interval_s: Option<u16>, retries: u32,
                    last_failure: Option<Failure>, next_attempt_in_ms: Option<u64>, last_report_age_ms: Option<u64>,
                    established_count: u32, lost_count: u32 }

// api_json
pub const CONTENT_TYPE: &str = "application/json";
pub const MAX_LEN: usize = 1024;
pub struct Measurements<'a> { pub snapshot: &'a Snapshot, pub subscription: &'a Status }
    pub fn write_json<W: Write>(&self, out: &mut W) -> fmt::Result;

// prometheus
pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";
pub const MAX_LEN_WITHOUT_LABELS: usize = 1536;
pub mod name { UP, SUBSCRIPTION_ESTABLISHED, BRIDGE_UPTIME_SECONDS, TEMPERATURE_CELSIUS,
               RELATIVE_HUMIDITY_PERCENT, CO2_PPM, PM25_UGM3, AIR_QUALITY }
pub const fn family(q: Quantity) -> (&'static str, &'static str);   // (name, help)
pub enum LabelError { InvalidName, ReservedName, Duplicate }
pub struct ConstLabels<'a>;  pub const NONE; pub fn new(pairs: &'a [(&'a str, &'a str)]) -> Result<Self, LabelError>;
pub fn write_label_value<W: Write>(out: &mut W, v: &str) -> fmt::Result;
pub struct Exposition<'a> { pub snapshot: &'a Snapshot, pub subscription_established: bool, pub uptime_ms: u64, pub labels: ConstLabels<'a> }
    pub fn write<W: Write>(&self, out: &mut W) -> fmt::Result;
```

## Design choices

1. **Every report of the live subscription confirms all values, not only empty
   keep-alives.** Matter reports every change of a subscribed attribute, so a report
   proves the values it does not carry are still current. This is also what the C
   firmware did: CHIP calls `OnSubscriptionStillActive` after **every** report, and
   that is where its store confirmed the values. It matters here because the ALPSTUGA reports
   every minute (temperature and CO₂ change each minute) and the C firmware saw **no
   empty keep-alive in over an hour**: confirming only on empty keep-alives would mark
   an unchanged humidity or air quality stale after 210 s. In the machine, a report of
   the live subscription returns `Action::StoreConfirm`.
2. **The warm-up is global, not per value.** Nothing is published while
   `now - start < 60 s`, `start` being the last establishment or the last
   `MeasurementUnit` received; before any establishment, nothing is published either
   (the C firmware's `PUB_MATTER_NOT_ESTABLISHED`). A per-value rule ("a value received
   during the warm-up stays unpublished until a new report replaces it") was rejected:
   Matter reports only changes, so an air quality that stays "good" would never be
   published.
3. **Any valid `MeasurementUnit` restarts the warm-up**, the priming included (the
   establishment restarts it a few milliseconds later anyway). The store does not need
   to know whether a report is the priming.
4. **Liveness margin fixed at 73 s** (180 s + 73 s = the 253 s measured). CHIP derives
   it from the session's MRP parameters; rs-matter has no equivalent to reuse, so the
   measured value is pinned and `Config` makes it adjustable.
5. **The session is dropped only when it is suspect**: liveness timeout, attempt
   timeout, subscribe failure. Not after a CASE failure (there is no session), and not
   before each attempt: a session the device opened by itself to resume its
   subscription must survive. Every attempt still runs CASE (`StartCase`).
6. **A report of the last subscription revives a lost subscription.** If liveness fired
   (our side was down) but the device kept the subscription, or resumed it by itself
   after a restart, its reports carry the old subscription ID: the machine goes back to
   `Established` and cancels the backoff instead of resubscribing.
7. **A timeout bounds each phase of an attempt** (CASE, then subscribe; 90 s each), so
   the machine never waits forever for an outcome the glue never reports. The C
   firmware saw ~45 s of DNS-SD resolution per failed attempt and an establishment
   ~54 s after boot, both inside the bound.
8. **One timer, with tokens.** A `TimerFired` whose token is not the last one armed is
   ignored, so the glue need not worry about a timer firing while it is re-armed.
9. **`/metrics` leaves out any value that is not fresh**: absent, stale, null, in error
   or warming up; the whole family goes (no HELP/TYPE without a sample). An air quality
   of 0 (`Unknown`) is left out too: exported, 0 would read as better than "good". In
   JSON everything is shown and flagged (`stale`, `warming_up`, `error`, `value: null`).
10. **Units of `/metrics`.** The names fix the units (`_ppm`, `_ugm3`), but the device
    declares its own. Conversions exact by definition are applied in `f32` (ppb and ppt
    to ppm, mg/m³ and ng/m³ to µg/m³); anything else (unknown unit, particles/m³) is
    left out, never guessed. JSON gives the value in the device's own unit.
11. **`alpstuga_up` = subscription established and at least one value fresh** (warm-up
    aside: during the warm-up the device is up, its values are just held back).
12. **Numbers**: temperature and humidity are kept as exact hundredths and printed
    without trailing zeros (`19.46`, `61.9`, `100`); concentrations are `f32` printed in
    their shortest round-trip form (`412.7`, never `412.70001220703125`), which Rust
    never writes with an exponent, so the same text is valid JSON and Prometheus.

## What the R5 firmware glue must do

All times are `embassy_time::Instant::now().as_millis()`.

- **Subscribe request**: on `Action::SendSubscribe`, subscribe on endpoint
  `store::ENDPOINT` to `store::SUBSCRIBED_PATHS`, with the given intervals and
  `KeepSubscriptions = false` (rs-matter: `exchange.subscribe_with(…)`).
- **Every attribute of every report** (priming chunks and later reports alike): decode
  the TLV for its path and call `store.apply(cluster, attribute, raw, now)`:
  - integers (`int16`, `uint16`, `enum8`) → `RawValue::Int`;
  - a TLV float → `RawValue::Float` (a TLV double narrowed to `f32`);
  - TLV null → `RawValue::Null`;
  - an `AttributeStatus` → `RawValue::Status(code)`.
  Log `Applied::Invalid` and `Applied::Error`; `Applied::Unit` outside the priming
  means the device restarted.
- **The end of each report after the priming**, empty or not:
  `sub.handle(now, Event::Report { subscription_id }, &mut rng)`. Priming chunks send
  no `Report` (in `Connecting` it would be ignored anyway).
- **Outcomes**: CASE initiator → `CaseEstablished` / `CaseFailed`;
  `SubscribeOutcome::Established { subscription_id, max_int }` →
  `SubscribeEstablished`; any error of the subscribe exchange → `SubscribeFailed`.
  Send `Start` once the device is commissioned and the network is up.
- **Actions**, in order: `StartCase` (resolve the node through the R4 resolver, then
  CASE), `DropSession` (drop the session with the peer and abort exchanges in flight),
  `StoreEstablished { max_interval_s }` → `store.subscription_established(now, max)`,
  `StoreConfirm` → `store.confirm(now)`, `ArmTimer` / `CancelTimer` → the one timer.
- **Timer**: keep `Option<(token, deadline)>`; the task `select`s between the event
  channel and `Timer::at(deadline)` and sends `TimerFired { token }` when it expires.
- **RNG**: a closure over esp-hal's `Rng` (TRNG) implements `RandomSource`.
- **Logs**: `store.update_staleness(now)` once per second gives each staleness
  transition once; `sub.status(now)` for a periodic status line.
- **Sharing with HTTP**: keep `Store` and `Subscription` behind one blocking mutex; a
  handler copies `store.snapshot(now)` and `sub.status(now)` out (both are `Copy`, a
  few hundred bytes), releases the lock, then renders.

## What the R6 firmware glue must do

- `GET /api/v1/measurements`: `api_json::Measurements { snapshot, subscription }`
  rendered into a `FixedBuf` over a static buffer of `api_json::MAX_LEN` bytes;
  `Content-Type: api_json::CONTENT_TYPE`.
- `GET /metrics`: `prometheus::Exposition { snapshot, subscription_established:
  status.state == State::Established, uptime_ms, labels }`, buffer of
  `MAX_LEN_WITHOUT_LABELS` + per constant label 8 × (name + escaped value + 4) bytes;
  `Content-Type: prometheus::CONTENT_TYPE`. Build `ConstLabels` once at boot (e.g.
  `device="<name>"` from configuration); `ConstLabels::NONE` is fine too.
- **Put both buffers in PSRAM and hand picoserve a `&str`**: R3 showed that a body
  copied through picoserve's generic layers costs tens of kilobytes of main stack.
- A rendering error (`fmt::Error`) means the buffer is too small: answer 500 and log
  it; it cannot happen with the sizes above (the worst cases are tested).

## In PLAN.md: wrong or ambiguous

1. **"the empty keep-alive must count as a confirmation"** is true but not enough: with
   the ALPSTUGA there are no empty keep-alives in practice (a report every minute), so
   **any** report of the live subscription must confirm all values (choice 1). The C
   firmware did so through CHIP's `OnSubscriptionStillActive`, which runs after every
   report.
2. **The liveness margin** is given as a measurement (253 s) without its rule; it is
   pinned at 73 s (choice 4). Worth re-measuring with rs-matter's MRP parameters.
3. **"start-up values are discarded"** does not say whether the rule is per value or
   global; global is the only safe reading (choice 2).
4. **R6 does not define `alpstuga_up`** (choice 11) nor what to do with a unit that
   differs from the metric's (choice 10) or with `AirQuality = 0` (choice 9).
5. **"drop the CASE session for the peer, CASE again"** on every resubscription would
   also drop a session the device opened to resume its subscription; CHIP itself only
   re-establishes CASE after a timeout. The session is dropped when suspect (choice 5).
6. **R7 "a firmware build with the espup toolchain"** needs more than espup on the
   runner: `openthread-sys` 0.5.0 ships no prebuilt libraries for Xtensa, so OpenThread
   is compiled from C by CMake with the Xtensa GCC, and its bindings are generated with
   espup's libclang. The `ubuntu-24.04` image has CMake and make.

## CI (R7)

`.github/workflows/ci.yml`, on every push and pull request. Jobs:
- `core`: Rust 1.100.1, `cargo test --locked`, `cargo clippy -p alpstuga-bridge-core
  --all-targets -- -D warnings`, and clippy with `--features defmt`;
- `firmware`: espup 0.19.0, `espup install --targets esp32s3 --toolchain-version
  1.100.0.0 --crosstool-toolchain-version 16.1.0_20260609`, then `cargo build --release
  --locked` from `firmware/` with the export file sourced.

Checked by reading and with `actionlint`; at publication it had not run on GitHub yet.
The `/metrics` tests use the `prometheus-parse` crate (dev-dependency, Apache-2.0) and a
strict line-by-line reader of the text format written for the tests; `promtool` was not
available on the Mac.
