//! A line console on the USB-Serial/JTAG (the port that carries the logs).
//!
//! Commands, one per line, sent by `tools/console.py`:
//! - `pair <setup code>`: start a BLE pairing attempt (stage R3) with a QR payload
//!   (`MT:…`) or a manual pairing code;
//! - `abort`: end the running attempt;
//! - `panic`: panic on purpose, to check that the bridge reboots by itself.
//!
//! **Input is never echoed and never logged.** `pair` carries the device's setup code,
//! a secret: the line buffer is wiped after each line, and the logs only say which kind
//! of payload arrived and its (public, advertised) discriminator.

use defmt::{info, warn};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Timer};
use esp_hal::peripherals::{GPIO19, GPIO20, USB_DEVICE};
use esp_hal::usb::usb_serial_jtag::{Config, UsbSerialJtag};

use alpstuga_bridge_core::setup_code::{self, SetupCode};

/// Longest accepted line (a QR payload is 22 characters; TLV extensions make it longer).
const LINE_MAX: usize = 160;

/// A request for the pairing task.
pub enum Request {
    /// Pair with the device of this setup code.
    Pair(SetupCode, Options),
    /// Establish CASE with the commissioned device again (stage R4).
    Case,
    /// Diagnostics of the Thread side of Matter (stage R4).
    Diag(Diag),
}

/// What a diagnostic command shows.
#[derive(Clone, Copy)]
pub enum Diag {
    /// UDP loopback through OpenThread on port 5540.
    Udp,
    /// The SRP server's registrations.
    Srp,
    /// The neighbour table.
    Neighbours,
}

/// Options of `pair`, as `key=value` words after the code.
pub struct Options {
    /// How long to scan for the device (`scan=<seconds>`, default 15 min).
    pub scan: Duration,
    /// Test of the failure path: drop the n-th BTP indication after the handshake
    /// (`drop=<n>`), as if the radio had lost it.
    pub drop_indication: Option<u32>,
    /// Only accept this vendor / product (`vendor=0x117C`, `product=0x3001`): useful
    /// with a manual pairing code, which carries neither and only 4 bits of the
    /// discriminator. A QR payload's own IDs are always applied.
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    /// Commission the device after PASE (`mode=commission`, stage R4) instead of
    /// reading one attribute.
    pub commission: bool,
}

fn parse_id(v: &str) -> Option<u16> {
    match v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) {
        Some(hex) => u16::from_str_radix(hex, 16).ok(),
        None => v.parse().ok(),
    }
}

/// Splits `pair`'s argument into the setup code (words without `=`, concatenated:
/// manual codes may be typed with spaces) and the options.
fn parse_pair(arg: &str) -> Option<Request> {
    let mut code: heapless::String<LINE_MAX> = heapless::String::new();
    let mut opts = Options { scan: SCAN_DEFAULT, drop_indication: None, vendor_id: None, product_id: None, commission: false };
    for word in arg.split_ascii_whitespace() {
        match word.split_once('=') {
            Some(("scan", v)) => match v.parse::<u64>() {
                Ok(secs) if (1..=3600).contains(&secs) => opts.scan = Duration::from_secs(secs),
                _ => {
                    warn!("console: pair: scan= expects 1..=3600 seconds");
                    return None;
                }
            },
            Some(("drop", v)) => match v.parse::<u32>() {
                Ok(n) if n >= 1 => opts.drop_indication = Some(n),
                _ => {
                    warn!("console: pair: drop= expects a number >= 1");
                    return None;
                }
            },
            Some(("vendor", v)) | Some(("product", v)) => {
                let Some(id) = parse_id(v) else {
                    warn!("console: pair: vendor= and product= expect a 16-bit number");
                    return None;
                };
                if word.starts_with("vendor") {
                    opts.vendor_id = Some(id);
                } else {
                    opts.product_id = Some(id);
                }
            }
            Some(("mode", "commission")) => opts.commission = true,
            Some(("mode", "read")) => opts.commission = false,
            Some(_) => {
                warn!("console: pair: unknown option ignored");
            }
            None => {
                if code.push_str(word).is_err() {
                    return None;
                }
            }
        }
    }
    let parsed = setup_code::parse(&code);
    // Wipe this copy of the code before it goes out of scope.
    let n = code.len();
    code.clear();
    for _ in 0..n {
        let _ = code.push('\0');
    }
    match parsed {
        Ok(c) => Some(Request::Pair(c, opts)),
        Err(e) => {
            warn!("console: pair: setup code rejected ({}); content not shown", e);
            None
        }
    }
}

