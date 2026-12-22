//! A BLE pairing attempt (stage R3): scan, connect, BTP, PASE, read one attribute.
//!
//! Started by the console (`pair <setup code>`), one attempt at a time. Each step is
//! bounded; any error ends the attempt with a [`Failure`], after the link is released
//! (listener, GATT client and connection dropped, disconnection awaited). The setup
//! code lives in RAM for the duration of the attempt only and is never logged.
//!
//! rs-matter provides BTP (`Btp`, initiator role), PASE (`establish_pase`) and the
//! Interaction Model client (`BasicInformationClient`). With `mode=commission` (stage
//! R4) the PASE session goes on to commissioning (`commission.rs`): attestation,
//! credentials and Thread network over PASE, then CASE over Thread once BLE is released.
//!
//! Between attempts, once a device is commissioned, the task runs rs-matter on the
//! Thread UDP socket and (re-)establishes CASE to it (after a reboot, for instance).

use core::alloc::Layout;
use core::cell::RefCell;
use core::future::{Future, poll_fn};
use core::mem::MaybeUninit;
use core::pin::pin;
use core::sync::atomic::{AtomicU32, Ordering};

use defmt::{error, info, warn};
use embassy_futures::select::{Either, Either3, Either4, select, select3, select4};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use esp_alloc::MemoryCapability;
use rs_matter::Matter;
use rs_matter::clusters::basic_info::BasicInformationClient as _;
use rs_matter::crypto::backend::rustcrypto::RustCrypto;
use rs_matter::crypto::{self as mc, Crypto};
use rs_matter::error::{Error as MatterError, ErrorCode};
use rs_matter::sc::ExchangeInitiator as _;
use rs_matter::transport::exchange::Exchange;
use rs_matter::transport::network::btp::Btp;
use rs_matter::transport::network::{Address as MatterAddress, BtAddr, NoNetwork};
use rs_matter::utils::init::InitMaybeUninit;
use trouble_host::prelude::*;

use alpstuga_bridge_core::btp as btp_wire;
use alpstuga_bridge_core::pairing::{Failure, Stage, Status};
use alpstuga_bridge_core::setup_code::SetupCode;

use crate::ble::{self, BleStack, C1_UUID, C2_UUID, Client, ScanEnd};
use crate::commission::{self, Bridge};
use crate::console::{ABORT, Diag, REQUESTS, Request};
use crate::fabric::{self, Device};
use crate::kv::BridgeKv;
use crate::mesh::{self, OtUdp};
use alpstuga_bridge_core::commissioning::Failure as CFailure;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TRIES: u32 = 3;
/// trouble gives up its own MTU exchange after 30 s.
const GATT_TIMEOUT: Duration = Duration::from_secs(35);
const STEP_TIMEOUT: Duration = Duration::from_secs(10);
/// PBKDF2 parameters, two SPAKE2+ round trips and the computations.
const PASE_TIMEOUT: Duration = Duration::from_secs(60);
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const RELEASE_TIMEOUT: Duration = Duration::from_secs(10);

pub type TheCrypto = Timed<RustCrypto<'static, esp_hal::rng::Trng>>;

// --- Status for /health -------------------------------------------------------------

struct Info {
    status: Status<'static>,
    vendor_name: heapless::String<32>,
}

static INFO: Mutex<CriticalSectionRawMutex, RefCell<Info>> =
    Mutex::new(RefCell::new(Info { status: Status::new(), vendor_name: heapless::String::new() }));

/// Calls `f` with the current pairing status.
pub fn with_status<R>(f: impl FnOnce(&Status<'_>) -> R) -> R {
    INFO.lock(|i| {
        let i = i.borrow();
        let mut s = i.status.clone();
        if !i.vendor_name.is_empty() {
            s.vendor_name = Some(i.vendor_name.as_str());
        }
        f(&s)
    })
}

fn update(f: impl FnOnce(&mut Status<'static>)) {
    INFO.lock(|i| f(&mut i.borrow_mut().status));
}

fn set_stage(stage: Stage) {
    update(|s| s.stage = stage);
}

// --- The task -------------------------------------------------------------------------

/// A 4 KiB scratch buffer in PSRAM, for good (used once, at boot).
pub fn psram_scratch() -> &'static mut [u8; 4096] {
    psram_uninit::<[u8; 4096]>().write([0; 4096])
}

/// Allocates `T` uninitialised in PSRAM, for good (the internal heap is left to BLE).
pub fn psram_uninit<T>() -> &'static mut MaybeUninit<T> {
    let layout = Layout::new::<T>();
    // SAFETY: a fresh allocation of the right layout, never freed; `MaybeUninit` needs
    // no initialisation.
    unsafe {
        let p = esp_alloc::HEAP.alloc_caps(MemoryCapability::External.into(), layout);
        assert!(!p.is_null(), "PSRAM allocation failed");
        &mut *(p as *mut MaybeUninit<T>)
    }
}

