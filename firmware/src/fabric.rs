//! The bridge's own Matter fabric (stage R4).
//!
//! Generated at the first boot of stage R4 and kept in `bridge_kv` (a design decision,
//! docs/PLAN.md): a random 64-bit fabric ID, a root CA key pair and its RCAC, the
//! bridge's operational key pair and its NOC (node 1, issued directly by the RCAC: no
//! ICAC), and a random 128-bit IPK epoch key. The C firmware's fabric is never imported,
//! and CHIP's public test IPK is never used.
//!
//! The fabric is installed in rs-matter's fabric table (so CASE can be initiated as that
//! fabric) and persisted by rs-matter itself (`FabricPersist`, keys 1..=255). The root
//! CA private key, which signs the devices' NOCs, is not part of rs-matter's `Fabric`:
//! it is kept in the bridge's own record ([`kv::keys::CONTROLLER`]).
//!
//! Certificates are valid from 2000-01-01 with no expiry (`VALID_FOREVER`): a device
//! without a clock must still accept them, and the fabric is the bridge's for good.
//! Nothing here is ever logged except public identifiers.

use core::num::NonZeroU8;

use defmt::{error, info, warn};
use embassy_time::Instant;
use rs_matter::Matter;
use rs_matter::cert::r#gen::VALID_FOREVER;
use rs_matter::crypto::{CanonAeadKey, CanonPkcSecretKey, Crypto, Rng as _, SecretKey as _, SigningSecretKey as _};
use rs_matter::error::{Error as MatterError, ErrorCode};
use rs_matter::fabric::FabricPersist;
use rs_matter::onboard::cac::RcacGenerator;
use rs_matter::onboard::noc::NocGenerator;

use crate::kv::{BridgeKv, keys};
use crate::persist::zeroize;

/// The bridge's node ID in its fabric.
pub const BRIDGE_NODE_ID: u64 = 0x0000_0000_0000_0001;
/// AdminVendorId sent in AddNOC. The project has no CSA vendor ID; the first test VID
/// is what open-source controllers without one use (a valid operational VID).
pub const ADMIN_VENDOR_ID: u16 = 0xFFF1;
/// The first node ID given to a commissioned device.
const FIRST_DEVICE_NODE_ID: u64 = 0x0000_0000_0000_0002;
/// Certificate buffers: Matter TLV, then the ASN.1 to-be-signed bytes after it.
const CERT_BUF: usize = 1000;

const RECORD_VERSION: u8 = 1;
const RECORD_LEN: usize = 1 + 1 + 8 + 32;

/// The bridge's fabric, once loaded or created.
pub struct Controller {
    pub fab_idx: NonZeroU8,
    pub fabric_id: u64,
    pub compressed_fabric_id: u64,
    pub node_id: u64,
    /// The root CA private key: signs the devices' NOCs (RCAC-direct). Secret.
    rcac_key: CanonPkcSecretKey,
    next_node_id: u64,
}

impl Controller {
    /// The root CA private key, to sign a NOC.
    pub fn signing_key(&self) -> &CanonPkcSecretKey {
        &self.rcac_key
    }

    /// The node ID for the next device to commission.
    pub fn next_node_id(&self) -> u64 {
        self.next_node_id
    }

    /// Records that `node_id` was given to a device.
    pub fn node_id_used(&mut self, node_id: u64, kv: &mut BridgeKv) -> Result<(), MatterError> {
        self.next_node_id = self.next_node_id.max(node_id + 1);
        self.save(kv)
    }

    fn save(&self, kv: &mut BridgeKv) -> Result<(), MatterError> {
        let mut rec = [0u8; RECORD_LEN];
        rec[0] = RECORD_VERSION;
        rec[1] = self.fab_idx.get();
        rec[2..10].copy_from_slice(&self.next_node_id.to_le_bytes());
        rec[10..42].copy_from_slice(self.rcac_key.access());
        let r = kv.set(keys::CONTROLLER, &rec);
        zeroize(&mut rec);
        r
    }
}

