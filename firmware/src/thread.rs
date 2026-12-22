//! Thread: OpenThread on the S3, the ESP32-H2 as radio co-processor over Spinel/UART.
//!
//! Start-up, with no console command:
//! 1. the settings saved in the `bridge_ot` partition are replayed into RAM
//!    (`persist.rs`);
//! 2. the H2 is reset through its `RESET` line and identified (version, EUI-64);
//! 3. the UART is split: RX drained by a high-priority task into a pipe, TX written by
//!    the Spinel driver (`uart.rs`); the `openthread` crate's `SpinelRadio` does the
//!    Spinel handshake;
//! 4. OpenThread starts and restores the saved dataset, if any. Without one, the bridge
//!    runs an MLE discovery on channel 25 and forms **its own network** there: network
//!    key, PSKc, PAN ID, extended PAN ID and mesh-local prefix all come from
//!    OpenThread's `otDatasetCreateNewNetwork`, i.e. from the hardware TRNG; a PAN ID
//!    or extended PAN ID already heard on the channel is drawn again;
//! 5. the SRP server is enabled (OpenThread's network-data publisher announces it once
//!    the bridge is attached) and Thread is enabled. Alone on its network, the bridge
//!    becomes leader.
//!
//! A monitor task follows OpenThread's state changes, logs role and SRP server
//! changes, and keeps a snapshot for `/health`. No secret is ever logged: the dataset
//! is reported as a public summary and an 8-byte SHA-256 fingerprint.

use core::cell::RefCell;

use alpstuga_bridge_core::health::MAX_RCP_VERSION;
use alpstuga_bridge_core::thread::{self as th, DatasetSummary, FINGERPRINT_LEN, Role, SrpState};
use defmt::{error, info, warn};
use embassy_executor::{SendSpawner, Spawner};
use embassy_futures::select::select;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::{Duration, Instant, Timer};
use esp_hal::gpio::{Level, Output};
use esp_hal::peripherals::{FLASH, GPIO7, GPIO8, GPIO17, GPIO18, UART1};
use esp_hal::rng::Trng;
use openthread::spinel::{SpinelRadio, SpinelRadioResources, UartSpinelTransport, UartTransportResources};
use openthread::sys;
use openthread::{Channels, DeviceRole, OpenThread, OtResources, Radio, Settings};
use static_cell::StaticCell;

use crate::h2::{self, Rcp};
use crate::persist;
use crate::uart::{self, SpinelUart};

/// The channel the bridge forms its network on (the maintainer's choice: the quietest
/// channel measured on the development site with an 802.15.4 energy scan). Change it
/// before the first boot: an existing network keeps the channel it was formed on.
pub const CHANNEL: u16 = 25;
/// Network name of the bridge's network (public, ≤ 16 bytes).
pub const NETWORK_NAME: &str = "alpstuga-bridge";
/// How many datasets to draw before giving up on avoiding identifiers already heard.
const FORMATION_ATTEMPTS: u32 = 5;
/// Period of the status line.
const REPORT_EVERY: Duration = Duration::from_secs(60);
/// Pause before the RCP handshake is tried again.
const RCP_RETRY: Duration = Duration::from_secs(5);

/// Pins and peripherals of the H2 link.
pub struct Pins {
    pub uart: UART1<'static>,
    pub rx: GPIO17<'static>,
    pub tx: GPIO18<'static>,
    pub reset: GPIO7<'static>,
    pub boot: GPIO8<'static>,
}

type Transport = UartSpinelTransport<'static, SpinelUart>;
type TheRadio = SpinelRadio<'static, Transport>;

/// What `/health` shows of Thread.
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// OpenThread is running.
    pub running: bool,
    pub role: Role,
    pub channel: Option<u16>,
    pub pan_id: Option<u16>,
    pub ext_pan_id: Option<[u8; 8]>,
    pub network_name: heapless::String<{ th::MAX_NETWORK_NAME }>,
    pub fingerprint: Option<[u8; FINGERPRINT_LEN]>,
    pub rloc16: Option<u16>,
    pub partition_id: Option<u32>,
    pub srp: Option<SrpState>,
    pub srp_port: Option<u16>,
    pub rcp: heapless::String<MAX_RCP_VERSION>,
}

