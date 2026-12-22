//! Control of the ESP32-H2 radio co-processor: reset lines and a raw Spinel probe.
//!
//! At start-up the S3 resets the H2 through its `RESET` line (the `openthread` crate
//! does no hardware reset), waits for the RCP's Spinel reset notification, and reads
//! two properties over raw Spinel before handing the UART to the Spinel driver: the
//! RCP firmware version (`NCP_VERSION`, logged and shown in `/health`) and the H2's
//! factory EUI-64 (`HWADDR`, OpenThread's IEEE EUI-64). Both are reads: nothing is
//! written to the H2. Every wait is bounded.

use alpstuga_bridge_core::{hdlc, health::MAX_RCP_VERSION, rcp, spinel};
use defmt::{info, warn};
use embassy_time::{Duration, Instant, Timer, with_timeout};
use esp_hal::Async;
use esp_hal::gpio::{Level, Output, OutputConfig};
use esp_hal::peripherals::{GPIO7, GPIO8, GPIO17, GPIO18, UART1};
use esp_hal::uart::{Config, RxConfig, Uart};

/// Baud rate of Spinel, as configured in the `ot_rcp` firmware of the board.
pub const SPINEL_BAUD: u32 = 460_800;
/// Deadline for the RCP to answer a Spinel request.
const SPINEL_ANSWER: Duration = Duration::from_millis(500);
/// Extra time after the boot settle delay to wait for the reset notification.
const RESET_NOTIFICATION_SLACK: Duration = Duration::from_millis(650);

/// What the probe learnt about the RCP.
#[derive(Debug, Clone, Default)]
pub struct RcpInfo {
    /// Firmware version (`NCP_VERSION`), empty if it did not answer.
    pub version: heapless::String<MAX_RCP_VERSION>,
    /// Factory EUI-64 (`HWADDR`).
    pub eui64: Option<[u8; 8]>,
    /// Whether the Spinel reset notification was seen after the hardware reset.
    pub reset_seen: bool,
}

/// The H2 as seen from the S3: UART1 plus the RESET and BOOT lines.
pub struct Rcp {
    uart: Uart<'static, Async>,
    reset: Output<'static>,
    boot: Output<'static>,
    next_tid: u8,
}

/// UART configuration for Spinel: 460 800 baud, 8N1, and an RX interrupt at 32 bytes
/// rather than esp-hal's default 120 (see `uart.rs`).
pub fn uart_config() -> Config {
    Config::default()
        .with_baudrate(SPINEL_BAUD)
        .with_rx(RxConfig::default().with_fifo_full_threshold(crate::uart::RX_FIFO_THRESHOLD))
}

impl Rcp {
    /// Takes the UART and the two control lines. Both lines start high: the H2 keeps
    /// running its firmware, as it was before the S3 booted.
    pub fn new(uart: UART1<'static>, rx: GPIO17<'static>, tx: GPIO18<'static>, reset: GPIO7<'static>, boot: GPIO8<'static>) -> Self {
        let boot = Output::new(boot, Level::High, OutputConfig::default());
        let reset = Output::new(reset, Level::High, OutputConfig::default());
        let uart = Uart::new(uart, uart_config())
            .expect("UART1 config is static and valid")
            .with_rx(rx)
            .with_tx(tx)
            .into_async();
        Self { uart, reset, boot, next_tid: 1 }
    }

    /// Resets the H2 into its RCP firmware and reads its version and EUI-64.
    pub async fn reset_and_identify(&mut self) -> RcpInfo {
        info!("H2: hardware reset (RESET = S3 GPIO7, BOOT = S3 GPIO8 high), UART1 at {} baud", SPINEL_BAUD);
        self.drain(Duration::from_millis(20)).await;
        let seq = rcp::reset_sequence(rcp::BootMode::Firmware);
        for step in &seq[..seq.len() - 1] {
            self.drive(*step);
            Timer::after(Duration::from_millis(u64::from(step.hold_ms))).await;
        }
        let last = seq[seq.len() - 1];
        self.drive(last);
        let released = Instant::now();
        let reset_seen = self
            .listen(released + Duration::from_millis(u64::from(last.hold_ms)) + RESET_NOTIFICATION_SLACK)
            .await;
        if !reset_seen {
            warn!("H2: no Spinel reset notification after the hardware reset");
        }
        let mut info = RcpInfo { reset_seen, ..RcpInfo::default() };
        if let Some(v) = self.query_version().await {
            info.version = v;
        }
        info.eui64 = self.query_hwaddr().await;
        info
    }

    /// Gives the UART and the control lines to the Spinel driver's owner. The lines
    /// must stay driven high for the H2 to keep running.
    pub fn into_parts(self) -> (Uart<'static, Async>, Output<'static>, Output<'static>) {
        (self.uart, self.reset, self.boot)
    }

    fn drive(&mut self, step: rcp::Step) {
        self.boot.set_level(Level::from(step.boot));
        self.reset.set_level(Level::from(step.reset));
    }

