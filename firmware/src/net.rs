//! Wired Ethernet (W5500 over SPI2), DHCPv4, IPv6 link-local + SLAAC, link supervision.
//!
//! Tasks:
//! - `eth_runner`: the W5500 driver (embassy-net-wiznet 0.3.0 with fixes, from a fork
//!   branch pinned by revision: see `docs/w5500-driver.md`);
//! - `net_runner`: the embassy-net (smoltcp) stack;
//! - `supervise`: samples the PHY twice a second, feeds `core::eth::LinkMonitor` and
//!   logs link, DHCP and IPv6 address changes.
//!
//! Nothing here waits without a bound: the W5500 is initialised with a retry loop that
//! sleeps between attempts, DHCP runs inside the stack (we only observe it), and the
//! HTTP server has timeouts on every phase (`http.rs`).

use core::cell::Cell;

use alpstuga_bridge_core::eth::{self, LinkEvent, LinkMonitor};
use alpstuga_bridge_core::health::{Ipv4Status, Ipv6Cidr};
use defmt::{error, info, warn};
use embassy_executor::Spawner;
use embassy_net::{Stack, StackResources};
use embassy_net_wiznet::MacFilter;
use embassy_net_wiznet::chip::W5500;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::{Delay, Duration, Instant, Timer};
use embedded_hal_bus::spi::ExclusiveDevice;
use esp_hal::Async;
use esp_hal::gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::spi::Mode;
use esp_hal::spi::master::{Config as SpiConfig, Spi, SpiDma};
use esp_hal::time::Rate;
use static_cell::StaticCell;

/// Whether the W5500 filters frames by destination MAC. Upstream enables it, which drops
/// IPv6 multicast; R1 checks on the board what the stack needs (docs/PLAN.md, R1).
pub const MAC_FILTER: MacFilter = MacFilter::Enabled;

/// DHCP hostname, also the name a home router shows for the lease.
const HOSTNAME: &str = "alpstuga-bridge";

/// SPI clock asked for the W5500: 36 MHz, the C firmware's value on this board.
/// esp-hal picks the closest rate not above it from its 80 MHz source, i.e. 80/3 =
/// 26.67 MHz (the next step, 40 MHz, would exceed what the C firmware proved).
const SPI_MHZ: u32 = 36;

/// Longest wait for the PHY to report a link before the IP stack starts anyway.
/// smoltcp sends its three Router Solicitations 0, 4 and 8 s after the stack starts and
/// never again; sent before the link is up they are lost, and the global IPv6 address
/// then waits for the router's next unsolicited Router Advertisement.
const LINK_WAIT: Duration = Duration::from_secs(10);

/// Most IPv6 addresses `/health` reports (link-local + SLAAC). smoltcp's own limit is
/// `SMOLTCP_IFACE_MAX_ADDR_COUNT` in `.cargo/config.toml`.
pub const MAX_V6: usize = 4;

/// Sockets: DHCPv4 + the HTTP server tasks + the Router Solicitation socket + the DNS
/// and SNTP sockets (stage R4) + headroom.
const SOCKETS: usize = 5 + crate::http::TASKS;

/// ICMPv6 Router Solicitation (RFC 4861, 4.1): type 133, code 0, checksum (smoltcp
/// fills it in), 4 reserved bytes, no option.
const ROUTER_SOLICITATION: [u8; 8] = [133, 0, 0, 0, 0, 0, 0, 0];
/// Delay between the PHY reporting a link and the first Router Solicitation.
const RS_FIRST_DELAY: Duration = Duration::from_secs(2);
/// Interval between Router Solicitations (RFC 4861 `RTR_SOLICITATION_INTERVAL`).
const RS_INTERVAL: Duration = Duration::from_secs(4);
/// Router Solicitations per link-up (RFC 4861 `MAX_RTR_SOLICITATIONS`), fewer if a
/// global address shows up first.
const RS_COUNT: u8 = 3;
/// All-routers link-local multicast address.
const ALL_ROUTERS: core::net::Ipv6Addr = core::net::Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 2);

/// Pause between two attempts to bring the W5500 up.
const INIT_RETRY: Duration = Duration::from_secs(5);

/// Period of the link and address supervision.
const SUPERVISE_PERIOD: Duration = Duration::from_millis(500);