#[embassy_executor::task]
pub async fn run(stack: &'static BleStack) {
    // A controller needs no fabric, commissioning data or responder: the test device
    // details only matter when acting as a commissionee, which the bridge never does.
    let matter: &'static Matter<'static> = psram_uninit::<Matter<'static>>().init_with(Matter::init(
        &rs_matter::test_device::TEST_DEV_DET,
        rs_matter::test_device::TEST_DEV_COMM,
        &rs_matter::test_device::TEST_DEV_ATT,
        0,
    ));
    let btp: &'static Btp = psram_uninit::<Btp>().init_with(Btp::init());
    let trng = esp_hal::rng::Trng::try_new().expect("the TRNG source is alive");
    let crypto: TheCrypto = Timed(RustCrypto::new(trng, mc::TEST_DAC_PRIVKEY));
    info!(
        "pairing: ready (Matter {} B, Btp {} B in PSRAM; internal heap {} B free)",
        core::mem::size_of::<Matter<'static>>(),
        core::mem::size_of::<Btp>(),
        crate::memory::free_bytes().0
    );

    // Stage R4: the bridge's fabric, OpenThread's UDP socket, the commissioned device.
    let kv: &'static mut BridgeKv = BridgeKv::open();
    let controller = match fabric::load_or_create(matter, &crypto, kv) {
        Ok(c) => {
            commission::publish_fabric(&c);
            Some(c)
        }
        Err(e) => {
            error!("fabric: unavailable ({}); commissioning disabled", defmt::Debug2Format(&e));
            None
        }
    };
    let ot = with_timeout(Duration::from_secs(60), mesh::handle()).await.ok();
    if ot.is_none() {
        warn!("pairing: OpenThread is not running; commissioning and CASE disabled");
    }
    let udp = ot.clone().and_then(OtUdp::open);
    let mut bridge = Bridge { kv, controller, ot, udp };
    let mut device = Device::load(bridge.kv);
    if let Some(d) = &device {
        info!("pairing: commissioned device on record: {}", d);
        commission::publish_device(d, None);
    }

    loop {
        // Idle: keep the operational session with the commissioned device, if any.
        let req = match (&device, bridge.udp) {
            (Some(d), Some(udp)) => {
                let d = *d;
                let ot = bridge.ot.clone();
                // rs-matter's transport future is large: PSRAM, like the attempt's.
                let mut op = allocator_api2::boxed::Box::pin_in(
                    operational(matter, &crypto, &mut bridge, udp, d),
                    esp_alloc::ExternalMemory,
                );
                // Diagnostics run alongside the session (stage R5: a `neighbours` used to
                // drop it, and its restart redid CASE); any other request ends it.
                let next = loop {
                    match select(REQUESTS.wait(), op.as_mut()).await {
                        Either::First(Request::Diag(diag)) => match (diag, ot.as_ref()) {
                            (Diag::Srp, Some(ot)) => mesh::srp_log(ot),
                            (Diag::Neighbours, Some(ot)) => mesh::neighbours_log(ot),
                            (Diag::Udp, Some(_)) => {
                                warn!("mesh: UDP self-test skipped: rs-matter reads the queue (a device is commissioned)")
                            }
                            _ => warn!("mesh: Thread is not running"),
                        },
                        Either::First(r) => break Some(r),
                        Either::Second(()) => break None,
                    }
                };
                drop(op);
                match next {
                    Some(r) => r,
                    None => continue,
                }
            }
            _ => REQUESTS.wait().await,
        };
        let (code, opts) = match req {
            Request::Pair(code, opts) => (code, opts),
            Request::Case => {
                // The idle loop above restarts the operational session; an Active CASE
                // session is reused (stage R5), so this restarts the subscription.
                info!("pairing: operational session restart requested on the console");
                continue;
            }
            Request::Diag(d) => {
                match (d, bridge.ot.as_ref(), bridge.udp) {
                    (Diag::Udp, _, Some(udp)) if device.is_none() => udp.self_test().await,
                    (Diag::Udp, _, Some(_)) => warn!("mesh: UDP self-test skipped: rs-matter reads the queue (a device is commissioned)"),
                    (Diag::Srp, Some(ot), _) => mesh::srp_log(ot),
                    (Diag::Neighbours, Some(ot), _) => mesh::neighbours_log(ot),
                    _ => warn!("mesh: Thread is not running"),
                }
                continue;
            }
        };
        let commissioning = opts.commission;
        if commissioning {
            let refusal = if bridge.controller.is_none() {
                Some(CFailure::NoFabric)
            } else if bridge.udp.is_none() {
                Some(CFailure::Internal)
            } else if crate::time::unix_now().is_none() {
                Some(CFailure::TimeUnknown)
            } else {
                None
            };
            if let Some(f) = refusal {
                warn!("commission: not started: {} (the device is left untouched)", f.as_str());
                commission::begin();
                commission::fail_public(f);
                continue;
            }
            commission::begin();
        }
        let scan = opts.scan;
        ABORT.reset();
        INFO.lock(|i| {
            let mut i = i.borrow_mut();
            let attempts = i.status.attempts + 1;
            i.status = Status { attempts, stage: Stage::Scanning, ..Status::new() };
            i.vendor_name.clear();
        });
        let attempt_no = with_status(|s| s.attempts);
        info!("pairing: attempt #{} started ({}, scan up to {} s)", attempt_no, code.kind(), scan.as_secs());
        let started = Instant::now();
        // The attempt's future (GATT client, BTP buffers, PASE and transport state) lives
        // in PSRAM: internal RAM is the main stack's.
        let mode = if commissioning { Mode::Commission(&mut bridge) } else { Mode::Read };
        let mut fut = allocator_api2::boxed::Box::pin_in(
            attempt(stack, matter, btp, &crypto, &code, scan, opts.drop_indication, (opts.vendor_id, opts.product_id), mode),
            esp_alloc::ExternalMemory,
        );
        let result = fut.as_mut().await;
        drop(fut);
        drop(code);
        btp.reset();
        // Phase 2 of commissioning, over Thread, once BLE is released.
        if commissioning {
            if let Some(p1) = commission::take_phase1() {
                info!("pairing: BLE released after ConnectNetwork ({}); phase 2 over Thread", match &result {
                    Ok(()) => "ok",
                    Err(f) => f.as_str(),
                });
                let t = Instant::now();
                let mut fut = allocator_api2::boxed::Box::pin_in(
                    commission::finish(matter, &crypto, &mut bridge, p1),
                    esp_alloc::ExternalMemory,
                );
                let r = fut.as_mut().await;
                drop(fut);
                match r {
                    Ok(()) => {
                        device = Device::load(bridge.kv);
                        info!("commission: DONE in {} ms after BLE release", t.elapsed().as_millis());
                        set_stage(Stage::Done);
                    }
                    Err(f) => warn!("commission: phase 2 failed: {}", f.as_str()),
                }
                info!("pairing: internal heap {} B free", crate::memory::free_bytes().0);
                continue;
            }
        }
        match result {
            Ok(()) => {
                set_stage(Stage::Done);
                info!("pairing: done: attempt #{} in {} ms, BLE released", attempt_no, started.elapsed().as_millis());
            }
            Err(f) => {
                update(|s| {
                    s.stage = Stage::Failed;
                    s.failure = Some(f);
                });
                warn!(
                    "pairing: failed: attempt #{} after {} ms: {}, BLE released",
                    attempt_no,
                    started.elapsed().as_millis(),
                    f.as_str()
                );
            }
        }
        info!("pairing: internal heap {} B free", crate::memory::free_bytes().0);
    }
}

