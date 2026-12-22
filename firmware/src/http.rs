//! HTTP server on the wired interface (picoserve), port 80.
//!
//! Three routes:
//! - `GET /health`: status of the firmware, the wired network, Thread and commissioning;
//! - `GET /api/v1/measurements` (stage R6): the latest value of each quantity, its unit,
//!   age and staleness, and the subscription's state, as JSON;
//! - `GET /metrics` (stage R6): the same values in the Prometheus text format, fresh
//!   values only.
//!
//! Each server task handles one connection at a time; [`TASKS`] tasks run in parallel so one slow client cannot hold the API.
//! Every phase has a timeout (picoserve `Timeouts` below, plus the TCP socket timeout
//! picoserve sets): a client that connects and never sends is dropped after
//! `START_READ`, one that stops mid-request after `READ`.

use core::fmt;

use alpstuga_bridge_core::health::{Health, ThreadStatus};
use alpstuga_bridge_core::subscription::State;
use alpstuga_bridge_core::{api_json, prometheus};
use defmt::warn;
use embassy_executor::Spawner;
use embassy_net::Stack;
use embassy_time::{Duration, Instant};
use picoserve::response::{Content, IntoResponse, StatusCode};
use picoserve::routing::get;

/// Number of server tasks (concurrent connections).
///
/// A task stays busy about 1 s after each response: picoserve closes first (HTTP
/// `Connection: close`), the client closes at the same moment, and in that simultaneous
/// close macOS acknowledges our FIN only inside a retransmission of its own FIN, a
/// segment smoltcp drops as a duplicate (RFC 793), so smoltcp resends its FIN after its
/// initial 1 s RTO (traced on the board, see docs/PLAN.md, R1). The client has its
/// answer in ~20 ms; only the server task waits. Three tasks keep a listener free while
/// one client idles (dropped after `start_read_request`, 5 s).
pub const TASKS: usize = 3;

/// HTTP port.
const PORT: u16 = 80;

/// Largest `/health` body (the worst case is tested in `core::health`).
const HEALTH_MAX: usize = alpstuga_bridge_core::health::MAX_LEN;

/// Largest `/api/v1/measurements` body (the worst case is tested in `core::api_json`).
const MEASUREMENTS_MAX: usize = api_json::MAX_LEN;

/// Largest `/metrics` body, with no constant labels (the worst case is tested in
/// `core::prometheus`).
const METRICS_MAX: usize = prometheus::MAX_LEN_WITHOUT_LABELS;

/// Timeouts of every phase of a connection.
const CONFIG: picoserve::Config = picoserve::Config::new(picoserve::Timeouts {
    // A client that connects and never sends is dropped after this.
    start_read_request: Duration::from_secs(5),
    persistent_start_read_request: Duration::from_secs(1),
    // A client that stops in the middle of a request.
    read_request: Duration::from_secs(3),
    // A client that stops reading the response.
    write: Duration::from_secs(3),
});

/// Starts the server tasks.
pub fn start(spawner: Spawner, stack: Stack<'static>) {
    for id in 0..TASKS {
        spawner.spawn(server(id, stack).unwrap());
    }
    defmt::info!("http: {} server tasks on port {}", TASKS, PORT);
}

#[embassy_executor::task(pool_size = TASKS)]
async fn server(id: usize, stack: Stack<'static>) -> ! {
    // Each task builds its own router: it is a few bytes, and it avoids naming the
    // router's type to share one instance across tasks.
    let app = picoserve::Router::new()
        .route("/health", get(move || async move { health(stack) }))
        .route("/api/v1/measurements", get(|| async { measurements() }))
        .route("/metrics", get(|| async { metrics() }));
    let mut http_buf = [0u8; 1024];
    let mut tcp_rx = [0u8; 1024];
    let mut tcp_tx = [0u8; 1536];
    loop {
        // Only returns on a shutdown signal, which this server never sends.
        let _ = picoserve::Server::new(&app, &CONFIG, &mut http_buf)
            .listen_and_serve(id, stack, PORT, &mut tcp_rx, &mut tcp_tx)
            .await;
    }
}

type PsramVec = allocator_api2::vec::Vec<u8, esp_alloc::ExternalMemory>;