/// SPI2 with DMA and its own buffers: implements `embedded_hal_async::spi::SpiBus`.
type SpiBus = SpiDma<'static, Async>;
type SpiDev = ExclusiveDevice<SpiBus, Output<'static>, Delay>;
type EthRunner = embassy_net_wiznet::Runner<'static, W5500, SpiDev, Input<'static>, Output<'static>>;

/// The pins and peripherals of the W5500 on the Sub-Ethernet board.
pub struct EthPins {
    /// SPI2 controller.
    pub spi: esp_hal::peripherals::SPI2<'static>,
    /// DMA channel for SPI2.
    pub dma: esp_hal::peripherals::DMA_CH0<'static>,
    /// SCLK (GPIO21).
    pub sclk: esp_hal::peripherals::GPIO21<'static>,
    /// MOSI (GPIO45).
    pub mosi: esp_hal::peripherals::GPIO45<'static>,
    /// MISO (GPIO38).
    pub miso: esp_hal::peripherals::GPIO38<'static>,
    /// Chip select (GPIO41).
    pub cs: esp_hal::peripherals::GPIO41<'static>,
    /// Interrupt, active low (GPIO39).
    pub int: esp_hal::peripherals::GPIO39<'static>,
    /// Reset, active low (GPIO40).
    pub rst: esp_hal::peripherals::GPIO40<'static>,
}

/// Link state shared with the HTTP handlers.
static LINK: Mutex<CriticalSectionRawMutex, Cell<LinkMonitor>> = Mutex::new(Cell::new(LinkMonitor::new()));

/// The current link monitor (copied out).
pub fn link() -> LinkMonitor {
    LINK.lock(|l| l.get())
}

/// Our Ethernet MAC: the address the eFuse reserves for Ethernet (base MAC + 3).
pub fn eth_mac() -> [u8; 6] {
    eth::derive_mac(esp_hal::efuse::base_mac_address().as_bytes().try_into().unwrap_or([0; 6]), eth::ETH_MAC_OFFSET)
}

/// Brings the W5500 up (retrying until it answers), starts the stack and the
/// supervisor, and returns the stack. Runs in its own task: the caller is never blocked.
pub async fn start(spawner: Spawner, pins: EthPins, seed: u64) -> Stack<'static> {
    let mac = eth_mac();

    // DMA bounce buffers, statically allocated in internal RAM: one full frame each
    // way (1514 B) plus the 3-byte W5500 header, rounded up.
    let dma_rx = esp_hal::dma_rx_buffer!(1536).unwrap();
    let dma_tx = esp_hal::dma_tx_buffer!(1536).unwrap();

    let spi = Spi::new(
        pins.spi,
        SpiConfig::default().with_frequency(Rate::from_mhz(SPI_MHZ)).with_mode(Mode::_0),
    )
    .unwrap()
    .with_sck(pins.sclk)
    .with_mosi(pins.mosi)
    .with_miso(pins.miso)
    .with_dma(pins.dma)
    .with_buffers(dma_rx, dma_tx)
    .into_async();

    let cs = Output::new(pins.cs, Level::High, OutputConfig::default());
    let int = Input::new(pins.int, InputConfig::default().with_pull(Pull::Up));
    let rst = Output::new(pins.rst, Level::High, OutputConfig::default());
    let spi_dev = ExclusiveDevice::new(spi, cs, Delay).unwrap();

    static STATE: StaticCell<embassy_net_wiznet::State<4, 4>> = StaticCell::new();
    let state = STATE.init(embassy_net_wiznet::State::new());

    info!(
        "eth: W5500 on SPI2 (asked {} MHz, esp-hal gives 80/3 = 26.67 MHz), MAC {=[u8]:02x} (eFuse base + {}), MAC filter {}",
        SPI_MHZ,
        mac,
        eth::ETH_MAC_OFFSET,
        MAC_FILTER
    );
    // `new` consumes the SPI device: retry by rebuilding is not possible, so a failure
    // here is reported and the network stays down (the rest of the firmware runs on).
    let (device, runner) = match embassy_net_wiznet::new_with_mac_filter(mac, MAC_FILTER, state, spi_dev, int, rst).await {
        Ok(v) => v,
        Err(e) => {
            error!("eth: W5500 init failed: {}; network disabled", defmt::Debug2Format(&e));
            loop {
                Timer::after(INIT_RETRY).await;
            }
        }
    };
    info!("eth: W5500 answered (VERSIONR 0x04), socket 0 open in MACRAW mode");
    spawner.spawn(eth_runner(runner).unwrap());

    let mut dhcp = embassy_net::DhcpConfig::default();
    dhcp.hostname = Some(heapless::String::try_from(HOSTNAME).unwrap());
    let mut config = embassy_net::Config::dhcpv4(dhcp);
    config.ipv6 = embassy_net::ConfigV6::Slaac;

    // Start the IP stack once the link is up (bounded wait), so that DHCP and the
    // Router Solicitations go out on a live link.
    let t0 = Instant::now();
    while !embassy_net_wiznet::stats::phy_cfg().is_some_and(|r| r & 1 == 1) && t0.elapsed() < LINK_WAIT {
        Timer::after(Duration::from_millis(100)).await;
    }
    if embassy_net_wiznet::stats::phy_cfg().is_some_and(|r| r & 1 == 1) {
        info!("eth: link up {} ms after W5500 init; starting the IP stack", t0.elapsed().as_millis());
    } else {
        warn!("eth: no link after {} s; starting the IP stack anyway", LINK_WAIT.as_secs());
    }

    static RESOURCES: StaticCell<StackResources<SOCKETS>> = StaticCell::new();
    let (stack, net) = embassy_net::new(device, config, RESOURCES.init(StackResources::new()), seed);
    spawner.spawn(net_runner(net).unwrap());
    spawner.spawn(supervise(stack).unwrap());
    stack
}

