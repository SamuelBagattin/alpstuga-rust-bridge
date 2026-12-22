//! The subscription to the commissioned device (stage R5): firmware glue around the
//! pure state machine `core::subscription` and the store `core::store`.
//!
//! [`drive`] runs inside the operational session (`pairing.rs`, `operational()`), next
//! to rs-matter's transport and the report responder ([`responder`]):
//! - it feeds the state machine its events: the outcome of each action it performs
//!   (CASE, the subscribe request), the reports the responder announces, and its one
//!   timer;
//! - it performs the machine's actions in order: CASE through R4's resolver
//!   (`commission::reconnect`), the subscribe request, dropping the session, the store
//!   updates, the timer;
//! - once a second it updates the store's staleness, and every [`STATUS_EVERY`] logs a
//!   status line.
//!
//! The responder applies every attribute of every report to the store and announces the
//! end of each report with the report's subscription ID; the machine confirms all values
//! on each report of the live subscription (`Action::StoreConfirm`).

use core::cell::Cell;
use core::net::Ipv6Addr;

use alpstuga_bridge_core::report;
use alpstuga_bridge_core::store::{self, Applied, Quantity, RawValue};
use alpstuga_bridge_core::subscription::{Action, Event, State};
use defmt::{info, warn};
use embassy_futures::select::{Either3, select3};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::channel::Channel;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use rs_matter::Matter;
use rs_matter::error::Error as MatterError;
use rs_matter::im::encoding::ReportDataResp;
use rs_matter::im::{AttrPath, AttrResp, IMStatusCode, ImClient, OpCode, PROTO_ID_INTERACTION_MODEL, StatusResp, SubscribeOutcome};
use rs_matter::respond::{ChainedExchangeHandler, ExchangeHandler, Responder};
use rs_matter::sc::SecureChannel;
use rs_matter::tlv::{FromTLV, TLVElement};
use rs_matter::transport::exchange::Exchange;

use crate::commission::{self, Bridge};
use crate::fabric::Device;
use crate::measure;
use crate::pairing::TheCrypto;

/// Period of the status line in the log.
const STATUS_EVERY: Duration = Duration::from_secs(60);

/// Outer bound of the subscribe request (the state machine's attempt timeout).
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(90);

/// Ends of reports announced by the responder: the subscription ID each one carried.
/// Four slots: reports come every minute, the driver reads them within milliseconds.
static REPORTS: Channel<CriticalSectionRawMutex, u32, 4> = Channel::new();

/// Reports dropped because [`REPORTS`] was full (the driver was busy in an action).
static REPORTS_DROPPED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Announces the end of a report of subscription `subscription_id`.
pub fn report_done(subscription_id: u32) {
    if REPORTS.try_send(subscription_id).is_err() {
        REPORTS_DROPPED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
}

/// Applies one attribute of a report (priming or later) to the store. Returns `true` if
/// it was a valid `MeasurementUnit`: outside the priming, that means the device
/// restarted (the store restarts its warm-up by itself).
pub fn apply_attribute(cluster: u32, attribute: u32, value: Result<RawValue, report::Unsupported>) -> bool {
    let now = measure::now_ms();
    let raw = match value {
        Ok(v) => v,
        Err(_) => {
            warn!("subscribe: 0x{:04X}/0x{:04X}: value of an unsupported TLV type", cluster, attribute);
            return false;
        }
    };
    let applied = measure::with(|store, _| store.apply(cluster, attribute, raw, now));
    match applied {
        Applied::Invalid => warn!("subscribe: 0x{:04X}/0x{:04X}: invalid value {}", cluster, attribute, raw),
        Applied::Error => warn!("subscribe: 0x{:04X}/0x{:04X}: status {}", cluster, attribute, raw),
        Applied::Changed => {
            if let Some(q) = Quantity::from_path(cluster, attribute) {
                defmt::debug!("subscribe: {} = {}", q.as_str(), raw);
            }
        }
        _ => {}
    }
    applied == Applied::Unit
}

/// Stops the state machine when the operational session ends (a console request drops
/// the session's future): the status then reads `idle`, not a stale `established`.
struct StopOnDrop;

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        let now = measure::now_ms();
        measure::with(|_, sub| {
            let _ = sub.handle(now, Event::Stop, &mut || 0u32);
        });
        info!("subscribe: stopped");
    }
}

