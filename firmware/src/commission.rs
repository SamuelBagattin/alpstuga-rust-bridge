//! Commissioning a device into the bridge's fabric (stage R4), and the CASE session.
//!
//! Phase 1 runs over the PASE session of a BLE pairing attempt ([`over_pase`]):
//! 1. **attestation**: ArmFailSafe, Basic Information VendorID/ProductID, the DAC and the
//!    PAI (CertificateChainRequest), AttestationRequest with a random nonce, then the
//!    verifier of `core::attestation` against the production PAA store. A device whose
//!    attestation is not proven is refused: fail-safe disarmed, nothing installed;
//! 2. **credentials**: CSRRequest with a random nonce; the NOCSR elements must be signed
//!    by the attested DAC over the elements and the PASE challenge; the NOC is issued by
//!    the bridge's root CA; AddTrustedRootCertificate, AddNOC (with the fabric's random
//!    IPK epoch key);
//! 3. **Thread network**: SetRegulatoryConfig, AddOrUpdateThreadNetwork with our active
//!    dataset (copied, sent, wiped), ArmFailSafe again for the join, ConnectNetwork.
//!
//! Phase 2 runs over Thread once BLE is released ([`finish`]): wait for the device in
//! the neighbour table, find its operational service in our SRP server, establish CASE
//! to it, then CommissioningComplete. The device is recorded in `bridge_kv`, and after
//! a reboot [`reconnect`] establishes CASE again from the stored address (or from SRP).
//!
//! rs-matter's onboard commissioner is not used: its attestation step is a placeholder,
//! and verifying the NOCSR signature needs the CSR step in our hands.

use core::cell::RefCell;
use core::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
use core::num::NonZeroU8;

use alpstuga_bridge_core::attestation::{self, Evidence, Policy};
use alpstuga_bridge_core::commissioning::{
    self as cs, CaseState, DeviceInfo, FabricInfo, Failure as CFailure, Stage as CStage, Status as CStatus,
};
use alpstuga_bridge_core::thread as th;
use defmt::{error, info, warn};
use embassy_futures::select::{Either, select};
use embassy_futures::yield_now;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use openthread::{OpenThread, sys};
use rs_matter::Matter;
use rs_matter::cert::r#gen::VALID_FOREVER;
use rs_matter::clusters::basic_info::BasicInformationClient as _;
use rs_matter::clusters::gen_comm::{CommissioningErrorEnum, GeneralCommissioningClient as _, RegulatoryLocationTypeEnum};
use rs_matter::clusters::net_comm::{Feature as NetFeature, NetworkCommissioningClient as _, NetworkCommissioningStatusEnum};
use rs_matter::clusters::noc::{CertificateChainTypeEnum, NodeOperationalCertStatusEnum, OperationalCredentialsClient as _};
use rs_matter::crypto::{Crypto, Rng as _};
use rs_matter::dm::ROOT_ENDPOINT_ID as EP0;
use rs_matter::error::Error as MatterError;
use rs_matter::onboard::noc::NocGenerator;
use rs_matter::sc::case::CaseInitiator;
use rs_matter::tlv::{OctetStr, TLVElement};
use rs_matter::transport::exchange::Exchange;
use rs_matter::transport::network::{Address, NoNetwork};
use rs_matter::transport::session::PeerMrpParams;

use crate::fabric::{ADMIN_VENDOR_ID, Controller, Device};
use crate::kv::BridgeKv;
use crate::mesh::{self, Neighbour, OtUdp};
use crate::pairing::{TheCrypto, cpu_timed};
use crate::persist::zeroize;

/// Fail-safe for the PASE phase (attestation, credentials, network configuration).
const FAILSAFE_PASE_SECS: u16 = 180;
/// Fail-safe re-armed just before ConnectNetwork: the join, discovery, CASE and
/// CommissioningComplete must all fit in it, or the device rolls everything back.
const FAILSAFE_JOIN_SECS: u16 = 300;
/// Each IM exchange over BTP or Thread.
const STEP_TIMEOUT: Duration = Duration::from_secs(30);
/// ConnectNetwork: a device answers once it has attached (or never, without concurrent
/// BLE and Thread).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
const JOIN_TIMEOUT: Duration = Duration::from_secs(120);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(90);
const CASE_TIMEOUT: Duration = Duration::from_secs(45);
const CASE_TRIES: u32 = 3;

/// Everything commissioning needs besides BLE.
pub struct Bridge {
    pub kv: &'static mut BridgeKv,
    pub controller: Option<Controller>,
    pub ot: Option<OpenThread<'static>>,
    pub udp: Option<&'static OtUdp>,
}

// --- Status for /health -------------------------------------------------------------