impl Snapshot {
    /// Attached to a partition as router or leader (the bridge never stays a child).
    pub fn is_attached(&self) -> bool {
        matches!(self.role, Role::Router | Role::Leader)
    }

    const fn new() -> Self {
        Self {
            running: false,
            role: Role::Disabled,
            channel: None,
            pan_id: None,
            ext_pan_id: None,
            network_name: heapless::String::new(),
            fingerprint: None,
            rloc16: None,
            partition_id: None,
            srp: None,
            srp_port: None,
            rcp: heapless::String::new(),
        }
    }
}

static STATUS: Mutex<CriticalSectionRawMutex, RefCell<Snapshot>> = Mutex::new(RefCell::new(Snapshot::new()));

/// The latest Thread snapshot.
pub fn snapshot() -> Snapshot {
    STATUS.lock(|s| s.borrow().clone())
}

fn update(f: impl FnOnce(&mut Snapshot)) {
    STATUS.lock(|s| f(&mut s.borrow_mut()));
}

/// Brings Thread up, then runs OpenThread forever. Spawns the UART drain task on
/// `hi` (a high-priority interrupt executor) and the settings and monitor tasks on
/// `spawner`.
pub async fn run(spawner: Spawner, hi: SendSpawner, pins: Pins, flash: FLASH<'static>, rng: Trng, base_mac: [u8; 6]) -> ! {
    let boot = Instant::now();

    // 1. Settings first: OpenThread reads them during `OpenThread::new`.
    let (settings, store, loaded) = persist::load(flash);
    info!("thread: settings {}", loaded);

    // 2. The H2: hardware reset, version, EUI-64.
    let mut rcp = Rcp::new(pins.uart, pins.rx, pins.tx, pins.reset, pins.boot);
    let info = rcp.reset_and_identify().await;
    update(|s| s.rcp = info.version.clone());
    if !info.reset_seen || info.version.is_empty() {
        warn!("thread: the H2 did not identify itself cleanly; trying the Spinel handshake anyway");
    }
    let eui64 = info.eui64.unwrap_or_else(|| {
        let m = base_mac;
        let e = [m[0] ^ 0x02, m[1], m[2], 0xff, 0xfe, m[3], m[4], m[5]];
        warn!("thread: H2 gave no EUI-64; using one derived from the S3 MAC");
        e
    });

    // 3. UART: RX to the drain task, TX to the Spinel transport.
    let (uart, mut reset, _boot) = rcp.into_parts();
    let (rx, tx) = uart.into_blocking().split();
    hi.spawn(uart::rx_drain(rx).unwrap());
    static TRANSPORT_RES: StaticCell<UartTransportResources> = StaticCell::new();
    static RADIO_RES: StaticCell<SpinelRadioResources> = StaticCell::new();
    let transport = UartSpinelTransport::new(SpinelUart::new(tx), TRANSPORT_RES.init(UartTransportResources::new()));
    let mut radio: TheRadio = SpinelRadio::new(transport, RADIO_RES.init(SpinelRadioResources::new()))
        .with_bus_speed(h2::SPINEL_BAUD * 8 / 10);
    let caps = loop {
        let started = Instant::now();
        match radio.init().await {
            Ok(caps) => {
                info!("thread: Spinel handshake with the RCP done in {} ms", started.elapsed().as_millis());
                break caps;
            }
            Err(e) => {
                error!(
                    "thread: Spinel handshake failed after {} ms: {}; resetting the H2 and retrying in {} s",
                    started.elapsed().as_millis(),
                    defmt::Debug2Format(&e),
                    RCP_RETRY.as_secs()
                );
                hardware_reset(&mut reset).await;
                Timer::after(RCP_RETRY).await;
            }
        }
    };

    // 4. OpenThread.
    static RNG: StaticCell<Trng> = StaticCell::new();
    static SETTINGS: StaticCell<&'static persist::Shared> = StaticCell::new();
    static OT_RES: StaticCell<OtResources> = StaticCell::new();
    let rng: &'static mut Trng = RNG.init(rng);
    let shared: &'static persist::Shared = settings;
    let settings: &'static mut dyn Settings = SETTINGS.init(shared);
    let ot = match OpenThread::new(eui64, &caps, rng, settings, OT_RES.init(OtResources::new())) {
        Ok(ot) => ot,
        Err(e) => {
            error!("thread: OpenThread::new failed: {}; Thread stays down", defmt::Debug2Format(&e));
            loop {
                Timer::after(Duration::from_secs(3600)).await;
            }
        }
    };
    info!("thread: OpenThread started {} ms after boot", boot.elapsed().as_millis());
    update(|s| s.running = true);

    if let Some(store) = store {
        spawner.spawn(persist::save(shared, store).unwrap());
    }
    spawner.spawn(control(ot.clone(), boot).unwrap());
    // Stage R4: the pairing task opens its UDP socket and reads the SRP server through it.
    crate::mesh::publish(ot.clone());

    ot.run(radio).await
}