/// Runs the subscription to `device` for good (never returns). Call once our Thread
/// network is up.
pub async fn drive(matter: &'static Matter<'static>, crypto: &TheCrypto, bridge: &mut Bridge, device: Device) {
    let trng = esp_hal::rng::Trng::try_new().expect("the TRNG source is alive");
    let mut rng = move || trng.random();
    let _stop = StopOnDrop;
    // Reports left over from an earlier session are meaningless now.
    while REPORTS.try_receive().is_ok() {}

    let mut timer: Option<(u32, Instant)> = None;
    let mut session: Option<u32> = None;
    let mut next: Option<Event> = Some(Event::Start);
    let mut tick = Instant::now();
    let mut status_at = Instant::now() + STATUS_EVERY;
    info!("subscribe: started for node 0x{:016X}", device.node_id);

    loop {
        // 1. The next event: an action's outcome first, else a report, the timer or the
        //    one-second tick.
        let event = match next.take() {
            Some(e) => e,
            None => {
                let deadline = timer.map(|(_, at)| at).unwrap_or(Instant::MAX);
                match select3(REPORTS.receive(), Timer::at(deadline), Timer::at(tick + Duration::from_secs(1))).await {
                    Either3::First(subscription_id) => Event::Report { subscription_id },
                    Either3::Second(()) => {
                        let (token, _) = timer.take().expect("armed");
                        Event::TimerFired { token }
                    }
                    Either3::Third(()) => {
                        tick = Instant::now();
                        housekeeping(&mut status_at, bridge.ot.as_ref());
                        continue;
                    }
                }
            }
        };

        // 2. The machine, and the store actions, under the lock.
        let now = measure::now_ms();
        let actions = measure::with(|store, sub| {
            let before = sub.state();
            let actions = sub.handle(now, event, &mut rng);
            for a in &actions {
                match *a {
                    Action::StoreEstablished { max_interval_s } => store.subscription_established(now, max_interval_s),
                    Action::StoreConfirm => store.confirm(now),
                    _ => {}
                }
            }
            if sub.state() != before {
                let s = sub.status(now);
                info!(
                    "subscribe: {} -> {} (retries {}, last failure {}, next attempt in {} ms)",
                    before.as_str(),
                    s.state.as_str(),
                    s.retries,
                    s.last_failure.map(|f| f.as_str()).unwrap_or("-"),
                    s.next_attempt_in_ms.unwrap_or(0)
                );
            }
            actions
        });

        // 3. The other actions, in order. CASE and the subscribe request produce the
        //    next event.
        for a in &actions {
            match *a {
                Action::ArmTimer { token, after_ms } => timer = Some((token, Instant::now() + Duration::from_millis(after_ms))),
                Action::CancelTimer => timer = None,
                Action::DropSession => {
                    drop_session(matter, bridge, &device);
                    session = None;
                }
                Action::StartCase => {
                    // A session still on record is reused: the one CommissioningComplete
                    // used, one kept across a console request, or one the device opened
                    // to resume. The machine drops it whenever it becomes suspect
                    // (subscribe failure, timeouts), so the next attempt runs CASE.
                    let active = active_session(matter, bridge, &device);
                    next = Some(match active {
                        Some(sid) => {
                            info!("subscribe: reusing the CASE session {} on record", sid);
                            session = Some(sid);
                            Event::CaseEstablished
                        }
                        None => match commission::reconnect(matter, crypto, bridge, &device).await {
                            Ok(sid) => {
                                session = Some(sid);
                                Event::CaseEstablished
                            }
                            Err(f) => {
                                warn!("subscribe: CASE failed: {}", f.as_str());
                                Event::CaseFailed
                            }
                        },
                    });
                }
                Action::SendSubscribe { min_interval_s, max_interval_s, keep_subscriptions } => {
                    next = Some(match session {
                        Some(sid) => subscribe(matter, crypto, sid, min_interval_s, max_interval_s, keep_subscriptions).await,
                        None => Event::SubscribeFailed,
                    });
                }
                Action::StoreEstablished { .. } | Action::StoreConfirm => {}
            }
        }
    }
}