static STATUS: Mutex<CriticalSectionRawMutex, RefCell<CStatus>> = Mutex::new(RefCell::new(CStatus::new()));

/// Calls `f` with the commissioning status.
pub fn with_status<R>(f: impl FnOnce(&CStatus) -> R) -> R {
    STATUS.lock(|s| f(&s.borrow()))
}

fn update(f: impl FnOnce(&mut CStatus)) {
    STATUS.lock(|s| f(&mut s.borrow_mut()));
}

fn set_stage(stage: CStage) {
    update(|s| s.stage = stage);
}

fn fail(f: CFailure) -> alpstuga_bridge_core::pairing::Failure {
    update(|s| {
        s.stage = CStage::Failed;
        s.failure = Some(f);
    });
    warn!("commission: failed: {}", f.as_str());
    alpstuga_bridge_core::pairing::Failure::Commissioning
}

/// Records a failure detected before any exchange with the device.
pub fn fail_public(f: CFailure) {
    let _ = fail(f);
}

/// Publishes the fabric's public identifiers.
pub fn publish_fabric(c: &Controller) {
    update(|s| {
        s.fabric = Some(FabricInfo {
            fabric_id: c.fabric_id,
            compressed_fabric_id: c.compressed_fabric_id,
            node_id: c.node_id,
            fabric_index: c.fab_idx.get(),
        })
    });
}

/// Publishes the commissioned device.
pub fn publish_device(d: &Device, rloc16: Option<u16>) {
    update(|s| {
        s.device = Some(DeviceInfo {
            node_id: d.node_id,
            vendor_id: d.vendor_id,
            product_id: d.product_id,
            address: (d.address != [0; 16]).then_some(d.address),
            rloc16: rloc16.or(s.device.and_then(|x| x.rloc16)),
        })
    });
}

// --- Phase 1, over PASE --------------------------------------------------------------

/// What phase 1 achieved, recorded before ConnectNetwork: a device without concurrent
/// BLE and Thread drops the BLE link instead of answering it.
#[derive(Clone)]
pub struct Phase1 {
    pub device: Device,
    pub neighbours_before: heapless::Vec<Neighbour, 16>,
    pub concurrent: bool,
    pub connect_sent: Instant,
}

static PHASE1: Mutex<CriticalSectionRawMutex, RefCell<Option<Phase1>>> = Mutex::new(RefCell::new(None));

/// Takes phase 1's outcome, if it got as far as ConnectNetwork.
pub fn take_phase1() -> Option<Phase1> {
    PHASE1.lock(|p| p.borrow_mut().take())
}

/// Clears the status before a commissioning attempt.
pub fn begin() {
    PHASE1.lock(|p| *p.borrow_mut() = None);
    update(|s| {
        s.stage = CStage::Attestation;
        s.failure = None;
        s.attestation = None;
        s.attestation_ms = None;
        s.join_ms = None;
        s.case_ms = None;
        s.case_cpu_ms = None;
        s.case_block_ms = None;
    });
}

fn ex<'m>(matter: &'m Matter<'m>, crypto: &TheCrypto, sid: u32) -> Result<Exchange<'m>, MatterError> {
    Exchange::initiate_for_session(matter.transport(), crypto, sid)
}

/// Bounded IM step: `Ok(value)` or logs `what` and returns the failure.
async fn step<T>(what: &str, f: impl Future<Output = Result<T, MatterError>>, on_err: CFailure) -> Result<T, alpstuga_bridge_core::pairing::Failure> {
    match with_timeout(STEP_TIMEOUT, f).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => {
            warn!("commission: {} failed: {}", what, defmt::Debug2Format(&e));
            Err(fail(on_err))
        }
        Err(_) => {
            warn!("commission: {} timed out", what);
            Err(fail(on_err))
        }
    }
}

async fn arm_fail_safe(matter: &'static Matter<'static>, crypto: &TheCrypto, sid: u32, secs: u16, breadcrumb: u64) -> Result<(), MatterError> {
    let h = ex(matter, crypto, sid)?
        .general_commissioning()
        .arm_fail_safe(EP0, |r| r.expiry_length_seconds(secs)?.breadcrumb(breadcrumb)?.end())
        .await?;
    let code = h.response()?.error_code()?;
    h.complete().await?;
    if code != CommissioningErrorEnum::OK {
        warn!("commission: ArmFailSafe({} s): {}", secs, defmt::Debug2Format(&code));
        return Err(rs_matter::error::ErrorCode::Failure.into());
    }
    Ok(())
}

/// Copies `src` into `dst`; returns the length.
fn copy_into(dst: &mut [u8], src: &[u8]) -> Result<usize, MatterError> {
    let d = dst.get_mut(..src.len()).ok_or(rs_matter::error::ErrorCode::NoSpace)?;
    d.copy_from_slice(src);
    Ok(src.len())
}