#[embassy_executor::task]
async fn eth_runner(runner: EthRunner) -> ! {
    runner.run().await
}

#[embassy_executor::task]
async fn net_runner(mut runner: embassy_net::Runner<'static, embassy_net_wiznet::Device<'static>>) -> ! {
    runner.run().await
}

/// IPv4 status from the stack, if DHCP has configured it.
pub fn ipv4(stack: Stack<'_>) -> Option<Ipv4Status> {
    stack.config_v4().map(|c| Ipv4Status {
        address: c.address.address(),
        prefix_len: c.address.prefix_len(),
        gateway: c.gateway,
    })
}

/// The stack's IPv6 addresses: the link-local first, then the SLAAC address.
///
/// embassy-net 0.9.1 has no public list of the interface's addresses: with SLAAC it
/// configures the EUI-64 link-local itself (recomputed here from the MAC, the same way)
/// and exposes the first non-link-local SLAAC address through `config_v6()`.
pub fn ipv6(stack: Stack<'_>) -> heapless::Vec<Ipv6Cidr, MAX_V6> {
    let mut out = heapless::Vec::new();
    let _ = out.push(Ipv6Cidr { address: eth::link_local_eui64(eth_mac()), prefix_len: 64 });
    if let Some(c) = stack.config_v6() {
        let _ = out.push(Ipv6Cidr { address: c.address.address(), prefix_len: c.address.prefix_len() });
    }
    out
}

