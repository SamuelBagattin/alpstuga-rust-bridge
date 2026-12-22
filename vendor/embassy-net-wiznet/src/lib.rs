//! embassy-net driver for the WIZnet W5500 in MACRAW mode.
//!
//! Vendored from embassy-net-wiznet 0.3.0 (embassy-rs/embassy, commit 84444a19) for
//! alpstuga-bridge, trimmed to the W5500 and patched: bounded waits, RX that drains the
//! chip and resynchronises on a bad header, the MAC filter as a choice, the PHY status
//! and frame counters exposed. Every change is listed in `PATCHES.md`.
#![no_std]
#![allow(async_fn_in_trait)]
#![warn(missing_docs)]

pub mod chip;
mod device;
pub mod stats;
#[cfg(feature = "frame-trace")]
mod trace;

use embassy_futures::select::{Either3, select3};
use embassy_net_driver_channel as ch;
use embassy_net_driver_channel::driver::LinkState;
use embassy_time::{Duration, Ticker, Timer};
use embedded_hal::digital::OutputPin;
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::SpiDevice;

use crate::chip::Chip;
pub use crate::device::InitError;
use crate::device::WiznetDevice;

// If you change this update the docs of State
const MTU: usize = 1514;

/// Type alias for the embassy-net driver.
pub type Device<'d> = embassy_net_driver_channel::Device<'d, MTU>;

/// Internal state for the embassy-net integration.
///
/// The two generic arguments `N_RX` and `N_TX` set the size of the receive and
/// send packet queue. With a the ethernet MTU of _1514_ this takes up `N_RX +
/// NTX * 1514` bytes. While setting these both to 1 is the minimum this might
/// hurt performance as a packet can not be received while processing another.
///
/// # Warning
/// On devices with a small amount of ram (think ~64k) watch out with the size
/// of there parameters. They will quickly use too much RAM.
pub struct State<const N_RX: usize, const N_TX: usize> {
    ch_state: ch::State<MTU, N_RX, N_TX>,
}

impl<const N_RX: usize, const N_TX: usize> Default for State<N_RX, N_TX> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N_RX: usize, const N_TX: usize> State<N_RX, N_TX> {
    /// Create a new `State`.
    pub const fn new() -> Self {
        Self {
            ch_state: ch::State::new(),
        }
    }
}

/// Whether the W5500 filters received frames by destination MAC address.
///
/// With the filter (`MFEN`, upstream's only behaviour) the chip passes unicast frames
/// for our address and broadcast frames only (datasheet v1.1.0, p. 44): IPv6 multicast
/// (neighbour discovery, router advertisements) and mDNS never reach the stack. Without
/// it the stack sees every frame on the segment and filters them itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum MacFilter {
    /// Unicast to our MAC and broadcast only (upstream 0.3.0).
    Enabled,
    /// Every frame (needed for IPv6 multicast and mDNS).
    Disabled,
}

/// Background runner for the driver.
///
/// You must call `.run()` in a background task for the driver to operate.
pub struct Runner<'d, C: Chip, SPI: SpiDevice, INT: Wait, RST: OutputPin> {
    mac: WiznetDevice<C, SPI>,
    ch: ch::Runner<'d, MTU>,
    int: INT,
    _reset: RST,
}

/// You must call this in a background task for the driver to operate.
impl<'d, C: Chip, SPI: SpiDevice, INT: Wait, RST: OutputPin> Runner<'d, C, SPI, INT, RST> {
    /// Run the driver.
    ///
    /// alpstuga-bridge changes (PATCHES.md): after a frame is read the chip is asked
    /// again without waiting for the interrupt line, until it is empty (upstream reads
    /// one frame per interrupt and strands the rest); a pending TX frame is sent between
    /// two RX frames so a receive burst cannot starve transmission; the task yields after
    /// each frame; the PHY register read on each tick is published for the application
    /// ([`stats::phy_cfg`]).
    pub async fn run(mut self) -> ! {
        let (state_chan, mut rx_chan, mut tx_chan) = self.ch.split();
        let mut tick = Ticker::every(Duration::from_millis(500));
        // The chip may still hold frames: read again without waiting for INT.
        let mut rx_pending = true;
        loop {
            match select3(
                async {
                    if !rx_pending {
                        self.int.wait_for_low().await.ok();
                    }
                    rx_chan.rx_buf().await
                },
                tx_chan.tx_buf(),
                tick.next(),
            )
            .await
            {
                Either3::First(p) => {
                    let woken_by_int = !rx_pending;
                    rx_pending = match self.mac.read_frame(p).await {
                        Ok(Some(0)) => true,
                        Ok(Some(n)) => {
                            rx_chan.rx_done(n);
                            true
                        }
                        Ok(None) => false,
                        Err(_) => {
                            stats::count_rx_error();
                            false
                        }
                    };
                    if !rx_pending && woken_by_int {
                        // INT asserted and nothing to read: if the line is stuck low the
                        // next wait returns at once, so pause instead of spinning
                        // (upstream #7299 yields; a short sleep also frees the CPU).
                        Timer::after(Duration::from_millis(1)).await;
                    }
                    if rx_pending {
                        // Interleave: one queued TX frame between two RX frames.
                        if let Some(p) = tx_chan.try_tx_buf() {
                            self.mac.write_frame(p).await.ok();
                            tx_chan.tx_done();
                        }
                        embassy_futures::yield_now().await;
                    }
                }
                Either3::Second(p) => {
                    self.mac.write_frame(p).await.ok();
                    tx_chan.tx_done();
                }
                Either3::Third(()) => {
                    let link_up = match self.mac.phy_cfg().await {
                        Some(reg) => {
                            stats::set_phy_cfg(reg);
                            reg & 1 == 1
                        }
                        None => false,
                    };
                    if link_up {
                        state_chan.set_link_state(LinkState::Up);
                    } else {
                        state_chan.set_link_state(LinkState::Down);
                    }
                    // Safety net: look at the RX buffer at least twice a second.
                    rx_pending = true;
                }
            }
        }
    }
}

/// Create a Wiznet ethernet chip driver for [`embassy-net`](https://crates.io/crates/embassy-net).
///
/// This returns two structs:
/// - a `Device` that you must pass to the `embassy-net` stack.
/// - a `Runner`. You must call `.run()` on it in a background task.
pub async fn new<'a, const N_RX: usize, const N_TX: usize, C: Chip, SPI: SpiDevice, INT: Wait, RST: OutputPin>(
    mac_addr: [u8; 6],
    filter: MacFilter,
    state: &'a mut State<N_RX, N_TX>,
    spi_dev: SPI,
    int: INT,
    mut reset: RST,
) -> Result<(Device<'a>, Runner<'a, C, SPI, INT, RST>), InitError<SPI::Error>> {
    // Reset the chip.
    reset.set_low().ok();
    // Ensure the reset is registered.
    Timer::after_millis(1).await;
    reset.set_high().ok();

    // Wait for PLL lock. Some chips are slower than others.
    // Slowest is w5100s which is 100ms, so let's just wait that.
    Timer::after_millis(100).await;

    let mac = WiznetDevice::new(spi_dev, mac_addr, filter).await?;

    let (runner, device) = ch::new(&mut state.ch_state, ch::driver::HardwareAddress::Ethernet(mac_addr));

    Ok((
        device,
        Runner {
            ch: runner,
            mac,
            int,
            _reset: reset,
        },
    ))
}