/// Once a second: staleness transitions, and the periodic status line.
fn housekeeping(status_at: &mut Instant, ot: Option<&openthread::OpenThread<'static>>) {
    let now = measure::now_ms();
    let t = measure::with(|store, _| store.update_staleness(now));
    for q in Quantity::ALL {
        if t.newly_stale & q.bit() != 0 {
            warn!("store: {} is stale (nothing confirmed it for {} ms)", q.as_str(), measure::with(|s, _| s.stale_after()));
        }
        if t.refreshed & q.bit() != 0 {
            info!("store: {} is fresh again", q.as_str());
        }
    }
    if Instant::now() >= *status_at {
        *status_at = Instant::now() + STATUS_EVERY;
        let (snap, s) = measure::views(now);
        let fresh = Quantity::ALL.iter().filter(|q| snap.get(**q).is_fresh()).count();
        let (srp_self, dnssd) = ot.map(crate::advertise::state).unwrap_or(("-", 0));
        info!(
            "subscribe: status {} for {} s, id {}, max {} s, last report {} ms ago, established {}x, lost {}x; \
             {} of 5 values fresh, warming up {}; UDP drops {}, report drops {}; own SRP record {}, \
             DNS-SD answers from SRP {}",
            s.state.as_str(),
            s.since_ms / 1000,
            s.subscription_id,
            s.max_interval_s,
            s.last_report_age_ms,
            s.established_count,
            s.lost_count,
            fresh,
            snap.warming_up,
            crate::mesh::OtUdp::dropped(),
            REPORTS_DROPPED.load(core::sync::atomic::Ordering::Relaxed),
            srp_self,
            dnssd
        );
        if s.state == State::Established {
            for q in Quantity::ALL {
                let r = snap.get(q);
                info!("store: {} = {} {} (age {} ms, stale {})", q.as_str(), r.value, r.unit.as_str(), r.age_ms, r.stale);
            }
        }
    }
}

/// Our CASE session with the device, if one is on record.
fn active_session(matter: &'static Matter<'static>, bridge: &Bridge, device: &Device) -> Option<u32> {
    let c = bridge.controller.as_ref()?;
    matter.with_state(|s| s.sessions.get_for_node(c.fab_idx, device.node_id).map(|x| x.id()))
}

/// Drops our CASE session with the device (and aborts exchanges in flight on it).
fn drop_session(matter: &'static Matter<'static>, bridge: &Bridge, device: &Device) {
    let Some(c) = bridge.controller.as_ref() else { return };
    matter.with_state(|s| s.sessions.remove_case_for_peer(c.fab_idx, device.node_id));
    matter.transport().notify_session_removed();
    info!("subscribe: CASE session with node 0x{:016X} at [{}] dropped", device.node_id, Ipv6Addr::from(device.address));
}

/// Sends the subscribe request on session `sid` and applies the priming report.
async fn subscribe(
    matter: &'static Matter<'static>,
    crypto: &TheCrypto,
    sid: u32,
    min_interval_s: u16,
    max_interval_s: u16,
    keep_subscriptions: bool,
) -> Event {
    let t = Instant::now();
    // rs-matter bounds each step itself (MRP gives up, RX timeout); this outer bound only
    // guarantees the machine an outcome. Dropping the exchange mid-retransmission closes
    // the session, which the machine then drops anyway.
    let r = with_timeout(SUBSCRIBE_TIMEOUT, async {
        let paths = store::SUBSCRIBED_PATHS.map(|(cluster, attr)| AttrPath {
            tag_compression: None,
            node: None,
            endpoint: Some(store::ENDPOINT),
            cluster: Some(cluster),
            attr: Some(attr),
            list_index: None,
        });
        let ex = Exchange::initiate_for_session(matter.transport(), crypto, sid)?;
        let mut chunk = ex
            .subscribe_with(|b| {
                b.keep_subs(keep_subscriptions)?
                    .min_int_floor(min_interval_s)?
                    .max_int_ceil(max_interval_s)?
                    .attr_requests_from(&paths)?
                    .fabric_filtered(true)?
                    .end()
            })
            .await?;
        let mut chunks = 0u32;
        loop {
            chunks += 1;
            // Synchronous: the RX slot is held until `complete()`.
            let units = {
                let r = chunk.response()?;
                apply_report(&r)
            };
            if units > 0 {
                defmt::debug!("subscribe: priming carried {} MeasurementUnit value(s)", units);
            }
            match chunk.complete().await? {
                SubscribeOutcome::NextChunk(next) => chunk = next,
                SubscribeOutcome::Established(e) => break Ok::<_, MatterError>((e.subscription_id, e.max_int, chunks)),
            }
        }
    })
    .await;
    match r {
        Ok(Ok((subscription_id, max_int, chunks))) => {
            // Before the machine hears of it: later reports of this subscription are
            // accepted from now on.
            set_expected(Some(subscription_id));
            info!(
                "subscribe: ESTABLISHED: subscription {} (max interval {} s, requested {}-{} s) in {} ms, priming {} chunk(s)",
                subscription_id,
                max_int,
                min_interval_s,
                max_interval_s,
                t.elapsed().as_millis(),
                chunks
            );
            Event::SubscribeEstablished { subscription_id, max_interval_s: max_int }
        }
        Ok(Err(e)) => {
            warn!("subscribe: request failed after {} ms: {}", t.elapsed().as_millis(), defmt::Debug2Format(&e));
            Event::SubscribeFailed
        }
        Err(_) => {
            warn!("subscribe: request timed out after {} s", SUBSCRIBE_TIMEOUT.as_secs());
            Event::SubscribeFailed
        }
    }
}

