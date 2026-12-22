//! The `bridge_kv` partition: rs-matter's key/value store, and the bridge's own records
//! (stage R4).
//!
//! The whole map ([`alpstuga_bridge_core::kv::KvMap`], a few KiB) lives in PSRAM and is
//! saved as one power-loss-safe blob ([`alpstuga_bridge_core::blob`], rotating over the
//! partition's 16 sectors) after every change. It holds the bridge's fabric: the root CA
//! private key, the bridge's operational key, its certificates and the IPK epoch key.
//!
//! **Known limitation:** like the C firmware's NVS, `bridge_kv` is not encrypted. Anyone
//! who reads the flash of the board gets the fabric's keys (and, from `bridge_ot`, the
//! Thread network key). Flash encryption is not enabled on this board.
//!
//! The partition gets its own flash driver: `persist.rs` owns the first one for
//! `bridge_ot`. Both are blocking and only used from tasks of the thread-mode executor,
//! which never preempt each other, so their operations never overlap.

use alpstuga_bridge_core::blob::BlobStore;
use alpstuga_bridge_core::kv::KvMap;
use defmt::{error, info, warn};
use embassy_time::Instant;
use esp_bootloader_esp_idf::partitions::{self, FlashRegion, PARTITION_TABLE_MAX_LEN};
use esp_hal::flash::{Config as FlashConfig, Flash};
use rs_matter::error::{Error as MatterError, ErrorCode};
use rs_matter::persist::KvBlobStore;
use static_cell::StaticCell;

use crate::persist::zeroize;

/// Label of the partition (see `partitions.csv`).
pub const PARTITION: &str = "bridge_kv";
/// Size of the map: one sector minus the record header.
const MAP_LEN: usize = 4096 - alpstuga_bridge_core::blob::HEADER_LEN;

/// The bridge's own keys, in rs-matter's vendor range (`0x1000..`).
pub mod keys {
    /// The controller: fabric index, root CA private key, node IDs (secret).
    pub const CONTROLLER: u16 = 0x1000;
    /// The commissioned device: node ID, address, VID/PID (public).
    pub const DEVICE: u16 = 0x1001;
}

type Store = BlobStore<FlashRegion<'static, 'static>>;

pub struct BridgeKv {
    map: KvMap<'static>,
    store: Option<Store>,
}

impl BridgeKv {
    /// Opens the partition and loads the map (empty if the partition holds nothing).
    pub fn open() -> &'static mut BridgeKv {
        static KV: StaticCell<BridgeKv> = StaticCell::new();
        let buf: &'static mut [u8; MAP_LEN] = crate::pairing::psram_uninit::<[u8; MAP_LEN]>().write([0; MAP_LEN]);
        let started = Instant::now();
        let mut store = open_store();
        let map = match store.as_mut().map(|s| s.load(&mut buf[..])) {
            Some(Ok(Some(len))) => match KvMap::from_loaded(buf, len) {
                Ok(m) => {
                    info!(
                        "kv: {} loaded: {} key(s), {} B, in {} ms",
                        PARTITION,
                        m.count(),
                        len,
                        started.elapsed().as_millis()
                    );
                    m
                }
                Err(e) => {
                    error!("kv: {} holds a corrupt map ({}); starting empty", PARTITION, e);
                    // `from_loaded` consumed the buffer; take a fresh one.
                    let buf = crate::pairing::psram_uninit::<[u8; MAP_LEN]>().write([0; MAP_LEN]);
                    KvMap::new(buf)
                }
            },
            Some(Ok(None)) => {
                info!("kv: {} is empty (first boot of stage R4)", PARTITION);
                KvMap::new(buf)
            }
            Some(Err(e)) => {
                error!("kv: {} read failed: {}; starting empty", PARTITION, defmt::Debug2Format(&e));
                KvMap::new(buf)
            }
            None => KvMap::new(buf),
        };
        KV.init(BridgeKv { map, store })
    }

    /// The value of one of the bridge's own keys.
    pub fn get(&self, key: u16) -> Option<&[u8]> {
        self.map.get(key)
    }

    /// Sets one of the bridge's own keys and saves the map.
    pub fn set(&mut self, key: u16, value: &[u8]) -> Result<(), MatterError> {
        self.map.set(key, value).map_err(|_| ErrorCode::NoSpace)?;
        self.save()
    }

    /// Removes a key and saves the map.
    pub fn remove_key(&mut self, key: u16) -> Result<(), MatterError> {
        if self.map.remove(key) { self.save() } else { Ok(()) }
    }

    fn save(&mut self) -> Result<(), MatterError> {
        let Some(store) = self.store.as_mut() else {
            warn!("kv: no {} partition; change kept in RAM only", PARTITION);
            return Ok(());
        };
        let started = Instant::now();
        match store.save(self.map.as_bytes()) {
            Ok(head) => {
                info!(
                    "kv: saved {} key(s), {} B to {} sector {} (save #{}) in {} ms",
                    self.map.count(),
                    head.len,
                    PARTITION,
                    head.sector,
                    head.seq,
                    started.elapsed().as_millis()
                );
                Ok(())
            }
            Err(e) => {
                error!("kv: save failed: {}", defmt::Debug2Format(&e));
                Err(ErrorCode::StdIoError.into())
            }
        }
    }
}