async fn hardware_reset(reset: &mut Output<'static>) {
    let seq = alpstuga_bridge_core::rcp::reset_sequence(alpstuga_bridge_core::rcp::BootMode::Firmware);
    for step in seq {
        reset.set_level(Level::from(step.reset));
        Timer::after(Duration::from_millis(u64::from(step.hold_ms))).await;
    }
}

/// Forms the network if needed, enables the SRP server and Thread, then follows the
/// state.
#[embassy_executor::task]
async fn control(ot: OpenThread<'static>, boot: Instant) {
    if let Err(e) = ot.enable_ipv6(true) {
        error!("thread: enabling the IPv6 interface failed: {}", defmt::Debug2Format(&e));
    }

    let heard = survey(&ot).await;
    if ot.is_commissioned() {
        info!("thread: active dataset restored from flash; not forming");
        let ours = ot.pan_id();
        if heard.iter().any(|&(p, _)| p == ours) {
            warn!("thread: another network on channel {} uses our PAN ID 0x{:04x}", CHANNEL, ours);
        }
    } else {
        info!("thread: no active dataset; forming a new network on channel {}", CHANNEL);
        form(&ot, &heard).await;
    }
    match read_dataset(&ot) {
        Some((fp, summary)) => log_dataset("thread: active dataset", &fp, &summary),
        None => error!("thread: no active dataset after formation; Thread will stay detached"),
    }

    // SRP server: STOPPED until attached and published in the network data, then
    // RUNNING.
    ot.with_instance(|i| unsafe { sys::otSrpServerSetEnabled(i, true) });
    info!("thread: SRP server enabled");

    match ot.enable_thread(true) {
        Ok(()) => info!("thread: Thread enabled {} ms after boot", boot.elapsed().as_millis()),
        Err(e) => error!("thread: enabling Thread failed: {}", defmt::Debug2Format(&e)),
    }

    monitor(&ot, boot).await
}

/// Lists the networks heard on our channel: an MLE discovery (network name and
/// extended PAN ID; every router answers), then an IEEE 802.15.4 beacon scan (PAN ID
/// only, Thread 1.2+ beacons carry nothing else). Ext PAN 0 means "unknown". Also
/// reports how many MAC transmissions were aborted meanwhile: a discovery request that
/// never left the radio hears nothing.
async fn survey(ot: &OpenThread<'static>) -> heapless::Vec<(u16, u64), 8> {
    let mut heard: heapless::Vec<(u16, u64), 8> = heapless::Vec::new();
    let aborts = |ot: &OpenThread<'static>| {
        // SAFETY: `i` is the live instance; the counters are read, not kept.
        ot.with_instance(|i| unsafe { (*sys::otLinkGetCounters(i)).mTxErrAbort })
    };
    let aborts_before = aborts(ot);
    let started = Instant::now();
    let note = |what: &str, pan_id: u16, ext: u64, rssi: i8, heard: &mut heapless::Vec<(u16, u64), 8>| {
        info!("thread: {}: network PAN 0x{:04x}, ext PAN {:016x}, rssi {} dBm", what, pan_id, ext, rssi);
        if !heard.iter().any(|&(p, x)| p == pan_id && (x == ext || ext == 0)) {
            let _ = heard.push((pan_id, ext));
        }
    };
    let discovered = ot
        .discover(Channels::CH_25, |r| {
            if let Some(r) = r {
                note("discovery", r.pan_id, r.extended_pan_id, r.rssi, &mut heard);
            }
        })
        .await;
    let beacons = ot
        .scan(Channels::CH_25, 300, |r| {
            if let Some(r) = r {
                note("beacon", r.pan_id, r.extended_pan_id, r.rssi, &mut heard);
            }
        })
        .await;
    info!(
        "thread: survey of channel {} done in {} ms (discovery {}, beacon scan {}): {} network(s) heard, {} MAC tx aborted",
        CHANNEL,
        started.elapsed().as_millis(),
        if discovered.is_ok() { "ok" } else { "failed" },
        if beacons.is_ok() { "ok" } else { "failed" },
        heard.len(),
        aborts(ot).wrapping_sub(aborts_before)
    );
    heard
}