/// Loads the bridge's fabric from `bridge_kv`, or creates it at first boot.
pub fn load_or_create<C: Crypto>(matter: &Matter<'_>, crypto: &C, kv: &mut BridgeKv) -> Result<Controller, MatterError> {
    let started = Instant::now();
    let scratch: &mut [u8; 4096] = crate::pairing::psram_scratch();
    let loaded = matter.with_state(|s| s.fabrics.load_persist(&mut *kv, &mut scratch[..]));
    zeroize(&mut scratch[..]);
    if let Err(e) = loaded {
        error!("fabric: loading rs-matter's fabrics failed: {}", defmt::Debug2Format(&e));
    }

    if let Some(rec) = kv.get(keys::CONTROLLER) {
        if rec.len() == RECORD_LEN && rec[0] == RECORD_VERSION {
            let fab_idx = NonZeroU8::new(rec[1]).ok_or(ErrorCode::InvalidData)?;
            let next_node_id = u64::from_le_bytes(rec[2..10].try_into().unwrap_or_default());
            let mut rcac_key = CanonPkcSecretKey::new();
            rcac_key.try_load_from_slice(&rec[10..42])?;
            let ids = matter.with_state(|s| {
                s.fabrics.get(fab_idx).map(|f| (f.fabric_id(), f.compressed_fabric_id(), f.node_id()))
            });
            if let Some((fabric_id, compressed_fabric_id, node_id)) = ids {
                info!(
                    "fabric: loaded in {} ms: fabric 0x{:016X} (compressed 0x{:016X}), bridge node 0x{:016X}, index {}, next device node 0x{:016X}",
                    started.elapsed().as_millis(),
                    fabric_id,
                    compressed_fabric_id,
                    node_id,
                    fab_idx.get(),
                    next_node_id
                );
                return Ok(Controller { fab_idx, fabric_id, compressed_fabric_id, node_id, rcac_key, next_node_id });
            }
            warn!("fabric: the controller record names fabric index {} but rs-matter has no such fabric", fab_idx.get());
        } else {
            warn!("fabric: controller record of {} B, version {}: not understood", rec.len(), rec.first().copied());
        }
        return Err(ErrorCode::InvalidData.into());
    }
    create(matter, crypto, kv)
}