// --- One attempt ----------------------------------------------------------------------

async fn attempt(
    stack: &'static BleStack,
    matter: &'static Matter<'static>,
    btp: &'static Btp,
    crypto: &TheCrypto,
    code: &SetupCode,
    scan: Duration,
    drop_indication: Option<u32>,
    filter: (Option<u16>, Option<u16>),
    mode: Mode<'_>,
) -> Result<(), Failure> {
    // 1. Scan.
    let t = Instant::now();
    let target = ble::Target {
        discriminator: code.discriminator,
        vendor_id: code.vendor_id.or(filter.0),
        product_id: code.product_id.or(filter.1),
    };
    info!("pairing: looking for {}", target);
    let found = match ble::scan_for(stack, target, scan).await {
        Ok(f) => f,
        Err(ScanEnd::Timeout) => return Err(Failure::NotFound),
        Err(ScanEnd::Aborted) => return Err(Failure::Aborted),
        Err(ScanEnd::Error) => return Err(Failure::Internal),
    };
    let scan_ms = t.elapsed().as_millis() as u32;
    update(|s| {
        s.stage = Stage::Connecting;
        s.scan_ms = Some(scan_ms);
        s.vendor_id = Some(found.adv.vendor_id);
        s.product_id = Some(found.adv.product_id);
        s.discriminator = Some(found.adv.discriminator);
    });
    info!(
        "pairing: device found after {} ms (vendor {=u16:#06x}, product {=u16:#06x}, discriminator {}, rssi {} dBm)",
        scan_ms, found.adv.vendor_id, found.adv.product_id, found.adv.discriminator, found.rssi
    );

    // 2. Connect.
    let t = Instant::now();
    let mut conn = None;
    for n in 1..=CONNECT_TRIES {
        if let Some(c) = ble::connect(stack, found.addr, CONNECT_TIMEOUT).await {
            conn = Some(c);
            break;
        }
        if n < CONNECT_TRIES {
            Timer::after(Duration::from_secs(1)).await;
        }
    }
    let Some(conn) = conn else {
        return Err(Failure::ConnectTimeout);
    };
    info!("ble: connected in {} ms (ATT MTU {} before the GATT client)", t.elapsed().as_millis(), conn.att_mtu());

    // 3. GATT client: answers or makes the ATT MTU exchange.
    set_stage(Stage::Btp);
    let client = match with_timeout(GATT_TIMEOUT, Client::new(stack, &conn)).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            warn!("ble: GATT client failed: {}", defmt::Debug2Format(&e));
            return release_conn(conn, Failure::Gatt).await;
        }
        Err(_) => return release_conn(conn, Failure::Gatt).await,
    };
    let mut raw = [0u8; 6];
    raw.copy_from_slice(found.addr.addr.raw());
    let peer = BtAddr(raw);

    let r = select(
        client.task(),
        select(session(&client, &conn, matter, btp, crypto, code, peer, drop_indication, mode), ABORT.wait()),
    )
    .await;
    let result = match r {
        Either::First(_) => {
            warn!("ble: link lost");
            Err(Failure::Disconnected)
        }
        Either::Second(Either::First(r)) => r,
        Either::Second(Either::Second(())) => Err(Failure::Aborted),
    };

    // 4. Release: disconnect, wait for the link to go down, drop client then connection.
    conn.disconnect();
    match with_timeout(RELEASE_TIMEOUT, client.task()).await {
        Ok(_) => info!("ble: disconnected"),
        Err(_) => warn!("ble: no disconnection event within {} s; dropping the connection", RELEASE_TIMEOUT.as_secs()),
    }
    drop(client);
    drop(conn);
    result
}