/// Draws datasets until one avoids the PAN IDs and extended PAN IDs heard on the
/// channel, and makes it active.
async fn form(ot: &OpenThread<'static>, heard: &[(u16, u64)]) {
    for attempt in 1..=FORMATION_ATTEMPTS {
        let outcome = ot.create_new_network_dataset(|ds| {
            let clash = heard.iter().any(|&(p, x)| {
                ds.pan_id == Some(p) || (x != 0 && ds.extended_pan_id.map(u64::from_be_bytes) == Some(x))
            });
            if clash {
                return Ok(false);
            }
            let mut d = ds.clone();
            d.channel = Some(CHANNEL);
            d.network_name = Some(NETWORK_NAME);
            ot.set_active_dataset(&d).map(|()| true)
        });
        match outcome {
            Ok(Ok(true)) => {
                info!("thread: new network formed (draw {}); dataset is active and being saved", attempt);
                return;
            }
            Ok(Ok(false)) => warn!("thread: draw {} reuses an identifier heard on the channel; drawing again", attempt),
            Ok(Err(e)) | Err(e) => {
                error!("thread: dataset draw {} failed: {}", attempt, defmt::Debug2Format(&e));
                Timer::after(Duration::from_secs(1)).await;
            }
        }
    }
    error!("thread: could not form a network after {} draws", FORMATION_ATTEMPTS);
}

/// Fingerprint and public summary of the active dataset, read as TLVs. The TLV copy
/// is wiped before returning.
fn read_dataset(ot: &OpenThread<'static>) -> Option<([u8; FINGERPRINT_LEN], DatasetSummary)> {
    ot.with_instance(|i| {
        // SAFETY: plain C struct, all-zero is a valid (empty) value.
        let mut tlvs: sys::otOperationalDatasetTlvs = unsafe { core::mem::zeroed() };
        // SAFETY: `i` is the live instance, `tlvs` a valid out-parameter.
        let err = unsafe { sys::otDatasetGetActiveTlvs(i, &mut tlvs) };
        let out = (err == 0).then(|| {
            let t = &tlvs.mTlvs[..usize::from(tlvs.mLength).min(tlvs.mTlvs.len())];
            (th::fingerprint(t), th::summarize(t).unwrap_or_default())
        });
        persist::zeroize(&mut tlvs.mTlvs);
        out
    })
}

fn log_dataset(what: &str, fp: &[u8; FINGERPRINT_LEN], s: &DatasetSummary) {
    info!(
        "{}: fingerprint {=[u8]:02x}, channel {}, PAN 0x{:04x}, ext PAN {=[u8]:02x}, name {}, \
         mesh-local {=[u8]:02x}::/64, network key {}, PSKc {}",
        what,
        fp[..],
        s.channel.unwrap_or(0),
        s.pan_id.unwrap_or(0),
        s.ext_pan_id.unwrap_or_default()[..],
        s.network_name().unwrap_or("-"),
        s.mesh_local_prefix.unwrap_or_default()[..],
        if s.has_network_key { "present" } else { "MISSING" },
        if s.has_pskc { "present" } else { "missing" },
    );
}