async fn cert_chain(
    matter: &'static Matter<'static>,
    crypto: &TheCrypto,
    sid: u32,
    kind: CertificateChainTypeEnum,
    out: &mut [u8],
) -> Result<usize, MatterError> {
    let h = ex(matter, crypto, sid)?
        .operational_credentials()
        .certificate_chain_request(EP0, |r| r.certificate_type(kind)?.end())
        .await?;
    let n = copy_into(out, h.response()?.certificate()?.0)?;
    h.complete().await?;
    Ok(n)
}

/// Phase 1 over the PASE session `sid`. On success the device holds our NOC and our
/// Thread network, and [`take_phase1`] returns what [`finish`] needs.
pub async fn over_pase(
    matter: &'static Matter<'static>,
    crypto: &TheCrypto,
    bridge: &mut Bridge,
    sid: u32,
    now_unix: u64,
) -> Result<(), alpstuga_bridge_core::pairing::Failure> {
    let Some(controller) = bridge.controller.as_mut() else {
        return Err(fail(CFailure::NoFabric));
    };
    info!("commission: phase 1 over PASE session {}, time unix {}", sid, now_unix);
    let Some(ot) = bridge.ot.clone() else {
        warn!("commission: Thread is not running");
        return Err(fail(CFailure::NetworkConfig));
    };

    // 1. Attestation.
    set_stage(CStage::Attestation);
    let t_att = Instant::now();
    step("ArmFailSafe", arm_fail_safe(matter, crypto, sid, FAILSAFE_PASE_SECS, 0), CFailure::AttestationExchange).await?;
    let vid = step(
        "read VendorID",
        async { ex(matter, crypto, sid)?.basic_information().vendor_id_read(0).await },
        CFailure::AttestationExchange,
    )
    .await?;
    let pid = step(
        "read ProductID",
        async { ex(matter, crypto, sid)?.basic_information().product_id_read(0).await },
        CFailure::AttestationExchange,
    )
    .await?;
    let vid: u16 = vid.into();
    info!("commission: Basic Information: vendor 0x{:04x}, product 0x{:04x}", vid, pid);

    let mut dac = [0u8; 600];
    let mut pai = [0u8; 600];
    let dac_len = step(
        "CertificateChainRequest(DAC)",
        cert_chain(matter, crypto, sid, CertificateChainTypeEnum::DACCertificate, &mut dac),
        CFailure::AttestationExchange,
    )
    .await?;
    let pai_len = step(
        "CertificateChainRequest(PAI)",
        cert_chain(matter, crypto, sid, CertificateChainTypeEnum::PAICertificate, &mut pai),
        CFailure::AttestationExchange,
    )
    .await?;
    let mut nonce = [0u8; attestation::NONCE_LEN];
    if crypto.rand().map(|mut r| r.fill_bytes(&mut nonce)).is_err() {
        return Err(fail(CFailure::Internal));
    }
    let mut elements = [0u8; 1024];
    let mut signature = [0u8; 64];
    let (el_len, sig_len) = step(
        "AttestationRequest",
        async {
            let h = ex(matter, crypto, sid)?
                .operational_credentials()
                .attestation_request(EP0, |r| r.attestation_nonce(OctetStr::new(&nonce))?.end())
                .await?;
            let lens = {
                let resp = h.response()?;
                (copy_into(&mut elements, resp.attestation_elements()?.0)?, copy_into(&mut signature, resp.attestation_signature()?.0)?)
            };
            h.complete().await?;
            Ok(lens)
        },
        CFailure::AttestationExchange,
    )
    .await?;
    let Some(challenge) = attestation_challenge(matter, sid) else {
        warn!("commission: the PASE session has no attestation challenge");
        return Err(fail(CFailure::Internal));
    };
    info!(
        "commission: attestation data: DAC {} B, PAI {} B, elements {} B, signature {} B ({} ms since ArmFailSafe)",
        dac_len,
        pai_len,
        el_len,
        sig_len,
        t_att.elapsed().as_millis()
    );

    let evidence = Evidence {
        dac: &dac[..dac_len],
        pai: &pai[..pai_len],
        elements: &elements[..el_len],
        signature: &signature[..sig_len],
        nonce: &nonce,
        challenge: &challenge,
        vendor_id: vid,
        product_id: pid,
    };
    let t_verify = Instant::now();
    let verdict = match verify_yielding(&evidence).await {
        Ok(v) => v,
        Err(r) => {
            update(|s| s.attestation = Some(r.as_str()));
            error!("attestation: REFUSED: {} ({} ms); the device is not commissioned", r.as_str(), t_verify.elapsed().as_millis());
            // Roll the device back: nothing was installed, close the fail-safe.
            let _ = with_timeout(STEP_TIMEOUT, arm_fail_safe(matter, crypto, sid, 0, 0)).await;
            return Err(fail(CFailure::AttestationRefused));
        }
    };
    let cert_id = core::str::from_utf8(&verdict.certificate_id).unwrap_or("?");
    info!(
        "attestation: VERIFIED in {} ms: DAC vendor 0x{:04x} product 0x{:04x} <- PAI <- PAA #{} (SKID {=[u8]:02X}), \
         CD certification type {} (2 = official), certificate id {}, nonce and challenge checked",
        t_verify.elapsed().as_millis(),
        verdict.vendor_id,
        verdict.product_id,
        verdict.paa_index,
        verdict.paa_skid[..],
        verdict.certification_type,
        cert_id
    );
    let att_ms = t_att.elapsed().as_millis() as u32;
    update(|s| {
        s.attestation = Some("verified");
        s.attestation_ms = Some(att_ms);
    });

    // 2. Credentials.
    set_stage(CStage::Credentials);
    let node_id = controller.next_node_id();
    let mut csr_nonce = [0u8; 32];
    if crypto.rand().map(|mut r| r.fill_bytes(&mut csr_nonce)).is_err() {
        return Err(fail(CFailure::Internal));
    }
    let mut nocsr = [0u8; 600];
    let mut nocsr_sig = [0u8; 64];
    let (nocsr_len, nocsr_sig_len) = step(
        "CSRRequest",
        async {
            let h = ex(matter, crypto, sid)?
                .operational_credentials()
                .csr_request(EP0, |r| r.csr_nonce(OctetStr::new(&csr_nonce))?.is_for_update_noc(None)?.end())
                .await?;
            let lens = {
                let resp = h.response()?;
                (copy_into(&mut nocsr, resp.nocsr_elements()?.0)?, copy_into(&mut nocsr_sig, resp.attestation_signature()?.0)?)
            };
            h.complete().await?;
            Ok(lens)
        },
        CFailure::Csr,
    )
    .await?;
    // The CSR must come from the attested device: its DAC signs the NOCSR elements.
    if !attestation::verify_p256(&verdict.dac_public_key, &[&nocsr[..nocsr_len], &challenge], &nocsr_sig[..nocsr_sig_len]) {
        error!("commission: the NOCSR elements are not signed by the attested DAC");
        let _ = with_timeout(STEP_TIMEOUT, arm_fail_safe(matter, crypto, sid, 0, 0)).await;
        return Err(fail(CFailure::Csr));
    }
    let csr = match nocsr_parts(&nocsr[..nocsr_len], &csr_nonce) {
        Some(c) => c,
        None => {
            error!("commission: NOCSR elements malformed or nonce not echoed");
            return Err(fail(CFailure::Csr));
        }
    };

    let mut rcac = [0u8; 400];
    let mut ipk = [0u8; 16];
    let fab_idx = controller.fab_idx;
    let rcac_len = matter
        .with_state(|s| {
            let f = s.fabrics.fabric(fab_idx)?;
            ipk.copy_from_slice(f.ipk().epoch_key().access());
            copy_into(&mut rcac, f.root_ca())
        })
        .map_err(|_| fail(CFailure::NoFabric))?;
    let mut noc_buf = [0u8; 1000];
    let noc_len = {
        let mut noc_gen = NocGenerator::create(controller.signing_key().reference(), &rcac[..rcac_len], &[], &mut noc_buf)
            .map_err(|e| {
                warn!("commission: NOC generator: {}", defmt::Debug2Format(&e));
                fail(CFailure::Internal)
            })?;
        match noc_gen.generate(crypto, csr, node_id, &[], VALID_FOREVER) {
            Ok(noc) => noc.len(),
            Err(e) => {
                warn!("commission: NOC for the CSR: {}", defmt::Debug2Format(&e));
                return Err(fail(CFailure::Csr));
            }
        }
    };
    info!(
        "commission: NOC issued by the bridge's root CA: node 0x{:016X} in fabric 0x{:016X}, {} B (Matter TLV), NOCSR signed by the DAC",
        node_id,
        controller.fabric_id,
        noc_len
    );
    step(
        "AddTrustedRootCertificate",
        async {
            ex(matter, crypto, sid)?
                .operational_credentials()
                .add_trusted_root_certificate(EP0, |r| r.root_ca_certificate(OctetStr::new(&rcac[..rcac_len]))?.end())
                .await
        },
        CFailure::AddNoc,
    )
    .await?;
    let admin = controller.node_id;
    let added = step(
        "AddNOC",
        async {
            let h = ex(matter, crypto, sid)?
                .operational_credentials()
                .add_noc(EP0, |r| {
                    r.noc_value(OctetStr::new(&noc_buf[..noc_len]))?
                        .icac_value(None)?
                        .ipk_value(OctetStr::new(&ipk))?
                        .case_admin_subject(admin)?
                        .admin_vendor_id(ADMIN_VENDOR_ID)?
                        .end()
                })
                .await?;
            let r = {
                let resp = h.response()?;
                (resp.status_code()?, resp.fabric_index()?)
            };
            h.complete().await?;
            Ok(r)
        },
        CFailure::AddNoc,
    )
    .await;
    zeroize(&mut ipk);
    let (status, fabric_index) = added?;
    if status != NodeOperationalCertStatusEnum::OK {
        warn!("commission: AddNOC: {}", defmt::Debug2Format(&status));
        return Err(fail(CFailure::AddNoc));
    }
    let fabric_index_on_device = fabric_index.unwrap_or(0);
    info!("commission: AddNOC OK: our fabric is index {} on the device", fabric_index_on_device);
    if let Err(e) = controller.node_id_used(node_id, bridge.kv) {
        warn!("commission: next node ID not saved: {}", defmt::Debug2Format(&e));
    }

    // 3. Thread network.
    set_stage(CStage::ThreadNetwork);
    let features = step(
        "read NetworkCommissioning FeatureMap",
        async { ex(matter, crypto, sid)?.network_commissioning().feature_map_read(EP0).await },
        CFailure::NetworkConfig,
    )
    .await?;
    if !NetFeature::from_bits_truncate(features).contains(NetFeature::THREAD_NETWORK_INTERFACE) {
        warn!("commission: the device has no Thread network interface (FeatureMap 0x{:x})", features);
        return Err(fail(CFailure::NetworkConfig));
    }
    let concurrent = step(
        "read SupportsConcurrentConnection",
        async { ex(matter, crypto, sid)?.general_commissioning().supports_concurrent_connection_read(EP0).await },
        CFailure::NetworkConfig,
    )
    .await
    .unwrap_or(false);
    let reg = step(
        "SetRegulatoryConfig",
        async {
            let h = ex(matter, crypto, sid)?
                .general_commissioning()
                .set_regulatory_config(EP0, |r| {
                    r.new_regulatory_config(RegulatoryLocationTypeEnum::Indoor)?.country_code("XX")?.breadcrumb(1)?.end()
                })
                .await?;
            let c = h.response()?.error_code()?;
            h.complete().await?;
            Ok(c)
        },
        CFailure::NetworkConfig,
    )
    .await?;
    if reg != CommissioningErrorEnum::OK {
        warn!("commission: SetRegulatoryConfig: {}", defmt::Debug2Format(&reg));
        return Err(fail(CFailure::NetworkConfig));
    }

    // The active dataset: copied out of OpenThread, sent, wiped.
    let mut tlvs = [0u8; 254];
    let tlv_len = active_dataset(&ot, &mut tlvs);
    let summary = th::summarize(&tlvs[..tlv_len]).unwrap_or_default();
    let fp = th::fingerprint(&tlvs[..tlv_len]);
    let Some(xpan) = summary.ext_pan_id else {
        zeroize(&mut tlvs);
        warn!("commission: our active dataset has no extended PAN ID");
        return Err(fail(CFailure::NetworkConfig));
    };
    let added = step(
        "AddOrUpdateThreadNetwork",
        async {
            let h = ex(matter, crypto, sid)?
                .network_commissioning()
                .add_or_update_thread_network(EP0, |r| r.operational_dataset(OctetStr::new(&tlvs[..tlv_len]))?.breadcrumb(Some(2))?.end())
                .await?;
            let r = {
                let resp = h.response()?;
                (resp.networking_status()?, resp.network_index()?)
            };
            h.complete().await?;
            Ok(r)
        },
        CFailure::NetworkConfig,
    )
    .await;
    zeroize(&mut tlvs);
    let (status, index) = added?;
    if status != NetworkCommissioningStatusEnum::Success {
        warn!("commission: AddOrUpdateThreadNetwork: {}", defmt::Debug2Format(&status));
        return Err(fail(CFailure::NetworkConfig));
    }
    info!(
        "commission: AddOrUpdateThreadNetwork OK (network index {}): dataset fingerprint {=[u8]:02x}, ext PAN {=[u8]:02x}; \
         concurrent BLE+Thread: {}",
        index,
        fp[..],
        xpan[..],
        concurrent
    );
    step("ArmFailSafe (join)", arm_fail_safe(matter, crypto, sid, FAILSAFE_JOIN_SECS, 3), CFailure::NetworkConfig).await?;

    let device = Device { node_id, fabric_index_on_device, vendor_id: vid, product_id: pid, address: [0; 16], port: mesh::PORT };
    PHASE1.lock(|p| {
        *p.borrow_mut() = Some(Phase1 { device, neighbours_before: mesh::neighbours(&ot), concurrent, connect_sent: Instant::now() })
    });
    set_stage(CStage::Joining);
    info!("commission: ConnectNetwork sent; fail-safe {} s", FAILSAFE_JOIN_SECS);
    let t = Instant::now();
    let r = with_timeout(CONNECT_TIMEOUT, async {
        let h = ex(matter, crypto, sid)?
            .network_commissioning()
            .connect_network(EP0, |r| r.network_id(OctetStr::new(&xpan))?.breadcrumb(Some(4))?.end())
            .await?;
        let r = {
            let resp = h.response()?;
            (resp.networking_status()?, resp.error_value()?.into_option())
        };
        h.complete().await?;
        Ok::<_, MatterError>(r)
    })
    .await;
    match r {
        Ok(Ok((NetworkCommissioningStatusEnum::Success, _))) => {
            info!("commission: ConnectNetwork: Success after {} ms (the device attached)", t.elapsed().as_millis())
        }
        Ok(Ok((s, e))) => {
            warn!("commission: ConnectNetwork: {} (error value {})", defmt::Debug2Format(&s), e);
            PHASE1.lock(|p| *p.borrow_mut() = None);
            return Err(fail(CFailure::NetworkConfig));
        }
        Ok(Err(e)) => info!("commission: ConnectNetwork: no answer ({}); looking for the device on Thread", defmt::Debug2Format(&e)),
        Err(_) => info!("commission: ConnectNetwork: no answer in {} s; looking for the device on Thread", CONNECT_TIMEOUT.as_secs()),
    }
    Ok(())
}

