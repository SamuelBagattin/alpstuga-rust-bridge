//! The UART to the ESP32-H2, buffered for Spinel.
//!
//! The S3's UART RX FIFO holds 128 bytes: 2.8 ms at 460 800 baud. The `openthread`
//! crate reads the UART only when its run loop gets around to it, and an overrun turns
//! into `RxError::FifoOverflowed`, which the crate maps to a radio error — fatal in
//! several places of its run loop (`unwrap_dbg!` on `set_receive`, `set_sleep`…).
//!
//! So the RX side is drained by its own task on a **high-priority interrupt
//! executor** into a 4 KiB pipe, and the Spinel transport reads the pipe:
//!
//! - the drain task preempts every thread-mode task (OpenThread, the network, HTTP);
//! - the FIFO interrupt fires at 32 bytes instead of esp-hal's default 120, leaving
//!   96 bytes (2 ms) of slack;
//! - errors never reach the Spinel driver: a FIFO overrun (the driver resets the
//!   FIFO), a framing glitch, or a full pipe are counted, the bytes lost, and HDLC's
//!   frame check sequence makes the transport drop the damaged frame. The counters are
//!   logged with the Thread status.
//!
//! Flash writes stop the CPU (caches off) for tens of milliseconds; bytes arriving then
//! can still overflow the FIFO. Settings writes are rare (formation, then frame
//! counters every few thousand frames) and are batched.

use core::sync::atomic::{AtomicU32, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::pipe::Pipe;
use esp_hal::uart::{RxError, TxError, UartRx, UartTx};
use esp_hal::{Async, Blocking};

/// Bytes buffered between the drain task and the Spinel driver: ~89 ms of a
/// saturated line, far more than a Spinel exchange.
const PIPE_LEN: usize = 4096;

/// RX FIFO threshold (bytes) at which the UART interrupt fires.
pub const RX_FIFO_THRESHOLD: u16 = 32;

static PIPE: Pipe<CriticalSectionRawMutex, PIPE_LEN> = Pipe::new();

/// Bytes received from the H2.
static RX_BYTES: AtomicU32 = AtomicU32::new(0);
/// RX FIFO overruns (bytes lost in the UART itself).
static OVERRUNS: AtomicU32 = AtomicU32::new(0);
/// Framing, parity or glitch errors on the line.
static LINE_ERRORS: AtomicU32 = AtomicU32::new(0);
/// Bytes dropped because the pipe was full (the Spinel driver did not keep up).
static PIPE_DROPS: AtomicU32 = AtomicU32::new(0);

/// Error counters of the link, for logs and `/health`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, defmt::Format)]
pub struct Counters {
    /// Bytes received.
    pub rx_bytes: u32,
    /// RX FIFO overruns.
    pub overruns: u32,
    /// Line errors (framing, parity, glitch).
    pub line_errors: u32,
    /// Bytes dropped on a full pipe.
    pub pipe_drops: u32,
}

/// Current counters.
pub fn counters() -> Counters {
    Counters {
        rx_bytes: RX_BYTES.load(Ordering::Relaxed),
        overruns: OVERRUNS.load(Ordering::Relaxed),
        line_errors: LINE_ERRORS.load(Ordering::Relaxed),
        pipe_drops: PIPE_DROPS.load(Ordering::Relaxed),
    }
}

/// Drains the UART into the pipe. Runs on the high-priority interrupt executor.
///
/// Takes the RX half in blocking mode (an async driver is not `Send`, so it cannot be
/// handed to another executor) and makes it async here, so its interrupt wakes this
/// executor.
#[embassy_executor::task]
pub async fn rx_drain(rx: UartRx<'static, Blocking>) -> ! {
    let mut rx = rx.into_async();
    let mut buf = [0u8; 128];
    loop {
        match rx.read_async(&mut buf).await {
            Ok(n) => {
                RX_BYTES.fetch_add(n as u32, Ordering::Relaxed);
                let mut rest = &buf[..n];
                while !rest.is_empty() {
                    match PIPE.try_write(rest) {
                        Ok(w) => rest = &rest[w..],
                        Err(_) => {
                            PIPE_DROPS.fetch_add(rest.len() as u32, Ordering::Relaxed);
                            break;
                        }
                    }
                }
            }
            Err(RxError::FifoOverflowed) => {
                OVERRUNS.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                LINE_ERRORS.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// The full-duplex object the Spinel transport wants: reads from the pipe, writes to
/// the UART.
pub struct SpinelUart {
    tx: UartTx<'static, Async>,
}

impl SpinelUart {
    /// Wraps the TX half. The RX half goes to [`rx_drain`].
    pub fn new(tx: UartTx<'static, Blocking>) -> Self {
        let tx = tx.into_async();
        // Anything received before the transport starts (the RCP's boot output) is
        // stale.
        PIPE.clear();
        Self { tx }
    }
}

impl embedded_io_async::ErrorType for SpinelUart {
    type Error = TxError;
}

impl embedded_io_async::Read for SpinelUart {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        Ok(PIPE.read(buf).await)
    }
}

impl embedded_io_async::Write for SpinelUart {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        self.tx.write_async(buf).await
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        self.tx.flush_async().await
    }
}
