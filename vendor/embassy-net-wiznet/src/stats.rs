//! Driver counters and the last PHY status, readable from any task.
//!
//! alpstuga-bridge addition (PATCHES.md). These are process-wide statics: the firmware
//! drives a single W5500. Relaxed atomics are enough, each value is independent.

use core::sync::atomic::{AtomicU16, AtomicU32, Ordering};

static RX_FRAMES: AtomicU32 = AtomicU32::new(0);
static TX_FRAMES: AtomicU32 = AtomicU32::new(0);
static RX_ERRORS: AtomicU32 = AtomicU32::new(0);
static TX_DROPPED: AtomicU32 = AtomicU32::new(0);
static COMMAND_TIMEOUTS: AtomicU32 = AtomicU32::new(0);
static RX_BROADCAST: AtomicU32 = AtomicU32::new(0);
static RX_MCAST_V4: AtomicU32 = AtomicU32::new(0);
static RX_MCAST_V6: AtomicU32 = AtomicU32::new(0);
static RX_MCAST_OTHER: AtomicU32 = AtomicU32::new(0);
/// Bit 8 set once a sample exists; bits 7..0 are the register.
static PHY_CFG: AtomicU16 = AtomicU16::new(0);

/// A snapshot of the counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Stats {
    /// Frames handed to the stack.
    pub rx_frames: u32,
    /// Frames sent to the chip.
    pub tx_frames: u32,
    /// RX resynchronisations and bus errors.
    pub rx_errors: u32,
    /// TX frames dropped (no room in the chip in time, or oversized).
    pub tx_dropped: u32,
    /// Socket commands not accepted, or SEND_OK not seen, within the timeout.
    pub command_timeouts: u32,
    /// Received frames sent to `ff:ff:ff:ff:ff:ff`.
    pub rx_broadcast: u32,
    /// Received frames sent to an IPv4 multicast MAC (`01:00:5e:…`: mDNS, IGMP…).
    pub rx_mcast_v4: u32,
    /// Received frames sent to an IPv6 multicast MAC (`33:33:…`: NDP, RA, MLD, mDNS).
    pub rx_mcast_v6: u32,
    /// Received frames sent to any other group address.
    pub rx_mcast_other: u32,
}

/// Current counters.
pub fn get() -> Stats {
    Stats {
        rx_frames: RX_FRAMES.load(Ordering::Relaxed),
        tx_frames: TX_FRAMES.load(Ordering::Relaxed),
        rx_errors: RX_ERRORS.load(Ordering::Relaxed),
        tx_dropped: TX_DROPPED.load(Ordering::Relaxed),
        command_timeouts: COMMAND_TIMEOUTS.load(Ordering::Relaxed),
        rx_broadcast: RX_BROADCAST.load(Ordering::Relaxed),
        rx_mcast_v4: RX_MCAST_V4.load(Ordering::Relaxed),
        rx_mcast_v6: RX_MCAST_V6.load(Ordering::Relaxed),
        rx_mcast_other: RX_MCAST_OTHER.load(Ordering::Relaxed),
    }
}

/// The last PHY configuration register read by the runner (twice a second), `None`
/// before the first read. On the W5500: bit 0 link, bit 1 100 Mbit/s, bit 2 full duplex.
pub fn phy_cfg() -> Option<u8> {
    let v = PHY_CFG.load(Ordering::Relaxed);
    (v & 0x100 != 0).then_some(v as u8)
}

pub(crate) fn set_phy_cfg(reg: u8) {
    PHY_CFG.store(0x100 | reg as u16, Ordering::Relaxed);
}
/// Counts a received frame, and its destination class when it is a group address
/// (what the MAC filter lets through is visible here).
pub(crate) fn count_rx_frame(frame: &[u8]) {
    RX_FRAMES.fetch_add(1, Ordering::Relaxed);
    let Some(dst) = frame.get(..6) else { return };
    let class = if dst == [0xff; 6] {
        &RX_BROADCAST
    } else if dst[0] & 1 == 0 {
        return; // unicast
    } else if dst[..3] == [0x01, 0x00, 0x5e] {
        &RX_MCAST_V4
    } else if dst[..2] == [0x33, 0x33] {
        &RX_MCAST_V6
    } else {
        &RX_MCAST_OTHER
    };
    class.fetch_add(1, Ordering::Relaxed);
}
pub(crate) fn count_tx_frame() {
    TX_FRAMES.fetch_add(1, Ordering::Relaxed);
}
pub(crate) fn count_rx_error() {
    RX_ERRORS.fetch_add(1, Ordering::Relaxed);
}
pub(crate) fn count_command_timeout() {
    COMMAND_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
}
pub(crate) fn count_tx_dropped() {
    TX_DROPPED.fetch_add(1, Ordering::Relaxed);
}
