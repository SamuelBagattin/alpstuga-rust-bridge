//! `alpstuga-bridge` firmware — stage R3: BLE central, BTP and PASE with a Matter device.
//!
//! What the firmware proves on the ESP Thread Border Router board so far:
//! - R0: the Rust toolchain, the bootloader and the project partition table boot the
//!   S3; Embassy runs (a heartbeat task); the 2 MB quad PSRAM is mapped, tested and
//!   used by the heap; the S3 holds the ESP32-H2 in reset, releases it and reads its
//!   OpenThread RCP version over Spinel — without writing anything to the H2;
//! - R1: the W5500 on the Sub-Ethernet board carries an embassy-net stack with DHCPv4
//!   and IPv6 (link-local, SLAAC), link changes are supervised, and an HTTP server
//!   answers `GET /health` with a JSON status (`net.rs`, `http.rs`);
//! - R2: OpenThread runs on the S3 with the H2 as RCP over Spinel/UART, forms the
//!   bridge's own network on channel 25 at first boot, keeps it across reboots (settings
//!   in the `bridge_ot` partition), becomes leader and runs the SRP server
//!   (`thread.rs`, `persist.rs`, `uart.rs`, `h2.rs`);
//! - R3: a BLE central (esp-radio + trouble) finds a commissionable Matter device by
//!   the discriminator of its setup code, opens a BTP session, establishes PASE and
//!   reads one attribute (rs-matter), started from a console command that never echoes
//!   the code (`ble.rs`, `pairing.rs`, `console.rs`);
//! - R4: commissioning into the bridge's own fabric: device attestation verified against
//!   the production PAA store, NOC from the bridge's root CA, our Thread dataset, then
//!   CASE over Thread through OpenThread's UDP and our SRP server; the fabric and the
//!   device survive reboots in `bridge_kv`; wall-clock time from SNTP (`commission.rs`,
//!   `fabric.rs`, `kv.rs`, `mesh.rs`, `time.rs`).
#![no_std]
#![no_main]
#![deny(
    clippy::mem_forget,
    reason = "mem::forget is generally not safe to do with esp_hal types, especially those \
    holding buffers for the duration of a data transfer."
)]
#![deny(clippy::large_stack_frames)]

extern crate alloc;

mod ble;
mod advertise;
mod commission;
mod console;
mod fabric;
mod h2;
mod http;
mod kv;
mod memory;
mod measure;
mod mesh;
mod net;
mod pairing;
mod persist;
mod subscribe;
mod thread;
mod time;
mod uart;

use defmt::info;
use embassy_executor::Spawner;
use embassy_time::{Duration, Instant, Timer};
use esp_backtrace as _;
use esp_hal::clock::CpuClock;
use esp_hal::interrupt::Priority;
use esp_rtos::embassy::InterruptExecutor;
use static_cell::StaticCell;
use esp_hal::system::Cpu;
use esp_hal::timer::timg::TimerGroup;
use esp_println as _;

// Timestamp of every log line, in milliseconds since boot (the hardware system timer,
// valid before the Embassy time driver starts).
defmt::timestamp!("{=u64:ms}", esp_hal::time::Instant::now().duration_since_epoch().as_millis());

// Application descriptor read by the ESP-IDF second-stage bootloader.
esp_bootloader_esp_idf::esp_app_desc!();

/// Development stage, shown in the banner and in `/health`.
pub const STAGE: &str = "R6";

/// Heartbeat period.
const HEARTBEAT: Duration = Duration::from_secs(5);