impl KvBlobStore for &mut BridgeKv {
    fn load<'a>(&mut self, key: u16, buf: &'a mut [u8]) -> Result<Option<&'a [u8]>, MatterError> {
        match self.map.get(key) {
            Some(v) => {
                let dst = buf.get_mut(..v.len()).ok_or(ErrorCode::NoSpace)?;
                dst.copy_from_slice(v);
                Ok(Some(dst))
            }
            None => Ok(None),
        }
    }

    fn store(&mut self, key: u16, data: &[u8], buf: &mut [u8]) -> Result<(), MatterError> {
        let r = self.set(key, data);
        zeroize(buf);
        r
    }

    fn remove(&mut self, key: u16, _buf: &mut [u8]) -> Result<(), MatterError> {
        self.remove_key(key)
    }
}

fn open_store() -> Option<Store> {
    static FLASH: StaticCell<Flash<'static, esp_hal::Blocking>> = StaticCell::new();
    static TABLE: StaticCell<[u8; PARTITION_TABLE_MAX_LEN]> = StaticCell::new();
    // SAFETY: a second handle on the flash controller; see the module documentation for
    // why its operations never overlap with `persist.rs`'s.
    let peripheral = unsafe { esp_hal::peripherals::FLASH::steal() };
    let flash = match Flash::new(peripheral, FlashConfig::default()) {
        Ok(f) => FLASH.init(f),
        Err(e) => {
            error!("kv: flash driver: {}", defmt::Debug2Format(&e));
            return None;
        }
    };
    let table = match partitions::read_partition_table(flash, TABLE.init([0; PARTITION_TABLE_MAX_LEN])) {
        Ok(t) => t,
        Err(e) => {
            error!("kv: partition table: {}", defmt::Debug2Format(&e));
            return None;
        }
    };
    let Some(entry) = table.iter().find(|p| p.label_as_str() == PARTITION) else {
        error!("kv: no `{}` partition; the fabric will not survive a reboot", PARTITION);
        return None;
    };
    info!("kv: partition {} at 0x{:06x}, {} KiB", PARTITION, entry.offset(), entry.len() / 1024);
    let region = match entry.as_flash_region(flash) {
        Ok(r) => r,
        Err(e) => {
            error!("kv: {}: {}", PARTITION, defmt::Debug2Format(&e));
            return None;
        }
    };
    match BlobStore::new(region) {
        Ok(s) => Some(s),
        Err(e) => {
            error!("kv: {} geometry: {}", PARTITION, defmt::Debug2Format(&e));
            None
        }
    }
}