    /// Reads into `buf` until data arrives or `deadline` passes. `None` on timeout.
    async fn read_until(&mut self, buf: &mut [u8], deadline: Instant) -> Option<usize> {
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        match with_timeout(deadline - now, self.uart.read_async(buf)).await {
            Ok(Ok(n)) => Some(n),
            // Framing errors are expected while the baud rate does not match the sender.
            Ok(Err(_)) => Some(0),
            Err(_) => None,
        }
    }

    async fn drain(&mut self, quiet: Duration) {
        let mut buf = [0u8; 64];
        while self.read_until(&mut buf, Instant::now() + quiet).await.is_some() {}
    }

    /// Reads `NCP_VERSION`.
    async fn query_version(&mut self) -> Option<heapless::String<MAX_RCP_VERSION>> {
        let started = Instant::now();
        let v = self
            .get_prop(spinel::PROP_NCP_VERSION, |f| {
                let text = f.ncp_version()?;
                let mut out = heapless::String::new();
                for c in text.chars() {
                    if out.push(c).is_err() {
                        break;
                    }
                }
                Some(out)
            })
            .await;
        match &v {
            Some(v) => info!("H2: RCP firmware (Spinel NCP_VERSION, {} ms): {}", started.elapsed().as_millis(), v.as_str()),
            None => warn!("H2: no NCP_VERSION answer within {} ms", SPINEL_ANSWER.as_millis()),
        }
        v
    }

    /// Reads `HWADDR`, the H2's factory EUI-64.
    async fn query_hwaddr(&mut self) -> Option<[u8; 8]> {
        let v = self.get_prop(spinel::PROP_HWADDR, |f| f.hwaddr()).await;
        match v {
            Some(e) => info!("H2: factory EUI-64 {=[u8]:02x}", e),
            None => warn!("H2: no HWADDR answer within {} ms", SPINEL_ANSWER.as_millis()),
        }
        v
    }

    /// Sends `PROP_VALUE_GET(prop)` and returns what `pick` extracts from the answer.
    async fn get_prop<T>(&mut self, prop: u32, mut pick: impl FnMut(&spinel::Frame<'_>) -> Option<T>) -> Option<T> {
        let tid = self.next_tid;
        self.next_tid = if tid >= 15 { 1 } else { tid + 1 };
        let mut msg = [0u8; 8];
        let mut frame = [0u8; 24];
        let header = spinel::Header { iid: 0, tid };
        let n = spinel::prop_value_get(header, prop, &mut msg).expect("fits");
        let n = hdlc::encode(&msg[..n], &mut frame).expect("fits");
        let sent = with_timeout(Duration::from_millis(100), async {
            self.uart.write_async(&frame[..n]).await?;
            self.uart.flush_async().await
        })
        .await;
        if !matches!(sent, Ok(Ok(()))) {
            warn!("H2: could not send the Spinel request");
            return None;
        }
        let deadline = Instant::now() + SPINEL_ANSWER;
        let mut dec = hdlc::Decoder::<256>::new();
        let mut buf = [0u8; 64];
        while let Some(n) = self.read_until(&mut buf, deadline).await {
            for &b in &buf[..n] {
                if dec.push(b) != hdlc::Event::Frame {
                    continue;
                }
                match spinel::Frame::parse(dec.frame()) {
                    Ok(f) if f.header.tid == tid => {
                        if let Some(v) = pick(&f) {
                            return Some(v);
                        }
                    }
                    Ok(f) => info!("H2: Spinel frame tid {} cmd {} prop {}", f.header.tid, f.cmd, f.prop),
                    Err(e) => warn!("H2: unparsable Spinel frame: {}", e),
                }
            }
        }
        None
    }

    /// Logs Spinel frames until `deadline`; `true` if a reset notification was seen.
    async fn listen(&mut self, deadline: Instant) -> bool {
        let mut dec = hdlc::Decoder::<256>::new();
        let mut buf = [0u8; 64];
        let (mut seen, mut dropped) = (false, 0u32);
        let released = Instant::now();
        while let Some(n) = self.read_until(&mut buf, deadline).await {
            for &b in &buf[..n] {
                match dec.push(b) {
                    hdlc::Event::Frame => match spinel::Frame::parse(dec.frame()) {
                        Ok(f) => match f.last_status() {
                            Some(s) if spinel::is_reset_status(s) => {
                                info!(
                                    "H2: Spinel reset notification (tid {}, LAST_STATUS {}) {} ms after release",
                                    f.header.tid,
                                    s,
                                    released.elapsed().as_millis()
                                );
                                seen = true;
                            }
                            _ => info!("H2: Spinel frame tid {} cmd {} prop {}", f.header.tid, f.cmd, f.prop),
                        },
                        Err(e) => warn!("H2: unparsable Spinel frame: {}", e),
                    },
                    hdlc::Event::BadFcs | hdlc::Event::Overflow => dropped += 1,
                    hdlc::Event::Pending => {}
                }
            }
        }
        if dropped > 0 {
            info!("H2: {} non-Spinel chunk(s) dropped (ROM output at another baud rate)", dropped);
        }
        seen
    }
}
