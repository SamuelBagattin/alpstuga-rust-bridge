//! Wall-clock time from SNTP over Ethernet (stage R4).
//!
//! The S3 has no battery-backed clock, and checking a device's attestation certificates
//! needs the current time. This task asks `pool.ntp.org` once the DHCPv4 lease is in,
//! then every hour (every 5 s, then every 30 s, until it answers). [`unix_now`] returns `None`
//! until a valid answer arrived: the commissioner then refuses to commission rather than
//! skip the validity checks (docs/ARCHITECTURE.md, R4).

use core::cell::Cell;

use alpstuga_bridge_core::sntp;
use defmt::{info, warn};
use embassy_net::Stack;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_net::dns::DnsQueryType;
use embassy_net::udp::{PacketMetadata, UdpSocket};
use embassy_time::{Duration, Instant, Timer, with_timeout};

const SERVER: &str = "pool.ntp.org";
const RETRY_FIRST: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_secs(30);
const REFRESH: Duration = Duration::from_secs(3600);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// Unix time at boot, in seconds (0 = unknown). The Xtensa has no 64-bit atomics.
static BOOT_UNIX: Mutex<CriticalSectionRawMutex, Cell<u64>> = Mutex::new(Cell::new(0));

/// The current Unix time in seconds, once SNTP answered.
pub fn unix_now() -> Option<u64> {
    let boot = BOOT_UNIX.lock(Cell::get);
    (boot != 0).then(|| boot + Instant::now().as_secs())
}

#[embassy_executor::task]
pub async fn run(stack: Stack<'static>) {
    let mut cookie: u64 = 0x5EED;
    let mut failures = 0u32;
    loop {
        // The DNS servers come with the DHCPv4 lease, not with the IPv6 configuration.
        while stack.config_v4().is_none() {
            Timer::after(Duration::from_secs(1)).await;
        }
        cookie = cookie.wrapping_mul(6364136223846793005).wrapping_add(Instant::now().as_ticks());
        match query(stack, cookie).await {
            Ok(unix) => {
                let previous = BOOT_UNIX.lock(Cell::get);
                let first = previous == 0;
                let boot = unix.saturating_sub(Instant::now().as_secs());
                let drift = boot as i64 - previous as i64;
                BOOT_UNIX.lock(|c| c.set(boot));
                if first {
                    info!("time: SNTP {}: unix {} ({} s after boot)", SERVER, unix, Instant::now().as_secs());
                } else {
                    info!("time: SNTP refresh: unix {}, clock drift {} s", unix, drift);
                }
                Timer::after(REFRESH).await;
            }
            Err(e) => {
                // Quick retries first: the commissioner waits for the time.
                failures += 1;
                let retry = if failures <= 6 { RETRY_FIRST } else { RETRY };
                warn!("time: SNTP {} failed: {}; retry in {} s", SERVER, e, retry.as_secs());
                Timer::after(retry).await;
            }
        }
    }
}

async fn query(stack: Stack<'static>, cookie: u64) -> Result<u64, &'static str> {
    let addrs = stack.dns_query(SERVER, DnsQueryType::A).await.map_err(|_| "DNS")?;
    let addr = *addrs.first().ok_or("DNS: no address")?;
    let mut rx_meta = [PacketMetadata::EMPTY; 2];
    let mut tx_meta = [PacketMetadata::EMPTY; 2];
    let mut rx = [0u8; 128];
    let mut tx = [0u8; 64];
    let mut sock = UdpSocket::new(stack, &mut rx_meta, &mut rx, &mut tx_meta, &mut tx);
    sock.bind(0).map_err(|_| "bind")?;
    sock.send_to(&sntp::request(cookie), (addr, 123)).await.map_err(|_| "send")?;
    let mut answer = [0u8; 128];
    let (n, _) = with_timeout(ANSWER_TIMEOUT, sock.recv_from(&mut answer))
        .await
        .map_err(|_| "no answer")?
        .map_err(|_| "receive")?;
    sntp::parse(&answer[..n], cookie).map_err(|e| match e {
        sntp::Error::Short => "short answer",
        sntp::Error::NotServer => "not a server answer",
        sntp::Error::Unsynchronised => "server unsynchronised",
        sntp::Error::Stratum => "bad stratum",
        sntp::Error::WrongCookie => "wrong originate timestamp",
        sntp::Error::Implausible => "implausible time",
    })
}