/// Runs the four signature checks one at a time, yielding in between, and logs each.
async fn verify_yielding(ev: &Evidence<'_>) -> Result<attestation::Verdict, attestation::Refusal> {
    let Some(now) = crate::time::unix_now() else {
        // Checked before the attempt; kept as a guard.
        return Err(attestation::Refusal::Expired);
    };
    let t = Instant::now();
    let prepared = attestation::prepare(ev, &Policy::PRODUCTION, now)?;
    info!("attestation: structure, chain, store, VID/PID, validity at unix {}, nonce and CD content checked in {} ms", now, t.elapsed().as_millis());
    let mut longest = 0;
    for c in prepared.checks() {
        yield_now().await;
        let t = Instant::now();
        let r = c.run();
        let ms = t.elapsed().as_millis();
        longest = longest.max(ms);
        info!("attestation: {}: {} in {} ms", c.what, if r.is_ok() { "valid" } else { "INVALID" }, ms);
        r?;
    }
    info!("attestation: longest blocking signature check {} ms", longest);
    prepared.finish()
}

fn attestation_challenge(matter: &Matter<'_>, sid: u32) -> Option<[u8; attestation::CHALLENGE_LEN]> {
    matter.with_state(|s| s.sessions.get(sid).and_then(|x| x.get_att_challenge()).map(|c| *c.access()))
}

