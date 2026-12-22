//! Wired Ethernet: the W5500's PHY status, the link state machine, the MAC address.
//!
//! The W5500 reports its PHY in the `PHYCFGR` register (common block, address
//! `0x002E`, datasheet v1.1.0 p. 39): bit 0 `LNK` (1 = link up), bit 1 `SPD`
//! (1 = 100 Mbit/s, 0 = 10 Mbit/s), bit 2 `DPX` (1 = full duplex). `SPD` and `DPX` only
//! mean something while the link is up. The firmware samples this register twice a
//! second and feeds each sample to a [`LinkMonitor`], which turns samples into events
//! worth logging (link up with its speed, link down, how long it was down).

/// Ethernet speed negotiated by the PHY.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Speed {
    /// 10BASE-T.
    Mbps10,
    /// 100BASE-TX.
    Mbps100,
}

impl Speed {
    /// The speed in Mbit/s.
    pub const fn mbps(self) -> u16 {
        match self {
            Speed::Mbps10 => 10,
            Speed::Mbps100 => 100,
        }
    }
}

/// Duplex mode negotiated by the PHY.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Duplex {
    /// Half duplex.
    Half,
    /// Full duplex.
    Full,
}

/// What the PHY reports while the link is up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Negotiated {
    /// Negotiated speed.
    pub speed: Speed,
    /// Negotiated duplex mode.
    pub duplex: Duplex,
}

/// One PHY sample: `None` when the link is down, the negotiated mode when it is up.
pub type PhySample = Option<Negotiated>;

/// Decodes the W5500 `PHYCFGR` register.
pub const fn decode_w5500_phycfgr(reg: u8) -> PhySample {
    if reg & 0b001 == 0 {
        return None;
    }
    Some(Negotiated {
        speed: if reg & 0b010 != 0 { Speed::Mbps100 } else { Speed::Mbps10 },
        duplex: if reg & 0b100 != 0 { Duplex::Full } else { Duplex::Half },
    })
}

/// State of the link as seen by the [`LinkMonitor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum LinkState {
    /// No sample yet (the driver has not read the PHY).
    Unknown,
    /// Link down since `since_ms`.
    Down {
        /// Time of the transition, in milliseconds since boot.
        since_ms: u64,
    },
    /// Link up since `since_ms`, in the negotiated mode.
    Up {
        /// Time of the transition, in milliseconds since boot.
        since_ms: u64,
        /// The negotiated mode.
        mode: Negotiated,
    },
}

/// A change worth reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum LinkEvent {
    /// The link came up. `down_for_ms` is how long it had been down, `None` for the
    /// first sample after boot.
    Up {
        /// The negotiated mode.
        mode: Negotiated,
        /// Time spent down before this event, if the link was seen down before.
        down_for_ms: Option<u64>,
    },
    /// The link went down. `up_for_ms` is how long it had been up, `None` if the
    /// first sample after boot already shows it down (no cable).
    Down {
        /// Time spent up before this event, if the link was seen up before.
        up_for_ms: Option<u64>,
    },
    /// The link stayed up but the PHY renegotiated a different mode.
    Renegotiated {
        /// The previous mode.
        from: Negotiated,
        /// The new mode.
        to: Negotiated,
    },
}

/// Turns PHY samples into link state and events.
///
/// It only reports changes: feeding it the same sample twice yields one event. It
/// keeps a count of transitions (up→down and down→up, not the first sample), which
/// `/health` exposes so that a flapping cable shows up without reading the logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct LinkMonitor {
    state: LinkState,
    transitions: u32,
}

impl Default for LinkMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl LinkMonitor {
    /// A monitor that has not seen any sample yet.
    pub const fn new() -> Self {
        Self { state: LinkState::Unknown, transitions: 0 }
    }

    /// Current state.
    pub const fn state(&self) -> LinkState {
        self.state
    }

    /// Number of up↔down transitions since boot.
    pub const fn transitions(&self) -> u32 {
        self.transitions
    }

    /// `true` while the link is up.
    pub const fn is_up(&self) -> bool {
        matches!(self.state, LinkState::Up { .. })
    }

