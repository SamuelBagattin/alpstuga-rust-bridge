//! BLE central (stage R3): esp-radio's controller, the trouble host, the scan for a
//! commissionable Matter device, the connection and the Matter GATT service (BTP).
//!
//! One BLE stack lives for the whole firmware run (esp-radio's controller is not known
//! to survive a drop and re-init). Each pairing attempt scans, connects, discovers the
//! service, hands the link to [`crate::pairing`], then releases everything: listener,
//! GATT client and connection are dropped in that order, and the attempt waits for the
//! link to be down before it reports its result.

use core::cell::Cell;
use core::sync::atomic::{AtomicU32, Ordering};

use defmt::{info, warn};
use embassy_futures::select::{Either, select};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, with_timeout};
use esp_hal::peripherals::BT;
use esp_radio::ble::controller::BleConnector;
use static_cell::StaticCell;
use trouble_host::prelude::*;

use alpstuga_bridge_core::ble_adv::{self, CommissionableAdv, Discriminator};

/// The HCI transport: esp-radio's controller, with 20 command slots (a full slot table
/// stalls the host, see bt-hci's `ExternalController`).
pub type Controller = ExternalController<BleConnector<'static>, 20>;
/// One connection, ATT and signalling channels.
pub type Resources = HostResources<DefaultPacketPool, 1, 2>;
pub type BleStack = Stack<'static, Controller, DefaultPacketPool>;
pub type Conn = Connection<'static, DefaultPacketPool>;
pub type Client<'a> = GattClient<'a, Controller, DefaultPacketPool, 2>;

/// Matter BTP characteristics (Matter Core specification, 4.18.3).
pub const C1_UUID: u128 = 0x18EE2EF5_263D_4559_959F_4F9C429F9D11;
pub const C2_UUID: u128 = 0x18EE2EF5_263D_4559_959F_4F9C429F9D12;

/// What a scan looks for: the discriminator, and the vendor and product IDs when known
/// (a manual pairing code carries only 4 bits of the discriminator).
#[derive(Clone, Copy, defmt::Format)]
pub struct Target {
    pub discriminator: Discriminator,
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
}

impl Target {
    fn matches(&self, adv: &CommissionableAdv) -> bool {
        self.discriminator.matches(adv.discriminator)
            && self.vendor_id.is_none_or(|v| v == adv.vendor_id)
            && self.product_id.is_none_or(|p| p == adv.product_id)
            && !adv.extended_announcement
    }
}

/// A matching advertisement.
#[derive(Clone, Copy)]
pub struct Found {
    pub addr: Address,
    pub adv: CommissionableAdv,
    pub rssi: i8,
}

/// Scan target and results, shared between the runner's event handler and the
/// pairing task.
pub struct ScanHandler {
    target: Mutex<CriticalSectionRawMutex, Cell<Option<Target>>>,
    found: Signal<CriticalSectionRawMutex, Found>,
    reports: AtomicU32,
    matter: AtomicU32,
    /// Last few Matter advertisers logged, to log each one once per scan.
    seen: Mutex<CriticalSectionRawMutex, Cell<[Option<BdAddr>; 4]>>,
}

impl ScanHandler {
    const fn new() -> Self {
        Self {
            target: Mutex::new(Cell::new(None)),
            found: Signal::new(),
            reports: AtomicU32::new(0),
            matter: AtomicU32::new(0),
            seen: Mutex::new(Cell::new([None; 4])),
        }
    }

    fn arm(&self, d: Target) {
        self.found.reset();
        self.reports.store(0, Ordering::Relaxed);
        self.matter.store(0, Ordering::Relaxed);
        self.seen.lock(|s| s.set([None; 4]));
        self.target.lock(|t| t.set(Some(d)));
    }

    fn disarm(&self) {
        self.target.lock(|t| t.set(None));
    }

    fn note_seen(&self, addr: BdAddr) -> bool {
        self.seen.lock(|s| {
            let mut list = s.get();
            if list.contains(&Some(addr)) {
                return false;
            }
            list.rotate_right(1);
            list[0] = Some(addr);
            s.set(list);
            true
        })
    }
}

impl EventHandler for ScanHandler {
    fn on_adv_reports(&self, reports: bt_hci::param::LeAdvReportsIter) {
        let Some(target) = self.target.lock(|t| t.get()) else {
            return;
        };
        for report in reports.flatten() {
            self.reports.fetch_add(1, Ordering::Relaxed);
            let Some(adv) = ble_adv::parse_advertisement(report.data) else {
                continue;
            };
            self.matter.fetch_add(1, Ordering::Relaxed);
            let matches = target.matches(&adv);
            if self.note_seen(report.addr) {
                info!(
                    "ble: Matter advertisement: discriminator {}, vendor {=u16:#06x}, product {=u16:#06x}, \
                     rssi {} dBm, extended announcement {}{}",
                    adv.discriminator,
                    adv.vendor_id,
                    adv.product_id,
                    report.rssi,
                    adv.extended_announcement,
                    if matches { " — matches the setup code" } else { "" }
                );
            }
            if matches {
                self.target.lock(|t| t.set(None));
                self.found.signal(Found { addr: Address { kind: report.addr_kind, addr: report.addr }, adv, rssi: report.rssi });
                return;
            }
        }
    }
}