fn role_of(ot: &OpenThread<'static>) -> Role {
    match ot.device_role() {
        DeviceRole::Disabled => Role::Disabled,
        DeviceRole::Detached => Role::Detached,
        DeviceRole::Child => Role::Child,
        DeviceRole::Router => Role::Router,
        DeviceRole::Leader => Role::Leader,
        DeviceRole::Other(r) => Role::from_ot(r as u32).unwrap_or(Role::Detached),
    }
}

/// Follows OpenThread's state: logs changes, refreshes the `/health` snapshot, and
/// prints a status line every minute.
async fn monitor(ot: &OpenThread<'static>, boot: Instant) -> ! {
    let mut last_role = Role::Disabled;
    let mut last_srp: Option<SrpState> = None;
    let mut last_fp: Option<[u8; FINGERPRINT_LEN]> = None;
    let mut role_since = Instant::now();
    let mut next_report = Instant::now() + REPORT_EVERY;
    loop {
        let role = role_of(ot);
        let attached = matches!(role, Role::Child | Role::Router | Role::Leader);
        let channel = u16::from(ot.channel());
        let pan_id = ot.pan_id();
        let ext_pan_id = ot.net_status().ext_pan_id.map(u64::to_be_bytes);
        let rloc16 = attached.then(|| ot.rloc16());
        let partition_id = attached.then(|| ot.partition_id());
        let (srp_raw, srp_port) = ot.with_instance(|i| unsafe {
            (sys::otSrpServerGetState(i), sys::otSrpServerGetPort(i))
        });
        let srp = SrpState::from_ot(srp_raw as u32);
        let dataset = read_dataset(ot);
        let fp = dataset.map(|(fp, _)| fp);

        if role != last_role {
            info!(
                "thread: role {} -> {} after {} ms ({} ms since boot), RLOC16 {}, partition {}",
                last_role.as_str(),
                role.as_str(),
                role_since.elapsed().as_millis(),
                boot.elapsed().as_millis(),
                defmt::Debug2Format(&rloc16),
                defmt::Debug2Format(&partition_id)
            );
            if role == Role::Leader {
                info!(
                    "thread: LEADER on channel {}, PAN 0x{:04x}, ext PAN {=[u8]:02x}, dataset {=[u8]:02x}",
                    channel,
                    pan_id,
                    ext_pan_id.unwrap_or_default()[..],
                    fp.unwrap_or_default()[..]
                );
            }
            last_role = role;
            role_since = Instant::now();
        }
        if srp != last_srp {
            info!(
                "thread: SRP server {} (port {}, {} ms since boot)",
                srp.map(SrpState::as_str).unwrap_or("?"),
                srp_port,
                boot.elapsed().as_millis()
            );
            last_srp = srp;
        }
        if fp != last_fp {
            if let Some((fp, summary)) = dataset
                && last_fp.is_some()
            {
                log_dataset("thread: active dataset CHANGED", &fp, &summary);
            }
            last_fp = fp;
        }

        update(|s| {
            s.role = role;
            s.channel = dataset.and_then(|(_, d)| d.channel).or(Some(channel));
            s.pan_id = Some(pan_id);
            s.ext_pan_id = ext_pan_id;
            s.network_name.clear();
            if let Some(name) = dataset.as_ref().and_then(|(_, d)| d.network_name()) {
                let _ = s.network_name.push_str(name);
            }
            s.fingerprint = fp;
            s.rloc16 = rloc16;
            s.partition_id = partition_id;
            s.srp = srp;
            s.srp_port = (srp_port != 0).then_some(srp_port);
        });

        if Instant::now() >= next_report {
            let c = uart::counters();
            info!(
                "thread: status: {} on channel {}, PAN 0x{:04x}, SRP {} port {}, dataset {=[u8]:02x}; \
                 UART rx {} B, overruns {}, line errors {}, pipe drops {}",
                role.as_str(),
                channel,
                pan_id,
                srp.map(SrpState::as_str).unwrap_or("?"),
                srp_port,
                fp.unwrap_or_default()[..],
                c.rx_bytes,
                c.overruns,
                c.line_errors,
                c.pipe_drops
            );
            next_report += REPORT_EVERY;
        }

        select(ot.wait_changed(), Timer::at(next_report)).await;
    }
}