#[allow(clippy::large_stack_frames, reason = "main owns the peripherals and a few buffers")]
#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    memory::paint_stack();

    info!("============================================================");
    info!(
        "alpstuga-bridge {} (git {}) — stage {}",
        env!("CARGO_PKG_VERSION"),
        env!("GIT_REVISION"),
        STAGE
    );
    info!(
        "chip ESP32-S3 rev {}, base MAC {}, reset reason {}",
        defmt::Debug2Format(&esp_hal::efuse::chip_revision()),
        defmt::Debug2Format(&esp_hal::efuse::base_mac_address()),
        defmt::Debug2Format(&esp_hal::rtc_cntl::reset_reason(Cpu::ProCpu))
    );
    info!("============================================================");

    // Internal RAM first (statics with atomics and DMA buffers must stay internal),
    // then the PSRAM. The allocator serves internal memory first.
    // 64 KiB of the RAM the second-stage bootloader used and gave back (`dram2`).
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);
    memory::init_psram(peripherals.PSRAM);

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timg0.timer0);
    info!("embassy: executor and time driver running");

    memory::psram_self_test();

    spawner.spawn(heartbeat().unwrap());

    // The network comes up in its own task: a missing cable, a silent DHCP server or a
    // W5500 that does not answer never holds up the rest of the firmware.
    // The true RNG: the RNG peripheral with the ADC as entropy source. The source stays
    // alive for good: OpenThread draws its network key, PSKc and identifiers from it.
    static TRNG_SOURCE: StaticCell<esp_hal::rng::TrngSource<'static>> = StaticCell::new();
    TRNG_SOURCE.init(esp_hal::rng::TrngSource::new(peripherals.RNG, peripherals.ADC1));
    let trng = esp_hal::rng::Trng::try_new().expect("the TRNG source is alive");
    // Seed of the IP stack (TCP initial sequence numbers, DHCP transaction ids, local
    // ports).
    let seed = (u64::from(trng.random()) << 32) | u64::from(trng.random());
    let eth = net::EthPins {
        spi: peripherals.SPI2,
        dma: peripherals.DMA_CH0,
        sclk: peripherals.GPIO21,
        mosi: peripherals.GPIO45,
        miso: peripherals.GPIO38,
        cs: peripherals.GPIO41,
        int: peripherals.GPIO39,
        rst: peripherals.GPIO40,
    };
    spawner.spawn(network(spawner, eth, seed).unwrap());

    // A high-priority interrupt executor for the one task that must never wait: draining
    // the H2's UART (its FIFO holds 2.8 ms of data, see uart.rs).
    static HI_EXECUTOR: StaticCell<InterruptExecutor<2>> = StaticCell::new();
    let hi = HI_EXECUTOR
        .init(InterruptExecutor::new(peripherals.FROM_CPU_INTR2))
        .start(Priority::Priority2);

    // The console (commands from tools/console.py) and BLE (stage R3).
    spawner.spawn(console::run(peripherals.USB_DEVICE, peripherals.GPIO20, peripherals.GPIO19).unwrap());
    if let Some((stack, runner)) = ble::start(peripherals.BT) {
        spawner.spawn(ble_runner(runner).unwrap());
        spawner.spawn(pairing::run(stack).unwrap());
    }

    let pins = thread::Pins {
        uart: peripherals.UART1,
        rx: peripherals.GPIO17,   // S3 RX  <- H2 TX (H2 GPIO24)
        tx: peripherals.GPIO18,   // S3 TX  -> H2 RX (H2 GPIO23)
        reset: peripherals.GPIO7, // H2 RESET (CHIP_PU)
        boot: peripherals.GPIO8,  // H2 BOOT strap (H2 GPIO9)
    };
    let base_mac = esp_hal::efuse::base_mac_address().as_bytes().try_into().unwrap_or([0; 6]);
    thread::run(spawner, hi, pins, peripherals.FLASH, trng, base_mac).await
}

/// Called by esp-backtrace once the panic message and backtrace are printed: reboot
/// after 2 s instead of halting for good, so a bridge left alone comes back by itself.
/// The pause leaves the host time to read the backtrace and slows a boot loop down.
#[unsafe(no_mangle)]
extern "Rust" fn custom_halt() -> ! {
    esp_hal::delay::Delay::new().delay_millis(2000);
    esp_hal::system::software_reset()
}

#[embassy_executor::task]
async fn network(spawner: Spawner, eth: net::EthPins, seed: u64) {
    let stack = net::start(spawner, eth, seed).await;
    spawner.spawn(time::run(stack).unwrap());
    http::start(spawner, stack);
}

#[embassy_executor::task]
async fn ble_runner(mut runner: trouble_host::prelude::Runner<'static, ble::Controller, trouble_host::prelude::DefaultPacketPool>) {
    if let Err(e) = runner.run_with_handler(&ble::SCAN).await {
        defmt::error!("ble: host runner stopped: {}", defmt::Debug2Format(&e));
    }
}

#[embassy_executor::task]
async fn heartbeat() {
    let mut beat: u32 = 0;
    loop {
        beat = beat.wrapping_add(1);
        let (internal, psram) = memory::free_bytes();
        info!(
            "heartbeat #{}: uptime {} s, heap free: internal {} B, PSRAM {} B; stack never used {} of {} B",
            beat,
            Instant::now().as_secs(),
            internal,
            psram,
            memory::stack_never_used(),
            memory::stack_size()
        );
        Timer::after(HEARTBEAT).await;
    }
}