fn create<C: Crypto>(matter: &Matter<'_>, crypto: &C, kv: &mut BridgeKv) -> Result<Controller, MatterError> {
    let started = Instant::now();
    // A random fabric ID (0 and 0xFFFF_FFFF_FFFF_FFFF are reserved).
    let fabric_id = loop {
        let mut b = [0u8; 8];
        crypto.rand()?.fill_bytes(&mut b);
        let id = u64::from_be_bytes(b);
        if id != 0 && id != u64::MAX {
            break id;
        }
    };

    // Root CA: key pair and RCAC.
    let rcac_buf: &mut [u8; CERT_BUF] = crate::pairing::psram_uninit::<[u8; CERT_BUF]>().write([0; CERT_BUF]);
    let (rcac_key, rcac_len) = {
        let mut rcac_gen = RcacGenerator::new(&mut rcac_buf[..]);
        let (key, rcac) = rcac_gen.generate(crypto, fabric_id, VALID_FOREVER)?;
        (key, rcac.len())
    };

    // The bridge's operational key and its NOC, signed by the root.
    let op_key = crypto.generate_secret_key()?;
    let mut csr_buf = [0u8; rs_matter::crypto::CSR_MAX_LEN];
    let csr = op_key.csr(&mut csr_buf)?;
    let mut op_canon = CanonPkcSecretKey::new();
    op_key.write_canon(&mut op_canon)?;
    let noc_buf: &mut [u8; CERT_BUF] = crate::pairing::psram_uninit::<[u8; CERT_BUF]>().write([0; CERT_BUF]);
    let rcac_bytes = &rcac_buf[..rcac_len];
    let mut noc_gen = NocGenerator::create(rcac_key.reference(), rcac_bytes, &[], &mut noc_buf[..])?;
    let noc = noc_gen.generate(crypto, csr, BRIDGE_NODE_ID, &[], VALID_FOREVER)?;

    // A random IPK epoch key.
    let mut epoch = CanonAeadKey::new();
    crypto.rand()?.fill_bytes(epoch.access_mut());

    let (fab_idx, compressed_fabric_id) = matter.with_state(|s| {
        let f = s.fabrics.add(
            crypto,
            op_canon.reference(),
            rcac_bytes,
            noc,
            &[],
            Some(epoch.reference()),
            ADMIN_VENDOR_ID,
            BRIDGE_NODE_ID,
        )?;
        Ok::<_, MatterError>((f.fab_idx(), f.compressed_fabric_id()))
    })?;
    op_canon.zeroize();
    epoch.zeroize();

    // Persist rs-matter's fabric, then our record.
    let persisted = matter.with_state(|s| {
        let mut p = FabricPersist::strict(matter.kv(&mut *kv));
        let fabric = s.fabrics.get(fab_idx).ok_or(ErrorCode::NotFound)?;
        p.store(fabric)?;
        p.store_next_fab_idx(s.fabrics.next_fab_idx())?;
        p.run()
    });
    let c = Controller {
        fab_idx,
        fabric_id,
        compressed_fabric_id,
        node_id: BRIDGE_NODE_ID,
        rcac_key,
        next_node_id: FIRST_DEVICE_NODE_ID,
    };
    persisted.and_then(|()| c.save(kv)).inspect_err(|e| {
        error!("fabric: created but NOT persisted: {}", defmt::Debug2Format(e));
    })?;
    info!(
        "fabric: created in {} ms: fabric 0x{:016X} (compressed 0x{:016X}), bridge node 0x{:016X}, index {}, \
         RCAC {} B and NOC in Matter TLV, random IPK; saved to bridge_kv",
        started.elapsed().as_millis(),
        fabric_id,
        compressed_fabric_id,
        BRIDGE_NODE_ID,
        fab_idx.get(),
        rcac_len
    );
    Ok(c)
}

/// The commissioned device, as kept in `bridge_kv` (public data).
#[derive(Clone, Copy, defmt::Format)]
pub struct Device {
    pub node_id: u64,
    /// Our fabric's index in the device's fabric table (AddNOC's answer).
    pub fabric_index_on_device: u8,
    pub vendor_id: u16,
    pub product_id: u16,
    /// Its last known operational address and port on our Thread network.
    pub address: [u8; 16],
    pub port: u16,
}

const DEVICE_LEN: usize = 1 + 8 + 1 + 2 + 2 + 16 + 2;

impl Device {
    pub fn load(kv: &BridgeKv) -> Option<Device> {
        let r = kv.get(keys::DEVICE)?;
        if r.len() != DEVICE_LEN || r[0] != 1 {
            return None;
        }
        Some(Device {
            node_id: u64::from_le_bytes(r[1..9].try_into().ok()?),
            fabric_index_on_device: r[9],
            vendor_id: u16::from_le_bytes([r[10], r[11]]),
            product_id: u16::from_le_bytes([r[12], r[13]]),
            address: r[14..30].try_into().ok()?,
            port: u16::from_le_bytes([r[30], r[31]]),
        })
    }

    pub fn save(&self, kv: &mut BridgeKv) -> Result<(), MatterError> {
        let mut r = [0u8; DEVICE_LEN];
        r[0] = 1;
        r[1..9].copy_from_slice(&self.node_id.to_le_bytes());
        r[9] = self.fabric_index_on_device;
        r[10..12].copy_from_slice(&self.vendor_id.to_le_bytes());
        r[12..14].copy_from_slice(&self.product_id.to_le_bytes());
        r[14..30].copy_from_slice(&self.address);
        r[30..32].copy_from_slice(&self.port.to_le_bytes());
        kv.set(keys::DEVICE, &r)
    }
}