/// Watches the PHY, the DHCP lease and the IPv6 addresses, and logs every change.
#[embassy_executor::task]
async fn supervise(stack: Stack<'static>) -> ! {
    // smoltcp sends its three Router Solicitations when the stack starts and never
    // again: after a boot without cable they are lost, and the SLAAC address waited for
    // the router's next unsolicited advertisement (390 s with the development router in R1, 118 s
    // in R2). So every link-up schedules its own solicitations; smoltcp's SLAAC takes
    // any RA.
    let mut rx_meta = [embassy_net::icmp::PacketMetadata::EMPTY; 1];
    let mut tx_meta = [embassy_net::icmp::PacketMetadata::EMPTY; 1];
    let mut rx_buf = [0u8; 64];
    let mut tx_buf = [0u8; 64];
    let mut rs = embassy_net::icmp::IcmpSocket::new(stack, &mut rx_meta, &mut rx_buf, &mut tx_meta, &mut tx_buf);
    if rs.bind(embassy_net::icmp::IcmpEndpoint::Ident(0x5253)).is_err() {
        warn!("net: cannot bind the Router Solicitation socket");
    }
    rs.set_hop_limit(Some(255)); // RFC 4861: routers ignore NDP messages with a lower one
    let mut last_v4: Option<Ipv4Status> = None;
    let mut last_v6: heapless::Vec<Ipv6Cidr, MAX_V6> = heapless::Vec::new();
    let mut last_stats = embassy_net_wiznet::stats::get();
    let mut ticks: u32 = 0;
    // Router Solicitations still to send after a link-up: (when, how many left).
    let mut rs_plan: Option<(Instant, u8)> = None;
    loop {
        let now_ms = Instant::now().as_millis();
        if let Some(reg) = embassy_net_wiznet::stats::phy_cfg() {
            let sample = eth::decode_w5500_phycfgr(reg);
            let event = LINK.lock(|l| {
                let mut m = l.get();
                let e = m.update(sample, now_ms);
                l.set(m);
                e
            });
            if let Some(LinkEvent::Up { .. }) = event {
                // Sent at the instant the PHY reports a link, an RS is lost: the
                // switch port does not forward yet (seen on the board, R2). Start 2 s
                // later, then every 4 s, three in all (RFC 4861).
                rs_plan = Some((Instant::now() + RS_FIRST_DELAY, RS_COUNT));
            }
            match event {
                Some(LinkEvent::Up { mode, down_for_ms }) => match down_for_ms {
                    Some(d) => info!(
                        "eth: link UP, {} Mbit/s {} duplex (PHYCFGR {=u8:#04x}), after {} ms down",
                        mode.speed.mbps(),
                        mode.duplex,
                        reg,
                        d
                    ),
                    None => info!(
                        "eth: link UP, {} Mbit/s {} duplex (PHYCFGR {=u8:#04x})",
                        mode.speed.mbps(),
                        mode.duplex,
                        reg
                    ),
                },
                Some(LinkEvent::Down { up_for_ms }) => match up_for_ms {
                    Some(u) => warn!("eth: link DOWN (PHYCFGR {=u8:#04x}) after {} ms up", reg, u),
                    None => warn!("eth: link DOWN at start-up (PHYCFGR {=u8:#04x}): no cable?", reg),
                },
                Some(LinkEvent::Renegotiated { from, to }) => {
                    info!("eth: link renegotiated {} -> {}", from, to)
                }
                None => {}
            }
        }

        let v4 = ipv4(stack);
        if v4 != last_v4 {
            match v4 {
                Some(c) => match c.gateway {
                    Some(gw) => info!(
                        "net: DHCPv4 lease {}/{}, gateway {}",
                        defmt::Display2Format(&c.address),
                        c.prefix_len,
                        defmt::Display2Format(&gw)
                    ),
                    None => info!(
                        "net: DHCPv4 lease {}/{}, no gateway",
                        defmt::Display2Format(&c.address),
                        c.prefix_len
                    ),
                },
                None => warn!("net: IPv4 address lost (DHCP will retry)"),
            }
            last_v4 = v4;
        }

        let v6 = ipv6(stack);
        let has_global = v6.iter().any(|a| !a.address.is_unicast_link_local());
        if let Some((due, left)) = rs_plan {
            if has_global {
                rs_plan = None;
            } else if Instant::now() >= due {
                let sent = embassy_time::with_timeout(
                    Duration::from_millis(500),
                    rs.send_to(&ROUTER_SOLICITATION, embassy_net::IpAddress::Ipv6(ALL_ROUTERS)),
                )
                .await;
                match sent {
                    Ok(Ok(())) => info!("net: Router Solicitation {}/{} sent to ff02::2", RS_COUNT - left + 1, RS_COUNT),
                    _ => warn!("net: Router Solicitation not sent"),
                }
                rs_plan = (left > 1).then(|| (Instant::now() + RS_INTERVAL, left - 1));
            }
        }
        if v6 != last_v6 {
            info!("net: IPv6 addresses ({}):", v6.len());
            for a in &v6 {
                info!("net:   {}/{}", defmt::Display2Format(&a.address), a.prefix_len);
            }
            last_v6 = v6;
        }

        // Every 60 s, the driver counters (cheap, and they show multicast reaching us).
        ticks = ticks.wrapping_add(1);
        if ticks.is_multiple_of(120) {
            let s = embassy_net_wiznet::stats::get();
            if s != last_stats {
                info!(
                    "eth: rx {} frames (broadcast {}, multicast IPv4 {}, IPv6 {}, other {}), tx {}, rx errors {}, tx dropped {}, command timeouts {}",
                    s.rx_frames,
                    s.rx_broadcast,
                    s.rx_mcast_v4,
                    s.rx_mcast_v6,
                    s.rx_mcast_other,
                    s.tx_frames,
                    s.rx_errors,
                    s.tx_dropped,
                    s.command_timeouts
                );
                last_stats = s;
            }
        }

        Timer::after(SUPERVISE_PERIOD).await;
    }
}