/// The CSR (ctx 1) of the NOCSR elements, if they echo `nonce` (ctx 2).
fn nocsr_parts<'a>(nocsr: &'a [u8], nonce: &[u8; 32]) -> Option<&'a [u8]> {
    let root = TLVElement::new(nocsr).structure().ok()?;
    let csr = root.ctx(1).ok()?.str().ok()?;
    let echo = root.ctx(2).ok()?.str().ok()?;
    (echo == &nonce[..]).then_some(csr)
}

/// Copies the active dataset TLVs into `out`; returns their length (0 if none).
fn active_dataset(ot: &OpenThread<'static>, out: &mut [u8; 254]) -> usize {
    ot.with_instance(|i| {
        // SAFETY: plain C struct, all-zero is valid; `i` is the live instance.
        let mut t: sys::otOperationalDatasetTlvs = unsafe { core::mem::zeroed() };
        let err = unsafe { sys::otDatasetGetActiveTlvs(i, &mut t) };
        let n = if err == 0 { usize::from(t.mLength).min(254) } else { 0 };
        out[..n].copy_from_slice(&t.mTlvs[..n]);
        zeroize(&mut t.mTlvs);
        n
    })
}

// --- Phase 2, over Thread -------------------------------------------------------------

/// Join, discovery, CASE and CommissioningComplete, with rs-matter running on the
/// Thread UDP socket.
pub async fn finish(matter: &'static Matter<'static>, crypto: &TheCrypto, bridge: &mut Bridge, p1: Phase1) -> Result<(), CFailure> {
    let (Some(ot), Some(udp), Some(controller)) = (bridge.ot.clone(), bridge.udp, bridge.controller.as_ref()) else {
        return Err(CFailure::Internal);
    };
    let fab_idx = controller.fab_idx;
    let label = cs::operational_instance(controller.compressed_fabric_id, p1.device.node_id);
    let flow = async {
        // Joining: the device appears in our neighbour table.
        set_stage(CStage::Joining);
        let t = p1.connect_sent;
        let joined = loop {
            if let Some(n) = mesh::neighbours(&ot).into_iter().find(|n| !p1.neighbours_before.contains(n)) {
                break Some(n);
            }
            if t.elapsed() > JOIN_TIMEOUT {
                break None;
            }
            Timer::after(Duration::from_millis(500)).await;
        };
        let Some(n) = joined else {
            warn!("mesh: no new neighbour within {} s of ConnectNetwork", JOIN_TIMEOUT.as_secs());
            return Err(CFailure::JoinTimeout);
        };
        let join_ms = t.elapsed().as_millis() as u32;
        update(|s| s.join_ms = Some(join_ms));
        info!(
            "mesh: the device JOINED our network {} ms after ConnectNetwork: RLOC16 0x{:04x}, ext address {:016x}, {}",
            join_ms,
            n.rloc16,
            n.ext_address,
            if n.is_child { "child" } else { "router" }
        );
        if p1.concurrent {
            info!("commission: (the device announced concurrent BLE and Thread connections)");
        }
        publish_device(&p1.device, Some(n.rloc16));

        // Discovery through our SRP server.
        set_stage(CStage::Discovery);
        let td = Instant::now();
        let op = loop {
            if let Some(op) = mesh::srp_find(&ot, label.as_str()) {
                break Some(op);
            }
            if td.elapsed() > DISCOVERY_TIMEOUT {
                break None;
            }
            Timer::after(Duration::from_secs(1)).await;
        };
        mesh::srp_log(&ot);
        let Some(op) = op else {
            warn!("mesh: {}._matter._tcp not registered with our SRP server within {} s", label.as_str(), DISCOVERY_TIMEOUT.as_secs());
            return Err(CFailure::NotFound);
        };
        info!(
            "mesh: SRP registration of {}._matter._tcp seen {} ms after the join: [{}]:{}, SII {} ms, SAI {} ms, SAT {} ms",
            label.as_str(),
            td.elapsed().as_millis(),
            Ipv6Addr::from(op.address),
            op.port,
            op.mrp.sii,
            op.mrp.sai,
            op.mrp.sat
        );
        let mut device = p1.device;
        device.address = op.address;
        device.port = op.port;
        publish_device(&device, None);

        // CASE, then CommissioningComplete over it.
        set_stage(CStage::Case);
        let sid = case_connect(matter, crypto, fab_idx, device.node_id, op.address, op.port, Some(op.mrp)).await?;
        set_stage(CStage::Completing);
        let t = Instant::now();
        let code = with_timeout(STEP_TIMEOUT, async {
            let h = ex(matter, crypto, sid)?.general_commissioning().commissioning_complete(EP0).await?;
            let c = h.response()?.error_code()?;
            h.complete().await?;
            Ok::<_, MatterError>(c)
        })
        .await;
        match code {
            Ok(Ok(CommissioningErrorEnum::OK)) => {
                info!("commission: CommissioningComplete OK over CASE in {} ms: the device is COMMISSIONED", t.elapsed().as_millis())
            }
            Ok(Ok(c)) => {
                warn!("commission: CommissioningComplete: {}", defmt::Debug2Format(&c));
                return Err(CFailure::Complete);
            }
            Ok(Err(e)) => {
                warn!("commission: CommissioningComplete failed: {}", defmt::Debug2Format(&e));
                return Err(CFailure::Complete);
            }
            Err(_) => {
                warn!("commission: CommissioningComplete timed out");
                return Err(CFailure::Complete);
            }
        }
        Ok(device)
    };
    let r = match select(matter.run(crypto, udp, udp, NoNetwork), flow).await {
        Either::First(e) => {
            warn!("matter: UDP transport stopped: {}", defmt::Debug2Format(&e));
            Err(CFailure::Internal)
        }
        Either::Second(r) => r,
    };
    match r {
        Ok(device) => {
            if let Err(e) = device.save(bridge.kv) {
                warn!("commission: device record not saved: {}", defmt::Debug2Format(&e));
            }
            set_stage(CStage::Done);
            Ok(())
        }
        Err(f) => {
            fail(f);
            Err(f)
        }
    }
}