    /// The negotiated mode while the link is up.
    pub const fn mode(&self) -> Option<Negotiated> {
        match self.state {
            LinkState::Up { mode, .. } => Some(mode),
            _ => None,
        }
    }

    /// Feeds one sample taken at `now_ms` (milliseconds since boot, non-decreasing).
    pub fn update(&mut self, sample: PhySample, now_ms: u64) -> Option<LinkEvent> {
        let (next, event) = match (self.state, sample) {
            (LinkState::Unknown, Some(mode)) => {
                (LinkState::Up { since_ms: now_ms, mode }, LinkEvent::Up { mode, down_for_ms: None })
            }
            (LinkState::Unknown, None) => {
                (LinkState::Down { since_ms: now_ms }, LinkEvent::Down { up_for_ms: None })
            }
            (LinkState::Down { since_ms }, Some(mode)) => {
                self.transitions = self.transitions.saturating_add(1);
                (
                    LinkState::Up { since_ms: now_ms, mode },
                    LinkEvent::Up { mode, down_for_ms: Some(now_ms.saturating_sub(since_ms)) },
                )
            }
            (LinkState::Up { since_ms, .. }, None) => {
                self.transitions = self.transitions.saturating_add(1);
                (
                    LinkState::Down { since_ms: now_ms },
                    LinkEvent::Down { up_for_ms: Some(now_ms.saturating_sub(since_ms)) },
                )
            }
            (LinkState::Up { since_ms, mode: from }, Some(to)) if from != to => {
                (LinkState::Up { since_ms, mode: to }, LinkEvent::Renegotiated { from, to })
            }
            (LinkState::Up { .. }, Some(_)) | (LinkState::Down { .. }, None) => return None,
        };
        self.state = next;
        Some(event)
    }
}

/// Offset of the Ethernet MAC from the chip's base MAC (ESP-IDF's `ESP_MAC_ETH` with
/// four universally administered addresses: Wi-Fi station = base, soft AP = +1,
/// Bluetooth = +2, Ethernet = +3).
pub const ETH_MAC_OFFSET: u8 = 3;

/// Derives an interface MAC from the factory base MAC the way ESP-IDF does
/// (`esp_read_mac`): add `offset` to the last octet only, wrapping without carry.
///
/// Using the address the eFuse reserves for Ethernet lets the DHCP server recognise
/// the board and hand back the lease the C firmware had.
pub const fn derive_mac(base: [u8; 6], offset: u8) -> [u8; 6] {
    let mut mac = base;
    mac[5] = mac[5].wrapping_add(offset);
    mac
}