/// Default scan window of `pair`: a commissioning window lasts 15 minutes.
const SCAN_DEFAULT: Duration = Duration::from_secs(15 * 60);

/// Requests from the console to the pairing task.
pub static REQUESTS: Signal<CriticalSectionRawMutex, Request> = Signal::new();
/// Raised by `abort`; the pairing task checks it between steps and while waiting.
pub static ABORT: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// How often the RX FIFO is polled. A line of 32-byte chunks sent 50 ms apart never
/// overflows the 64-byte FIFO at this rate.
const POLL: Duration = Duration::from_millis(10);

#[embassy_executor::task]
pub async fn run(usb: USB_DEVICE<'static>, dp: GPIO20<'static>, dm: GPIO19<'static>) {
    // Blocking driver, polled: no USB interrupt handler is installed, so nothing here
    // reacts to the host opening or closing the port.
    let usb = match UsbSerialJtag::new(usb, dp, dm, Config::default()) {
        Ok(usb) => usb,
        Err(e) => {
            warn!("console: USB-Serial/JTAG unavailable ({}); no console", defmt::Debug2Format(&e));
            return;
        }
    };
    // The TX half stays unused (esp-println writes the logs) but alive.
    let (mut rx, _tx) = usb.split();
    info!("console: ready (commands: `pair` followed by a setup code, `abort`)");

    let mut line = [0u8; LINE_MAX];
    let mut len = 0usize;
    let mut overflow = false;
    let mut buf = [0u8; 64];
    loop {
        let n = rx.read_buffered(&mut buf).unwrap_or(0);
        if n == 0 {
            Timer::after(POLL).await;
            continue;
        }
        for &b in &buf[..n] {
            match b {
                b'\r' | b'\n' => {
                    if overflow {
                        warn!("console: line longer than {} bytes, dropped", LINE_MAX);
                    } else if len > 0 {
                        handle(&line[..len]);
                    }
                    line.fill(0);
                    len = 0;
                    overflow = false;
                }
                _ if len < LINE_MAX => {
                    line[len] = b;
                    len += 1;
                }
                _ => overflow = true,
            }
        }
        buf.fill(0);
    }
}

fn handle(line: &[u8]) {
    let Ok(text) = core::str::from_utf8(line) else {
        warn!("console: line is not UTF-8, ignored");
        return;
    };
    let text = text.trim();
    let (cmd, arg) = text.split_once(' ').map_or((text, ""), |(c, a)| (c, a.trim()));
    match cmd {
        "pair" => {
            let Some(req) = parse_pair(arg) else {
                return;
            };
            let Request::Pair(code, opts) = &req else { return };
            info!(
                "console: pair: {} accepted, discriminator {}, vendor {}, product {}, scan up to {} s, mode {}{}",
                code.kind(),
                code.discriminator,
                code.vendor_id,
                code.product_id,
                opts.scan.as_secs(),
                if opts.commission { "commission" } else { "read" },
                if opts.drop_indication.is_some() { ", test: drop one indication" } else { "" }
            );
            REQUESTS.signal(req);
        }
        // Proves the panic path: backtrace, then a reboot 2 s later (`custom_halt`).
        "panic" => panic!("panic requested on the console"),
        "udp-test" => REQUESTS.signal(Request::Diag(Diag::Udp)),
        "srp" => REQUESTS.signal(Request::Diag(Diag::Srp)),
        "neighbours" => REQUESTS.signal(Request::Diag(Diag::Neighbours)),
        "case" => {
            info!("console: case requested");
            REQUESTS.signal(Request::Case);
        }
        "abort" => {
            info!("console: abort requested");
            ABORT.signal(());
        }
        // Never echo an unknown line: it could be a mistyped secret.
        _ => warn!("console: unknown command ({} bytes), ignored", text.len()),
    }
}