/// Establishes CASE to `node_id` at `[addr]:port`; returns the session ID. Times the
/// handshake: wall clock, CPU time spent in its polls, longest single poll.
pub async fn case_connect(
    matter: &'static Matter<'static>,
    crypto: &TheCrypto,
    fab_idx: NonZeroU8,
    node_id: u64,
    addr: [u8; 16],
    port: u16,
    mrp: Option<PeerMrpParams>,
) -> Result<u32, CFailure> {
    for attempt in 1..=CASE_TRIES {
        matter.with_state(|s| s.sessions.remove_case_for_peer(fab_idx, node_id));
        matter.transport().notify_session_removed();
        update(|s| s.case = CaseState::Establishing);
        let peer = Address::Udp(SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::from(addr), port, 0, 0)));
        let t = Instant::now();
        let r = with_timeout(CASE_TIMEOUT, cpu_timed(async {
            let e = Exchange::initiate_plaintext(matter.transport(), crypto, peer).await?;
            CaseInitiator::perform(matter, e, crypto, fab_idx, node_id, mrp.as_ref()).await
        }))
        .await;
        let ms = t.elapsed().as_millis() as u32;
        match r {
            Ok((Ok(()), busy, longest)) => {
                let sid = matter.with_state(|s| s.sessions.get_for_node(fab_idx, node_id).map(|x| x.id()));
                let Some(sid) = sid else {
                    warn!("matter: CASE done but no session for the node");
                    continue;
                };
                let (cpu, block) = ((busy / 1000) as u32, (longest / 1000) as u32);
                update(|s| {
                    s.case = CaseState::Established;
                    s.case_sessions += 1;
                    s.case_ms = Some(ms);
                    s.case_cpu_ms = Some(cpu);
                    s.case_block_ms = Some(block);
                });
                info!(
                    "matter: CASE ESTABLISHED with node 0x{:016X} at [{}]:{} in {} ms (attempt {}): {} ms of CPU, \
                     longest blocking step {} ms; session {}",
                    node_id,
                    Ipv6Addr::from(addr),
                    port,
                    ms,
                    attempt,
                    cpu,
                    block,
                    sid
                );
                return Ok(sid);
            }
            Ok((Err(e), _, _)) => warn!("matter: CASE attempt {} failed after {} ms: {}", attempt, ms, defmt::Debug2Format(&e)),
            Err(_) => warn!("matter: CASE attempt {} timed out after {} s", attempt, CASE_TIMEOUT.as_secs()),
        }
        Timer::after(Duration::from_secs(2)).await;
    }
    update(|s| s.case = CaseState::Failed);
    Err(CFailure::Case)
}