async fn release_conn(conn: ble::Conn, f: Failure) -> Result<(), Failure> {
    conn.disconnect();
    Timer::after(Duration::from_millis(500)).await;
    drop(conn);
    Err(f)
}

/// GATT discovery, BTP handshake, then PASE and the read over BTP.
async fn session(
    client: &Client<'_>,
    conn: &ble::Conn,
    matter: &'static Matter<'static>,
    btp: &'static Btp,
    crypto: &TheCrypto,
    code: &SetupCode,
    peer: BtAddr,
    drop_indication: Option<u32>,
    mode: Mode<'_>,
) -> Result<(), Failure> {
    let gatt = |e| {
        warn!("ble: GATT: {}", defmt::Debug2Format(&e));
        Failure::Gatt
    };
    let services = with_timeout(STEP_TIMEOUT, client.services_by_uuid(&Uuid::new_short(ble_adv_uuid())))
        .await
        .map_err(|_| Failure::Gatt)?
        .map_err(gatt)?;
    let Some(service) = services.first().cloned() else {
        warn!("ble: GATT: no Matter service 0xFFF6");
        return Err(Failure::Gatt);
    };
    let c1: Characteristic<[u8]> = with_timeout(STEP_TIMEOUT, client.characteristic_by_uuid(&service, &Uuid::from(C1_UUID)))
        .await
        .map_err(|_| Failure::Gatt)?
        .map_err(gatt)?;
    let c2: Characteristic<[u8]> = with_timeout(STEP_TIMEOUT, client.characteristic_by_uuid(&service, &Uuid::from(C2_UUID)))
        .await
        .map_err(|_| Failure::Gatt)?
        .map_err(gatt)?;
    let Some(cccd) = c2.cccd_handle else {
        warn!("ble: GATT: C2 has no CCCD");
        return Err(Failure::Gatt);
    };
    let mtu = conn.att_mtu();
    update(|s| s.att_mtu = Some(mtu));
    info!("ble: Matter service found: C1 handle {}, C2 handle {} (CCCD {}), ATT MTU {}", c1.handle, c2.handle, cccd, mtu);

    // BTP handshake: the request to C1 first, then the subscription to C2. The listener
    // exists before the CCCD write, so the response, sent on subscription, is not lost.
    btp.reset();
    btp.set_initiator(true);
    let mut out = [0u8; 256];
    let n = btp.process_outgoing(Some(mtu), &mut out).map_err(|e| btp_err("handshake request", e))?;
    match btp_wire::parse_request(&out[..n]) {
        Some(r) => info!("btp: handshake request: version {}, ATT MTU {}, window {}", r.max_version, r.att_mtu, r.window),
        None => {
            warn!("btp: first packet is not a handshake request ({} bytes)", n);
            return Err(Failure::Btp);
        }
    }
    with_timeout(STEP_TIMEOUT, client.write_characteristic(&c1, &out[..n]))
        .await
        .map_err(|_| Failure::Btp)?
        .map_err(gatt)?;
    let mut listener = client.listen(&c2).map_err(gatt)?;
    with_timeout(STEP_TIMEOUT, client.write_handle(cccd, &[0x02, 0x00]))
        .await
        .map_err(|_| Failure::Btp)?
        .map_err(gatt)?;
    let t = Instant::now();
    let first = with_timeout(STEP_TIMEOUT, listener.next()).await.map_err(|_| {
        warn!("btp: no handshake response within {} s", STEP_TIMEOUT.as_secs());
        Failure::Btp
    })?;
    match btp_wire::parse_response(first.as_ref()) {
        Some(r) => {
            info!(
                "btp: handshake response after {} ms: version {}, segment {} B, window {}",
                t.elapsed().as_millis(),
                r.version,
                r.segment_size,
                r.window
            );
            update(|s| {
                s.btp_segment = Some(r.segment_size);
                s.btp_window = Some(r.window);
            });
        }
        None => warn!("btp: first indication is not a handshake response ({} bytes)", first.as_ref().len()),
    }
    btp.process_incoming(Some(mtu), peer, first.as_ref()).map_err(|e| btp_err("handshake response", e))?;

    // Run the BTP pumps, the Matter transport and the PASE + read flow together.
    let pump_out = async {
        let mut buf = [0u8; 256];
        loop {
            let n = btp.process_outgoing(Some(mtu), &mut buf).map_err(|e| btp_err("outgoing", e))?;
            if n == 0 {
                btp.wait_outgoing().await;
                continue;
            }
            match with_timeout(STEP_TIMEOUT, client.write_characteristic(&c1, &buf[..n])).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err(gatt(e)),
                Err(_) => {
                    warn!("btp: write to C1 timed out");
                    return Err(Failure::Btp);
                }
            }
        }
    };
    let pump_in = async {
        let mut count = 0u32;
        loop {
            let ind = listener.next().await;
            count += 1;
            if drop_indication == Some(count) {
                warn!("btp: test: dropping indication #{} ({} bytes)", count, ind.as_ref().len());
                continue;
            }
            btp.process_incoming(Some(mtu), peer, ind.as_ref()).map_err(|e| btp_err("incoming", e))?;
        }
    };
    let transport = async {
        match select(btp.wait_timeout(), matter.run(crypto, btp, btp, NoNetwork)).await {
            Either::First(()) => {
                warn!("btp: session timed out (unacknowledged data)");
                Failure::Btp
            }
            Either::Second(r) => {
                warn!("matter: transport stopped: {}", defmt::Debug2Format(&r));
                Failure::Internal
            }
        }
    };
    let flow = pase_and_then(matter, crypto, code, peer, mode);
    match select4(pump_out, pump_in, transport, flow).await {
        Either4::First(r) | Either4::Second(r) => r,
        Either4::Third(f) => Err(f),
        Either4::Fourth(r) => r,
    }
}

