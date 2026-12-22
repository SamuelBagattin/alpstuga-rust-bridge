//! OpenThread's settings, served from RAM and saved to the `bridge_ot` partition.
//!
//! OpenThread calls its settings API synchronously, from inside its run loop. It is
//! served by the `openthread` crate's `RamSettings` (a list of records in a RAM
//! buffer), which signals every change. The [`save`] task then waits for the changes
//! to settle and writes the whole list as one blob with `core::blob` (power-loss
//! safe, rotating over the partition's 16 sectors).
//!
//! At boot, [`load`] reads the newest blob back and replays its records into the RAM
//! settings *before* OpenThread starts, so OpenThread restores its active dataset,
//! frame counters and role from them (`Instance::AfterInit` → `Mle::Restore`).
//!
//! The blob holds secrets (the network key inside the active dataset): it is never
//! logged. Logs name the keys only.

use alpstuga_bridge_core::blob::BlobStore;
use alpstuga_bridge_core::settings;
use defmt::{error, info, warn};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::{Duration, Instant, Timer};
use esp_bootloader_esp_idf::partitions::{self, FlashRegion, PARTITION_TABLE_MAX_LEN};
use esp_hal::flash::{Config as FlashConfig, Flash};
use openthread::{RamSettings, RamSettingsChange, SharedRamSettings};
use static_cell::StaticCell;

/// Label of the partition (see `partitions.csv`).
pub const PARTITION: &str = "bridge_ot";

/// RAM buffer for the settings: OpenThread's whole state is a few hundred bytes (active
/// dataset ≤ 254 B, network info 38 B, SRP server port 2 B…).
const RAM_LEN: usize = 2048;

/// Quiet time before a burst of changes is saved: a formation or a role change writes
/// several keys in a row, which then cost one sector erase instead of several.
const SETTLE: Duration = Duration::from_millis(300);

/// The RAM settings type handed to OpenThread.
pub type Shared = SharedRamSettings<'static, CriticalSectionRawMutex, fn(RamSettingsChange) -> bool>;

type Store = BlobStore<FlashRegion<'static, 'static>>;

fn signal_every_change(_: RamSettingsChange) -> bool {
    true
}

/// What [`load`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, defmt::Format)]
pub enum Loaded {
    /// The partition is unusable: OpenThread runs on RAM settings only.
    NoPartition,
    /// No valid blob (first boot, or the partition was never written).
    Empty,
    /// This many records were restored.
    Records(usize),
}

/// Opens the partition, reads the newest blob and fills the RAM settings with it.
///
/// Returns the shared settings (for OpenThread and for [`save`]), the blob store (for
/// [`save`]), and what was found.
pub fn load(flash: esp_hal::peripherals::FLASH<'static>) -> (&'static Shared, Option<Store>, Loaded) {
    static RAM: StaticCell<[u8; RAM_LEN]> = StaticCell::new();
    static SHARED: StaticCell<Shared> = StaticCell::new();
    let mut ram = RamSettings::new_with_signal_change(
        RAM.init([0; RAM_LEN]),
        signal_every_change as fn(RamSettingsChange) -> bool,
    );

    let (store, loaded) = match open_store(flash) {
        None => (None, Loaded::NoPartition),
        Some(mut store) => {
            static BLOB: StaticCell<[u8; 4096]> = StaticCell::new();
            let blob = BLOB.init([0; 4096]);
            let started = Instant::now();
            let loaded = match store.load(blob) {
                Err(e) => {
                    error!("settings: reading {} failed: {}", PARTITION, defmt::Debug2Format(&e));
                    Loaded::Empty
                }
                Ok(None) => {
                    info!("settings: {} holds no saved settings (first boot)", PARTITION);
                    Loaded::Empty
                }
                Ok(Some(len)) => match settings::validate(&blob[..len]) {
                    Err(e) => {
                        error!("settings: saved blob is malformed ({}); starting empty", e);
                        Loaded::Empty
                    }
                    Ok(n) => {
                        let mut restored = 0;
                        for (key, value) in settings::decode(&blob[..len]) {
                            match ram.add(key, value) {
                                Ok(()) => restored += 1,
                                Err(_) => warn!("settings: no room to restore key {} ({})", key, settings::key_name(key)),
                            }
                        }
                        let head = store.head();
                        info!(
                            "settings: restored {}/{} record(s), {} B, from {} sector {} (save #{}) in {} ms",
                            restored,
                            n,
                            len,
                            PARTITION,
                            head.map(|h| h.sector).unwrap_or(0),
                            head.map(|h| h.seq).unwrap_or(0),
                            started.elapsed().as_millis()
                        );
                        for (key, value) in settings::decode(&blob[..len]) {
                            info!("settings:   key 0x{:04x} {} ({} B)", key, settings::key_name(key), value.len());
                        }
                        Loaded::Records(restored)
                    }
                },
            };
            // The blob holds the network key: do not leave a copy behind.
            zeroize(blob);
            (Some(store), loaded)
        }
    };
    // Replaying records signalled changes; they are already on flash.
    ram.changed_signal().reset();
    (SHARED.init(SharedRamSettings::new(ram)), store, loaded)
}