pub static SCAN: ScanHandler = ScanHandler::new();

static RESOURCES: StaticCell<Resources> = StaticCell::new();
static UP: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Whether the BLE controller and host came up.
pub fn is_up() -> bool {
    UP.load(Ordering::Relaxed)
}
static STACK: StaticCell<BleStack> = StaticCell::new();

/// Brings the controller and the host up. Returns the stack (shared) and its runner,
/// which must be polled for as long as BLE is used.
pub fn start(bt: BT<'static>) -> Option<(&'static BleStack, Runner<'static, Controller, DefaultPacketPool>)> {
    let before = crate::memory::free_bytes().0;
    // esp-radio's `max_connections` is the controller's `ble_max_act`: activity slots
    // for scanning, initiating and connections alike. With 1, the scan leaves no slot
    // to connect (LE Create Connection fails with "Memory Capacity Exceeded", seen on
    // the board); 3 covers scan, initiating and the link.
    let connector = match BleConnector::new(bt, esp_radio::ble::Config::default().with_max_connections(3)) {
        Ok(c) => c,
        Err(e) => {
            warn!("ble: controller init failed: {}; BLE stays down", defmt::Debug2Format(&e));
            return None;
        }
    };
    let controller: Controller = ExternalController::new(connector);
    let stack: &'static BleStack = STACK.init(trouble_host::new(controller, RESOURCES.init(Resources::new())).build());
    let runner = stack.runner();
    UP.store(true, Ordering::Relaxed);
    info!(
        "ble: controller and host up (internal heap {} B -> {} B free)",
        before,
        crate::memory::free_bytes().0
    );
    Some((stack, runner))
}

/// Scans until a commissionable device matching `d` shows up, `abort` fires
/// or `timeout` elapses.
pub async fn scan_for(stack: &'static BleStack, d: Target, timeout: Duration) -> Result<Found, ScanEnd> {
    let mut central = stack.central();
    let mut scanner = Scanner::new(&mut central);
    // Passive, and nearly continuous: no Wi-Fi shares the radio on this board.
    let config = ScanConfig {
        active: false,
        interval: Duration::from_millis(100),
        window: Duration::from_millis(90),
        ..Default::default()
    };
    SCAN.arm(d);
    let session = match scanner.scan(&config).await {
        Ok(s) => s,
        Err(e) => {
            SCAN.disarm();
            warn!("ble: scan start failed: {}", defmt::Debug2Format(&e));
            return Err(ScanEnd::Error);
        }
    };
    let started = Instant::now();
    let deadline = started + timeout;
    let r = loop {
        let now = Instant::now();
        if now >= deadline {
            break Err(ScanEnd::Timeout);
        }
        let tick = (deadline - now).min(SCAN_PROGRESS);
        match select(with_timeout(tick, SCAN.found.wait()), crate::console::ABORT.wait()).await {
            Either::First(Ok(found)) => break Ok(found),
            Either::First(Err(_)) if Instant::now() < deadline => info!(
                "ble: scanning for {} s: {} reports, {} Matter advertisements",
                started.elapsed().as_secs(),
                SCAN.reports.load(Ordering::Relaxed),
                SCAN.matter.load(Ordering::Relaxed)
            ),
            Either::First(Err(_)) => {}
            Either::Second(()) => break Err(ScanEnd::Aborted),
        }
    };
    SCAN.disarm();
    session.stop().await;
    info!(
        "ble: scan ended after {} ms: {} reports, {} Matter advertisements",
        started.elapsed().as_millis(),
        SCAN.reports.load(Ordering::Relaxed),
        SCAN.matter.load(Ordering::Relaxed)
    );
    r
}

/// Period of the scan progress line.
const SCAN_PROGRESS: Duration = Duration::from_secs(30);

/// How a scan ended without a match.
#[derive(Clone, Copy, defmt::Format)]
pub enum ScanEnd {
    Timeout,
    Aborted,
    Error,
}

/// Connects to `addr`, bounded by `timeout` (dropping the future cancels the pending
/// connection).
pub async fn connect(stack: &'static BleStack, addr: Address, timeout: Duration) -> Option<Conn> {
    let mut central = stack.central();
    let list = [addr];
    let config = ConnectConfig {
        scan_config: ScanConfig { filter_accept_list: &list, ..Default::default() },
        connect_params: RequestedConnParams {
            min_connection_interval: Duration::from_millis(30),
            max_connection_interval: Duration::from_millis(50),
            max_latency: 0,
            supervision_timeout: Duration::from_secs(6),
            ..Default::default()
        },
    };
    match with_timeout(timeout, central.connect(&config)).await {
        Ok(Ok(conn)) => Some(conn),
        Ok(Err(e)) => {
            warn!("ble: connect failed: {}", defmt::Debug2Format(&e));
            None
        }
        Err(_) => {
            warn!("ble: connect timed out after {} ms", timeout.as_millis());
            None
        }
    }
}