const fn ble_adv_uuid() -> u16 {
    alpstuga_bridge_core::ble_adv::MATTER_SERVICE_UUID16
}

fn btp_err(what: &str, e: MatterError) -> Failure {
    warn!("btp: {}: {}", what, defmt::Debug2Format(&e));
    Failure::Btp
}

/// What follows PASE.
pub enum Mode<'a> {
    /// Read Basic Information `VendorName` (stage R3).
    Read,
    /// Commission the device into the bridge's fabric (stage R4).
    Commission(&'a mut Bridge),
}

async fn pase_and_then(
    matter: &'static Matter<'static>,
    crypto: &TheCrypto,
    code: &SetupCode,
    peer: BtAddr,
    mode: Mode<'_>,
) -> Result<(), Failure> {
    set_stage(Stage::Pase);
    PBKDF.reset();
    let t = Instant::now();
    let pase = cpu_timed(Exchange::establish_pase(matter, crypto, MatterAddress::Btp(peer), code.passcode()));
    let (result, busy, longest) = match with_timeout(PASE_TIMEOUT, pase).await {
        Ok(r) => r,
        Err(_) => {
            warn!("matter: PASE did not complete within {} s", PASE_TIMEOUT.as_secs());
            return Err(Failure::PaseTimeout);
        }
    };
    let pase_ms = t.elapsed().as_millis() as u32;
    let sid = match result {
        Ok(sid) => sid,
        Err(e) => {
            warn!("matter: PASE failed after {} ms: {}", pase_ms, defmt::Debug2Format(&e));
            return Err(match e.code() {
                ErrorCode::Invalid => Failure::PaseRefused,
                ErrorCode::RxTimeout | ErrorCode::TxTimeout => Failure::PaseTimeout,
                _ => Failure::Internal,
            });
        }
    };
    let pbkdf_us = PBKDF.us.load(Ordering::Relaxed);
    let spake_us = busy.saturating_sub(u64::from(pbkdf_us));
    update(|s| {
        s.pase_ms = Some(pase_ms);
        s.pbkdf_ms = Some(pbkdf_us / 1000);
        s.spake_ms = Some((spake_us / 1000) as u32);
    });
    info!(
        "matter: PASE session established in {} ms (session {}): PBKDF2 {} ms ({} iterations, {}-byte salt), \
         SPAKE2+ and messages {} ms of CPU, longest blocking step {} ms",
        pase_ms,
        sid,
        pbkdf_us / 1000,
        PBKDF.iterations.load(Ordering::Relaxed),
        PBKDF.salt_len.load(Ordering::Relaxed),
        spake_us / 1000,
        longest / 1000
    );

    let bridge = match mode {
        Mode::Read => None,
        Mode::Commission(b) => Some(b),
    };
    if let Some(bridge) = bridge {
        set_stage(Stage::Commissioning);
        let now = crate::time::unix_now().ok_or(Failure::Commissioning)?;
        let mut fut = allocator_api2::boxed::Box::pin_in(
            cpu_timed(commission::over_pase(matter, crypto, bridge, sid, now)),
            esp_alloc::ExternalMemory,
        );
        let (r, busy, longest) = fut.as_mut().await;
        info!("commission: phase 1 over PASE: {} ms of CPU, longest blocking step {} ms", busy / 1000, longest / 1000);
        return r;
    }

    set_stage(Stage::Reading);
    let t = Instant::now();
    let read = async {
        let ex = Exchange::initiate_for_session(matter.transport(), crypto, sid)?;
        ex.basic_information()
            .vendor_name_read_with(0, |r| {
                r.map(|s: &str| {
                    let mut o: heapless::String<32> = heapless::String::new();
                    for c in s.chars() {
                        if o.push(c).is_err() {
                            break;
                        }
                    }
                    o
                })
            })
            .await
    };
    match with_timeout(READ_TIMEOUT, read).await {
        Ok(Ok(Ok(name))) => {
            info!("matter: read Basic Information VendorName over PASE in {} ms: \"{}\"", t.elapsed().as_millis(), name.as_str());
            INFO.lock(|i| i.borrow_mut().vendor_name = name);
            Ok(())
        }
        Ok(Ok(Err(status))) => {
            warn!("matter: VendorName read refused: {}", defmt::Debug2Format(&status));
            Err(Failure::Read)
        }
        Ok(Err(e)) => {
            warn!("matter: VendorName read failed: {}", defmt::Debug2Format(&e));
            Err(Failure::Read)
        }
        Err(_) => {
            warn!("matter: VendorName read timed out");
            Err(Failure::Read)
        }
    }
}