/// After a reboot: CASE to the commissioned device from its stored address (or from
/// SRP), then one read over the session to prove it. Returns the session ID.
pub async fn reconnect(matter: &'static Matter<'static>, crypto: &TheCrypto, bridge: &mut Bridge, device: &Device) -> Result<u32, CFailure> {
    let (Some(ot), Some(controller)) = (bridge.ot.clone(), bridge.controller.as_ref()) else {
        return Err(CFailure::Internal);
    };
    let label = cs::operational_instance(controller.compressed_fabric_id, device.node_id);
    let (mut addr, mut port, mut mrp) = (device.address, device.port, None);
    if let Some(op) = mesh::srp_find(&ot, label.as_str()) {
        info!("mesh: {} found in our SRP server at [{}]:{}", label.as_str(), Ipv6Addr::from(op.address), op.port);
        (addr, port, mrp) = (op.address, op.port, Some(op.mrp));
    } else {
        info!("mesh: {} not in our SRP server (yet); using the stored address [{}]:{}", label.as_str(), Ipv6Addr::from(addr), port);
    }
    let sid = case_connect(matter, crypto, controller.fab_idx, device.node_id, addr, port, mrp).await?;
    if addr != device.address || port != device.port {
        let mut d = *device;
        d.address = addr;
        d.port = port;
        let _ = d.save(bridge.kv);
        publish_device(&d, None);
    }
    let t = Instant::now();
    let read = with_timeout(STEP_TIMEOUT, async {
        ex(matter, crypto, sid)?
            .basic_information()
            .vendor_name_read_with(0, |r| r.map(|s: &str| { let mut o: heapless::String<32> = heapless::String::new(); for c in s.chars() { if o.push(c).is_err() { break; } } o }))
            .await
    })
    .await;
    match read {
        Ok(Ok(Ok(name))) => info!("matter: read VendorName over CASE in {} ms: \"{}\"", t.elapsed().as_millis(), name.as_str()),
        other => warn!("matter: read over CASE failed: {}", defmt::Debug2Format(&other.is_ok())),
    }
    Ok(sid)
}