/// Applies every attribute of a report (one chunk) to the store. Returns the number of
/// valid `MeasurementUnit` values it carried.
fn apply_report(r: &ReportDataResp<'_>) -> u32 {
    let Some(reports) = &r.attr_reports else { return 0 }; // an empty keep-alive
    let mut units = 0;
    for ar in reports.iter() {
        let (path, value) = match ar {
            Ok(AttrResp::Data(d)) => (d.path, report::raw_value(&d.data)),
            Ok(AttrResp::Status(st)) => (st.path, Ok(RawValue::Status(st.status.status as u8))),
            Err(_) => {
                warn!("subscribe: malformed attribute report");
                continue;
            }
        };
        let (Some(endpoint), Some(cluster), Some(attr)) = (path.endpoint, path.cluster, path.attr) else { continue };
        if endpoint != store::ENDPOINT {
            continue;
        }
        if apply_attribute(cluster, attr, value) {
            units += 1;
        }
    }
    units
}

// --- Reports of the live subscription ------------------------------------------------

/// The subscription whose reports are accepted: the last one established. Kept across a
/// loss, so a report of it revives the subscription (the device kept it, or resumed it).
static EXPECTED: BlockingMutex<CriticalSectionRawMutex, Cell<Option<u32>>> = BlockingMutex::new(Cell::new(None));

fn set_expected(id: Option<u32>) {
    EXPECTED.lock(|c| c.set(id));
}

fn expected() -> Option<u32> {
    EXPECTED.lock(|c| c.get())
}

/// Handles the reports the device sends on exchanges it opens: applies them to the store,
/// answers `StatusResponse` (`InvalidSubscription` for a subscription that is not ours,
/// so the device drops it), and announces the end of each report to the driver.
///
/// Nothing is awaited while the received message is held: rs-matter has one RX slot
/// (issue #721), so decoding and the store update are synchronous.
struct Reports;

impl ExchangeHandler for Reports {
    async fn handle(&self, mut ex: Exchange<'_>) -> Result<(), MatterError> {
        if ex.rx().is_err() {
            ex.recv_fetch().await?;
        }
        if ex.rx()?.meta().proto_opcode != OpCode::ReportData as u8 {
            let op = ex.rx()?.meta().proto_opcode;
            warn!("matter: unexpected Interaction Model request (opcode 0x{:02X}) from the device; refused", op);
            return ex
                .send_with(|_, wb| {
                    StatusResp::write(wb, IMStatusCode::InvalidAction)?;
                    Ok(Some(OpCode::StatusResponse.into()))
                })
                .await;
        }
        loop {
            let (subscription_id, ok, more, suppress, units) = {
                let r = ReportDataResp::from_tlv(&TLVElement::new(ex.rx()?.payload()))?;
                let ok = r.subscription_id.is_some() && r.subscription_id == expected();
                let units = if ok { apply_report(&r) } else { 0 };
                (r.subscription_id, ok, r.more_chunks.unwrap_or(false), r.suppress_response.unwrap_or(false), units)
            };
            if !ok {
                warn!("matter: report of subscription {} (ours: {}); answered InvalidSubscription", subscription_id, expected());
            } else if units > 0 {
                warn!("subscribe: MeasurementUnit outside the priming: the device restarted; warm-up restarted");
            }
            let status = if ok { IMStatusCode::Success } else { IMStatusCode::InvalidSubscription };
            if !ok || !suppress {
                ex.send_with(|_, wb| {
                    StatusResp::write(wb, status)?;
                    Ok(Some(OpCode::StatusResponse.into()))
                })
                .await?;
            }
            if !ok {
                return Ok(());
            }
            if !more {
                if let Some(id) = subscription_id {
                    report_done(id);
                }
                break;
            }
            ex.recv_fetch().await?;
        }
        ex.acknowledge().await
    }
}

/// Accept loops of the responder: a report and an incoming CASE (Sigma1) can arrive
/// together, and one more keeps a loop free while another waits for an MRP ack.
const ACCEPT_LOOPS: usize = 3;

/// Answers what the device opens towards the bridge: reports of the subscription (above)
/// and CASE, so the device can open a session to resume its subscription by itself.
/// Run next to `matter.run(...)`; returns only on a transport error.
pub async fn responder(matter: &'static Matter<'static>, crypto: &TheCrypto) -> Result<(), MatterError> {
    let handler = ChainedExchangeHandler::new(PROTO_ID_INTERACTION_MODEL, Reports, SecureChannel::new(matter, crypto, ()));
    Responder::new("bridge", handler, matter, 0).run::<ACCEPT_LOOPS>().await
}