// --- The operational session (stages R4 and R5) ---------------------------------------

/// Keeps the operational session with the commissioned device: rs-matter runs on the
/// Thread UDP socket, and once our Thread network is up the subscription driver
/// (`subscribe.rs`) establishes CASE (reusing a session on record), subscribes, and
/// resubscribes with backoff for good. Next to them, the responder answers what the
/// device opens towards us: the reports of the subscription and CASE. The bridge's own
/// `_matter._tcp` is registered with our SRP server, so the device can find us.
/// Returns only if rs-matter's transport or the responder stops.
async fn operational(matter: &'static Matter<'static>, crypto: &TheCrypto, bridge: &mut Bridge, udp: &'static OtUdp, device: Device) {
    let keep = async {
        // Wait for our network: leader or router, with the SRP server running.
        let t = Instant::now();
        while !crate::thread::snapshot().is_attached() {
            Timer::after(Duration::from_secs(1)).await;
        }
        info!("pairing: Thread attached ({} ms); subscription to the commissioned device", t.elapsed().as_millis());
        if let (Some(ot), Some(c)) = (bridge.ot.as_ref(), bridge.controller.as_ref()) {
            crate::advertise::register(ot, c.compressed_fabric_id, c.node_id);
        }
        crate::subscribe::drive(matter, crypto, bridge, device).await
    };
    match select3(matter.run(crypto, udp, udp, NoNetwork), keep, crate::subscribe::responder(matter, crypto)).await {
        Either3::First(r) => {
            warn!("matter: UDP transport stopped: {}", defmt::Debug2Format(&r));
            Timer::after(Duration::from_secs(5)).await;
        }
        Either3::Second(()) => {}
        Either3::Third(r) => {
            warn!("matter: responder stopped: {}", defmt::Debug2Format(&r));
            Timer::after(Duration::from_secs(5)).await;
        }
    }
}