/// A body rendered straight into a PSRAM buffer. picoserve moves the response by value
/// through many generic layers: a 1.5 KB inline buffer gave its `/health` handler a
/// 26 KB stack frame and cost ~60 KB of main stack per request (stage R3). Moving a
/// pointer costs nothing, and rendering into PSRAM puts no buffer on the stack at all.
struct Body {
    content_type: &'static str,
    data: PsramVec,
}

impl Content for Body {
    fn content_type(&self) -> &'static str {
        self.content_type
    }

    fn content_length(&self) -> usize {
        self.data.len()
    }

    async fn write_content<W: picoserve::io::Write>(self, writer: W) -> Result<(), W::Error> {
        self.data.as_slice().write_content(writer).await
    }
}

/// A `fmt::Write` sink over a PSRAM buffer of at most `max` bytes. Writing past `max`
/// fails with `fmt::Error` instead of truncating.
struct PsramText {
    data: PsramVec,
    max: usize,
}

impl fmt::Write for PsramText {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.data.len() + s.len() > self.max {
            return Err(fmt::Error);
        }
        self.data.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

/// Renders a body of at most `max` bytes with `write`; 500 if it does not fit (the
/// sizes above hold the tested worst cases, so this is a bug if it happens).
fn render(
    what: &'static str,
    content_type: &'static str,
    max: usize,
    write: impl FnOnce(&mut PsramText) -> fmt::Result,
) -> Result<Body, (StatusCode, &'static str)> {
    let mut out = PsramText { data: PsramVec::with_capacity_in(max, esp_alloc::ExternalMemory), max };
    match write(&mut out) {
        Ok(()) => Ok(Body { content_type, data: out.data }),
        Err(_) => {
            warn!("http: {} document larger than {} B", what, max);
            Err((StatusCode::INTERNAL_SERVER_ERROR, "document too large\n"))
        }
    }
}

/// `GET /api/v1/measurements`.
fn measurements() -> impl IntoResponse {
    let (snapshot, subscription) = crate::measure::views(crate::measure::now_ms());
    let doc = api_json::Measurements { snapshot: &snapshot, subscription: &subscription };
    render("/api/v1/measurements", api_json::CONTENT_TYPE, MEASUREMENTS_MAX, |w| doc.write_json(w))
}

/// `GET /metrics`.
fn metrics() -> impl IntoResponse {
    let now = crate::measure::now_ms();
    let (snapshot, subscription) = crate::measure::views(now);
    let doc = prometheus::Exposition {
        snapshot: &snapshot,
        subscription_established: subscription.state == State::Established,
        uptime_ms: now,
        labels: prometheus::ConstLabels::NONE,
    };
    render("/metrics", prometheus::CONTENT_TYPE, METRICS_MAX, |w| doc.write(w))
}

fn health(stack: Stack<'static>) -> impl IntoResponse {
    let link = crate::net::link();
    let v6 = crate::net::ipv6(stack);
    let t = crate::thread::snapshot();
    let thread = t.running.then(|| ThreadStatus {
        role: t.role,
        channel: t.channel,
        pan_id: t.pan_id,
        ext_pan_id: t.ext_pan_id,
        network_name: (!t.network_name.is_empty()).then_some(t.network_name.as_str()),
        dataset_fingerprint: t.fingerprint,
        rloc16: t.rloc16,
        partition_id: t.partition_id,
        srp_server: t.srp,
        rcp: (!t.rcp.is_empty()).then_some(t.rcp.as_str()),
    });
    let commissioning = crate::commission::with_status(|c| c.clone());
    crate::pairing::with_status(|pairing| render("/health", "application/json", HEALTH_MAX, |w| Health {
        version: env!("CARGO_PKG_VERSION"),
        git: env!("GIT_REVISION"),
        stage: crate::STAGE,
        uptime_s: Instant::now().as_secs(),
        link: link.mode(),
        link_transitions: link.transitions(),
        mac: crate::net::eth_mac(),
        ipv4: crate::net::ipv4(stack),
        ipv6: &v6,
        thread,
        pairing: crate::ble::is_up().then_some(pairing),
        time_unix: crate::time::unix_now(),
        commissioning: Some(&commissioning),
    }
    .write_json(w)))
}