fn open_store(flash: esp_hal::peripherals::FLASH<'static>) -> Option<Store> {
    static FLASH: StaticCell<Flash<'static, esp_hal::Blocking>> = StaticCell::new();
    static TABLE: StaticCell<[u8; PARTITION_TABLE_MAX_LEN]> = StaticCell::new();
    let flash = match Flash::new(flash, FlashConfig::default()) {
        Ok(f) => FLASH.init(f),
        Err(e) => {
            error!("settings: flash driver: {}", defmt::Debug2Format(&e));
            return None;
        }
    };
    let table = match partitions::read_partition_table(flash, TABLE.init([0; PARTITION_TABLE_MAX_LEN])) {
        Ok(t) => t,
        Err(e) => {
            error!("settings: partition table: {}", defmt::Debug2Format(&e));
            return None;
        }
    };
    let Some(entry) = table.iter().find(|p| p.label_as_str() == PARTITION) else {
        error!("settings: no `{}` partition; settings will not survive a reboot", PARTITION);
        return None;
    };
    info!(
        "settings: partition {} at 0x{:06x}, {} KiB",
        PARTITION,
        entry.offset(),
        entry.len() / 1024
    );
    let region = match entry.as_flash_region(flash) {
        Ok(r) => r,
        Err(e) => {
            error!("settings: {}: {}", PARTITION, defmt::Debug2Format(&e));
            return None;
        }
    };
    match BlobStore::new(region) {
        Ok(s) => Some(s),
        Err(e) => {
            error!("settings: {} geometry: {}", PARTITION, defmt::Debug2Format(&e));
            None
        }
    }
}

/// Saves the settings whenever they change. Runs forever.
#[embassy_executor::task]
pub async fn save(shared: &'static Shared, mut store: Store) -> ! {
    static SCRATCH: StaticCell<[u8; RAM_LEN]> = StaticCell::new();
    static LAST: StaticCell<[u8; RAM_LEN]> = StaticCell::new();
    let scratch = SCRATCH.init([0; RAM_LEN]);
    let last = LAST.init([0; RAM_LEN]);
    // What is on flash now, so an unchanged list is not written again.
    let mut last_len = shared.with(|s| settings::encode(&mut last[..], s.iter()).unwrap_or(0));
    loop {
        core::future::poll_fn(|cx| shared.poll_changed(cx)).await;
        // Let a burst of changes finish (each one re-arms the signal).
        loop {
            Timer::after(SETTLE).await;
            let again = core::future::poll_fn(|cx| core::task::Poll::Ready(shared.poll_changed(cx).is_ready())).await;
            if !again {
                break;
            }
        }
        let encoded = shared.with(|s| {
            let keys = s.iter().count();
            settings::encode(&mut scratch[..], s.iter()).map(|n| (n, keys))
        });
        let (len, keys) = match encoded {
            Ok(v) => v,
            Err(e) => {
                error!("settings: cannot encode ({}); not saved", e);
                continue;
            }
        };
        if len == last_len && scratch[..len] == last[..len] {
            continue;
        }
        let started = Instant::now();
        match store.save(&scratch[..len]) {
            Ok(head) => {
                info!(
                    "settings: saved {} record(s), {} B to {} sector {} (save #{}) in {} ms",
                    keys,
                    len,
                    PARTITION,
                    head.sector,
                    head.seq,
                    started.elapsed().as_millis()
                );
                last[..len].copy_from_slice(&scratch[..len]);
                last_len = len;
            }
            Err(e) => error!("settings: save failed: {}", defmt::Debug2Format(&e)),
        }
        zeroize(scratch);
    }
}

/// Overwrites a buffer that held secrets, in a way the optimiser keeps.
pub fn zeroize(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid, aligned, exclusive reference.
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}