// --- Timing ----------------------------------------------------------------------------

/// Polls `f` and adds up the time spent inside its `poll` calls: the CPU time of the
/// synchronous work it does (PBKDF2, SPAKE2+), and the longest single poll, which is
/// how long it blocked the executor at once.
pub async fn cpu_timed<F: Future>(f: F) -> (F::Output, u64, u64) {
    let mut f = pin!(f);
    let mut busy = 0u64;
    let mut longest = 0u64;
    let out = poll_fn(|cx| {
        let t = Instant::now();
        let r = f.as_mut().poll(cx);
        let d = t.elapsed().as_micros();
        busy += d;
        longest = longest.max(d);
        r
    })
    .await;
    (out, busy, longest)
}

/// What the last PBKDF2 derivation took.
struct PbkdfStats {
    us: AtomicU32,
    iterations: AtomicU32,
    salt_len: AtomicU32,
}

impl PbkdfStats {
    fn reset(&self) {
        self.us.store(0, Ordering::Relaxed);
        self.iterations.store(0, Ordering::Relaxed);
        self.salt_len.store(0, Ordering::Relaxed);
    }
}

static PBKDF: PbkdfStats = PbkdfStats { us: AtomicU32::new(0), iterations: AtomicU32::new(0), salt_len: AtomicU32::new(0) };

/// A `Crypto` that forwards everything to `C` and times PBKDF2.
pub struct Timed<C>(pub C);

/// PBKDF2, timed.
pub struct TimedPbKdf<P>(P);

impl<P: mc::PbKdf> mc::PbKdf for TimedPbKdf<P> {
    fn derive<const PASS_LEN: usize, const KEY_LEN: usize>(
        self,
        pass: mc::CryptoSensitiveRef<'_, PASS_LEN>,
        iter: usize,
        salt: &[u8],
        key: &mut mc::CryptoSensitive<KEY_LEN>,
    ) -> Result<(), MatterError> {
        let t = Instant::now();
        let r = self.0.derive(pass, iter, salt, key);
        let us = t.elapsed().as_micros() as u32;
        PBKDF.us.fetch_add(us, Ordering::Relaxed);
        PBKDF.iterations.store(iter as u32, Ordering::Relaxed);
        PBKDF.salt_len.store(salt.len() as u32, Ordering::Relaxed);
        r
    }
}