/// The IPv6 link-local address formed from a MAC address with the modified EUI-64
/// interface identifier (RFC 4291 appendix A): `fe80::/64`, the MAC split in two with
/// `ff:fe` in the middle and the universal/local bit inverted.
///
/// This is the address embassy-net (smoltcp `Ipv6Cidr::from_link_prefix`) configures
/// when SLAAC is enabled; the firmware reports it in `/health`.
pub const fn link_local_eui64(mac: [u8; 6]) -> core::net::Ipv6Addr {
    core::net::Ipv6Addr::new(
        0xfe80,
        0,
        0,
        0,
        (((mac[0] ^ 0x02) as u16) << 8) | mac[1] as u16,
        ((mac[2] as u16) << 8) | 0x00ff,
        0xfe00 | mac[3] as u16,
        ((mac[4] as u16) << 8) | mac[5] as u16,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const UP_100_FULL: PhySample = Some(Negotiated { speed: Speed::Mbps100, duplex: Duplex::Full });
    const UP_10_HALF: PhySample = Some(Negotiated { speed: Speed::Mbps10, duplex: Duplex::Half });

    #[test]
    fn phycfgr_bits() {
        // Power-on value with no cable: OPMD bits set, LNK clear.
        assert_eq!(decode_w5500_phycfgr(0xB8), None);
        // Link bit clear: speed and duplex bits are ignored.
        assert_eq!(decode_w5500_phycfgr(0b0000_0110), None);
        assert_eq!(decode_w5500_phycfgr(0xBF), UP_100_FULL);
        assert_eq!(decode_w5500_phycfgr(0b0000_0001), UP_10_HALF);
        assert_eq!(
            decode_w5500_phycfgr(0b0000_0011),
            Some(Negotiated { speed: Speed::Mbps100, duplex: Duplex::Half })
        );
    }

    #[test]
    fn first_sample_reports_without_counting_a_transition() {
        let mut m = LinkMonitor::new();
        assert_eq!(m.state(), LinkState::Unknown);
        assert_eq!(
            m.update(UP_100_FULL, 500),
            Some(LinkEvent::Up { mode: UP_100_FULL.unwrap(), down_for_ms: None })
        );
        assert_eq!(m.transitions(), 0);
        assert!(m.is_up());

        let mut m = LinkMonitor::new();
        assert_eq!(m.update(None, 500), Some(LinkEvent::Down { up_for_ms: None }));
        assert_eq!(m.transitions(), 0);
        assert!(!m.is_up());
        assert_eq!(m.mode(), None);
    }

    #[test]
    fn unplug_and_replug_reports_durations() {
        let mut m = LinkMonitor::new();
        m.update(UP_100_FULL, 1_000);
        // Repeated identical samples are silent.
        assert_eq!(m.update(UP_100_FULL, 1_500), None);
        assert_eq!(m.update(None, 61_000), Some(LinkEvent::Down { up_for_ms: Some(60_000) }));
        assert_eq!(m.update(None, 61_500), None);
        assert_eq!(
            m.update(UP_100_FULL, 92_500),
            Some(LinkEvent::Up { mode: UP_100_FULL.unwrap(), down_for_ms: Some(31_500) })
        );
        assert_eq!(m.transitions(), 2);
        assert_eq!(m.state(), LinkState::Up { since_ms: 92_500, mode: UP_100_FULL.unwrap() });
    }

    #[test]
    fn renegotiation_keeps_the_up_time_and_is_not_a_transition() {
        let mut m = LinkMonitor::new();
        m.update(UP_100_FULL, 0);
        assert_eq!(
            m.update(UP_10_HALF, 10),
            Some(LinkEvent::Renegotiated { from: UP_100_FULL.unwrap(), to: UP_10_HALF.unwrap() })
        );
        assert_eq!(m.transitions(), 0);
        assert_eq!(m.state(), LinkState::Up { since_ms: 0, mode: UP_10_HALF.unwrap() });
        assert_eq!(m.mode(), UP_10_HALF);
    }

    #[test]
    fn a_clock_going_backwards_does_not_underflow() {
        let mut m = LinkMonitor::new();
        m.update(UP_100_FULL, 1_000);
        assert_eq!(m.update(None, 900), Some(LinkEvent::Down { up_for_ms: Some(0) }));
    }

    #[test]
    fn ethernet_mac_is_base_plus_three() {
        // An example factory MAC (Espressif OUI): Ethernet gets base + 3, the address
        // ESP-IDF's C firmware uses on the W5500.
        let base = [0x7c, 0x4f, 0xad, 0x12, 0x34, 0x56];
        assert_eq!(derive_mac(base, ETH_MAC_OFFSET), [0x7c, 0x4f, 0xad, 0x12, 0x34, 0x59]);
        // ESP-IDF adds to the last octet only.
        assert_eq!(derive_mac([0, 0, 0, 0, 0x12, 0xfe], 3), [0, 0, 0, 0, 0x12, 0x01]);
    }

    #[test]
    fn link_local_from_mac() {
        let mac = [0x7c, 0x4f, 0xad, 0x12, 0x34, 0x59];
        assert_eq!(link_local_eui64(mac), "fe80::7e4f:adff:fe12:3459".parse::<core::net::Ipv6Addr>().unwrap());
        // The universal/local bit is inverted, not set.
        assert_eq!(link_local_eui64([0x02, 0, 0, 0, 0, 1]), "fe80::ff:fe00:1".parse::<core::net::Ipv6Addr>().unwrap());
    }
}