impl<C: Crypto> Crypto for Timed<C> {
    type Rand<'a>
        = C::Rand<'a>
    where
        Self: 'a;
    type WeakRand<'a>
        = C::WeakRand<'a>
    where
        Self: 'a;
    type Hash<'a>
        = C::Hash<'a>
    where
        Self: 'a;
    type Hash1<'a>
        = C::Hash1<'a>
    where
        Self: 'a;
    type Hmac<'a>
        = C::Hmac<'a>
    where
        Self: 'a;
    type Kdf<'a>
        = C::Kdf<'a>
    where
        Self: 'a;
    type PbKdf<'a>
        = TimedPbKdf<C::PbKdf<'a>>
    where
        Self: 'a;
    type Aead<'a>
        = C::Aead<'a>
    where
        Self: 'a;
    type PublicKey<'a>
        = C::PublicKey<'a>
    where
        Self: 'a;
    type SigningSecretKey<'a>
        = C::SigningSecretKey<'a>
    where
        Self: 'a;
    type SecretKey<'a>
        = C::SecretKey<'a>
    where
        Self: 'a;
    type EcScalar<'a>
        = C::EcScalar<'a>
    where
        Self: 'a;
    type EcPoint<'a>
        = C::EcPoint<'a>
    where
        Self: 'a;

    fn rand(&self) -> Result<Self::Rand<'_>, MatterError> {
        self.0.rand()
    }
    fn weak_rand(&self) -> Result<Self::WeakRand<'_>, MatterError> {
        self.0.weak_rand()
    }
    fn hash(&self) -> Result<Self::Hash<'_>, MatterError> {
        self.0.hash()
    }
    fn hash1(&self) -> Result<Self::Hash1<'_>, MatterError> {
        self.0.hash1()
    }
    fn hmac<const KEY_LEN: usize>(&self, key: mc::CryptoSensitiveRef<'_, KEY_LEN>) -> Result<Self::Hmac<'_>, MatterError> {
        self.0.hmac(key)
    }
    fn kdf(&self) -> Result<Self::Kdf<'_>, MatterError> {
        self.0.kdf()
    }
    fn pbkdf(&self) -> Result<Self::PbKdf<'_>, MatterError> {
        Ok(TimedPbKdf(self.0.pbkdf()?))
    }
    fn aead(&self) -> Result<Self::Aead<'_>, MatterError> {
        self.0.aead()
    }
    fn pub_key(&self, key: mc::CanonPkcPublicKeyRef<'_>) -> Result<Self::PublicKey<'_>, MatterError> {
        self.0.pub_key(key)
    }
    fn secret_key(&self, key: mc::CanonPkcSecretKeyRef<'_>) -> Result<Self::SecretKey<'_>, MatterError> {
        self.0.secret_key(key)
    }
    fn generate_secret_key(&self) -> Result<Self::SecretKey<'_>, MatterError> {
        self.0.generate_secret_key()
    }
    fn singleton_singing_secret_key(&self) -> Result<Self::SigningSecretKey<'_>, MatterError> {
        self.0.singleton_singing_secret_key()
    }
    fn ec_scalar(&self, scalar: mc::CanonEcScalarRef<'_>) -> Result<Self::EcScalar<'_>, MatterError> {
        self.0.ec_scalar(scalar)
    }
    fn ec_scalar_mod_p(&self, uint: mc::CanonUint320Ref<'_>) -> Result<Self::EcScalar<'_>, MatterError> {
        self.0.ec_scalar_mod_p(uint)
    }
    fn generate_ec_scalar(&self) -> Result<Self::EcScalar<'_>, MatterError> {
        self.0.generate_ec_scalar()
    }
    fn ec_point(&self, point: mc::CanonEcPointRef<'_>) -> Result<Self::EcPoint<'_>, MatterError> {
        self.0.ec_point(point)
    }
    fn ec_generator_point(&self) -> Result<Self::EcPoint<'_>, MatterError> {
        self.0.ec_generator_point()
    }
}

