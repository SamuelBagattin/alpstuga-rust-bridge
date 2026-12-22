# alpstuga-rust-bridge

**An unofficial, open-source Rust (`no_std`) bridge for the IKEA ALPSTUGA air quality
sensor.** One Espressif board commissions the sensor over Matter-over-Thread, subscribes to its
readings (CO₂, PM2.5, temperature, relative humidity, air quality index) and serves
them on your wired network as JSON and as Prometheus metrics. No hub, no cloud, no
phone app, no Home Assistant needed: one board, one firmware, written in Rust from the
radio link up.

![An IKEA ALPSTUGA showing a CO₂ reading of 753 ppm, next to the ESP Thread Border Router board with its Ethernet daughter board](docs/images/hero.jpg)

```console
$ curl -s http://alpstuga-bridge/metrics | grep -v '^#'
alpstuga_up 1
alpstuga_subscription_established 1
alpstuga_bridge_uptime_seconds 1579
alpstuga_temperature_celsius 18.4
alpstuga_relative_humidity_percent 63.45
alpstuga_co2_ppm 627
alpstuga_pm25_ugm3 2
alpstuga_air_quality 1
```

> **Status: first public release, 2026-12-22.** Stages R0–R6 of the
> [plan](docs/PLAN.md) are done and were proved on the real device: one board, one
> ALPSTUGA, soaks of 35 to 90 minutes, bridge reboots, power cuts of the sensor and
> Ethernet cable pulls, each recovered without a hand on the bridge. It has not yet had weeks of unattended use, nor been
> built by anyone other than its author. Expect rough edges, and please report them.

> **Unofficial. Not affiliated with IKEA.** IKEA and ALPSTUGA are trademarks of Inter
> IKEA Systems B.V. This project is not affiliated with, endorsed by or supported by
> IKEA, Espressif or the Connectivity Standards Alliance. "Matter" is a trademark of the
> Connectivity Standards Alliance. The bridge talks to the sensor only through the
> public Matter standard.

**Names.** The project is `alpstuga-rust-bridge`. On the device and in the code the
firmware keeps the short name `alpstuga-bridge`: the crates (`alpstuga-bridge`,
`alpstuga-bridge-core`) and the ELF, the boot banner, the DHCP host name, the Thread
network name and the `~/.config/alpstuga-bridge/` directory. Metrics start with
`alpstuga_`.

## Contents

- [What it does](#what-it-does)
- [What you need](#what-you-need)
- [Quick start](#quick-start): toolchain, build, flash, first boot, commissioning
- [Reading the measurements](#reading-the-measurements): `/health`, JSON, Prometheus, Home Assistant
- [Limits](#limits)
- [Troubleshooting](docs/troubleshooting.md)
- [How it works](docs/architecture.md)
- [Developing](#developing)
- [License and third-party notices](#license)

## What it does

The ALPSTUGA is a Matter-over-Thread device. Reading it normally means joining it to a
commercial ecosystem (Apple, Google, Amazon), or to Home Assistant with a Thread border
router. This project does the whole chain on one microcontroller board instead:

- **Thread**: OpenThread runs on the board's ESP32-S3 and drives the ESP32-H2 as a
  radio co-processor. The bridge forms **its own** Thread network; the sensor is its
  only other member.
- **Matter**: the bridge is a small Matter controller. It commissions the sensor over
  BLE, **verifies its device attestation** against the production certificates of the
  Matter ecosystem (and refuses a device it cannot verify), puts it on its own fabric,
  then talks to it over Thread with CASE.
- **Measurements**: one Matter subscription to the sensor's readings. It is renewed by
  itself after a reboot of the bridge, a power cut of the sensor or a lost link.
- **Output**: an HTTP server on the wired Ethernet port: `/health`,
  `/api/v1/measurements` (JSON) and `/metrics` (Prometheus text format).

To our knowledge it is the first Matter controller written in Rust to run on a
microcontroller. It is built on [esp-hal](https://github.com/esp-rs/esp-hal),
[Embassy](https://embassy.dev), [rs-matter](https://github.com/project-chip/rs-matter),
the [openthread](https://github.com/esp-rs/openthread) crate and
[trouble](https://github.com/embassy-rs/trouble). Before it, the same chain was proven
on the same board with a C/C++ firmware (ESP-IDF + esp-matter, not published); that
firmware's measurements set the bar for each stage.

## What you need

| Item | Notes |
|---|---|
| Espressif **ESP Thread Border Router / Zigbee Gateway board** (v1.2) | ESP32-S3-WROOM-1 **N8R2** (8 MB flash, 2 MB PSRAM) + ESP32-H2-MINI-1 on one board. [Espressif's description](https://docs.espressif.com/projects/esp-thread-br/en/latest/hardware_platforms.html) |
| Its **Sub-Ethernet** daughter board | WIZnet W5500, plugs onto the main board's 2×13 header |
| One **IKEA ALPSTUGA** ([product page](https://www.ikea.com/us/en/p/alpstuga-air-quality-sensor-smart-70609396/)) | with its Matter setup code (QR code or 11-digit code); its USB-C cable and power adapter are sold separately |
| A USB-C cable and a computer | macOS or Linux, for building and flashing (Windows untested) |
| An Ethernet cable to your router | the bridge takes its address by DHCP; Wi-Fi is not used |

**Wiring: none.** Plug the Sub-Ethernet board onto the 2×13 pin header of the main
board, connect the Ethernet cable to the RJ45 and one USB-C cable to the port marked
**USB2** (the ESP32-S3's USB-Serial/JTAG). That one cable powers the board, flashes it
and carries the logs. The port marked USB1 (the H2's) is not needed.

<table>
  <tr>
    <td width="50%"><img src="docs/images/board-stack-side.jpg" width="320" alt="The Sub-Ethernet board, with its RJ45 jack, plugged onto the main board's 2×13 header"></td>
    <td width="50%"><img src="docs/images/board-connectors.jpg" width="320" alt="Connector side of the stack: the RJ45 jack above the two USB-C ports"></td>
  </tr>
  <tr>
    <td>The Sub-Ethernet board plugged onto the main board's 2×13 header.</td>
    <td>Connector side: the RJ45 jack above the two USB-C ports. Use the one labelled <b>USB2</b>.</td>
  </tr>
  <tr>
    <td><img src="docs/images/board-silkscreen.jpg" width="320" alt="The main board's silkscreen: ESP Thread Border Router / Zigbee Gateway V1.2"></td>
    <td><img src="docs/images/board-w5500-side.jpg" width="320" alt="The W5500 chip on the Sub-Ethernet board, the ESP32-S3 module below it"></td>
  </tr>
  <tr>
    <td>The silkscreen names the board and its revision: <i>ESP Thread Border Router / Zigbee Gateway V1.2</i>.</td>
    <td>The other side: the WIZnet W5500 on the daughter board, the ESP32-S3 module underneath.</td>
  </tr>
</table>

For reference, the firmware uses these lines of the board (all fixed by the board's
own traces):

| Part | Role | Lines (ESP32-S3 side) |
|---|---|---|
| ESP32-S3-WROOM-1 N8R2 | host MCU, runs this firmware; its own radio does BLE | — |
| ESP32-H2 | 802.15.4 radio, runs ESP-IDF's `ot_rcp` | UART1: TX GPIO18 → H2 GPIO23, RX GPIO17 ← H2 GPIO24, 460 800 baud; H2 RESET GPIO7; H2 BOOT GPIO8 |
| WIZnet W5500 | 10/100 Ethernet | SPI2: SCLK 21, MOSI 45, MISO 38, CS 41, INT 39, RST 40 |
| USB-Serial/JTAG | flashing, logs, console | port "USB2" |

The H2 must already run Espressif's OpenThread RCP firmware (`ot_rcp`). Boards that
have run Espressif's ESP Thread border router example have it; the bridge prints its
version at boot (`H2: RCP firmware …`) and does not write to the H2. See
[troubleshooting](docs/troubleshooting.md#the-h2-does-not-answer) if it does not answer.

## Quick start

### 1. Install the toolchain

Versions this repository is pinned to (newer ones may work; these are the tested ones):

| Tool | Version |
|---|---|
| [espup](https://github.com/esp-rs/espup) | 0.19.0 |
| Xtensa Rust toolchain `esp` (installed by espup) | 1.100.0.0 — rustc 1.100.0-nightly (860c29730 2026-11-16) |
| GCC `xtensa-esp-elf` (installed by espup) | esp-16.1.0_20260609 |
| [espflash](https://github.com/esp-rs/espflash) | 4.7.0 |
| Host Rust, for the `core/` tests | stable ≥ 1.100 |
| `defmt-print`, `python3` + `pyserial` | for `tools/console.py` (commissioning) |
| CMake, make, a C compiler | OpenThread's C sources are built from source |

```bash
cargo install espup --locked --version 0.19.0
espup install --targets esp32s3 --toolchain-version 1.100.0.0 \
    --crosstool-toolchain-version 16.1.0_20260609 --export-file ~/export-esp.sh
cargo install espflash --locked --version 4.7.0
cargo install defmt-print --locked
python3 -m pip install --user pyserial     # or use a virtual environment
```

### 2. Build

```bash
git clone https://github.com/SamuelBagattin/alpstuga-rust-bridge && cd alpstuga-rust-bridge
cargo test                      # host tests of core/ (about 150)
. ~/export-esp.sh               # the espup environment, in every new shell
cd firmware
cargo build --release           # first build: several minutes (OpenThread, mbedTLS)
```

`firmware/rust-toolchain.toml` selects the `esp` toolchain and
`firmware/.cargo/config.toml` the target, so build from inside `firmware/`. The ELF is
`target/xtensa-esp32s3-none-elf/release/alpstuga-bridge` (at the repository root).

### 3. Flash

**If the board runs a firmware you may want back, back it up first**:
[docs/backup-restore.md](docs/backup-restore.md). The flash image of a board that ran a
Matter controller holds keys: keep it private.

Find the board's serial port (`/dev/cu.usbmodem*` on macOS, `/dev/ttyACM*` on Linux),
then, from `firmware/`:

```bash
cargo run --release             # flash with the project partition table, then open the log monitor
```

or, without an interactive terminal:

```bash
espflash flash --chip esp32s3 --port /dev/cu.usbmodem101 --partition-table ../partitions.csv \
    --log-format defmt --monitor --non-interactive \
    ../target/xtensa-esp32s3-none-elf/release/alpstuga-bridge
```

The logs are [defmt](https://defmt.ferrous-systems.com/): espflash decodes them with the
ELF it just flashed. Keep a copy of that ELF next to your captures (`cp` it somewhere):
decoding later needs the exact same file.

### 4. First boot

Within about 40 seconds the bridge is on your network and leads its own Thread
network. Lines from first-boot captures (addresses replaced with documentation values;
the [development log](docs/development-log.md) has the full captures):

```
 1.369 fabric: created in 774 ms: fabric 0x0123456789ABCDEF (compressed 0xFEDCBA9876543210), bridge node 0x0000000000000001, index 1, …; saved to bridge_kv
 1.922 eth: link UP, 100 Mbit/s Full duplex (PHYCFGR 0xff)
 2.072 thread: no active dataset; forming a new network on channel 25
 2.393 thread: new network formed (draw 1); dataset is active and being saved
 9.229 [OpenThread] Mle: Role detached -> leader
 9.809 thread: SRP server running (port 53536, 9439 ms since boot)
14.424 net: DHCPv4 lease 192.0.2.10/24, gateway 192.0.2.1
16.014 time: SNTP pool.ntp.org: unix 1797878570 (16 s after boot)
```

At first boot the bridge draws everything it needs from the chip's hardware random
number generator: the Thread network key and identifiers, its Matter fabric (root CA key,
its own certificate, the IPK). They are saved in two partitions of its own (`bridge_ot`,
`bridge_kv`) and come back at every boot. Nothing secret is compiled in, logged or
served.

Find the bridge's address in the log line `net: DHCPv4 lease …`, in your router's DHCP
table (host name `alpstuga-bridge`), or by its name if your router publishes DHCP names
in its DNS. Then:

```bash
curl http://192.0.2.10/health
```

`/health` shows the link, the addresses, the Thread network (`"role":"leader"`), the time
(`"synced":true`) and the fabric. The bridge needs an Internet route for SNTP
(`pool.ntp.org`, UDP 123): **commissioning does not start until the clock is set**,
because certificate validity cannot be checked without it.

### 5. Commission the ALPSTUGA

You do this once. The bridge then remembers the device across reboots.

**a. Store the setup code in a private file.** The setup code is a secret: whoever has
it can commission the device while it is in commissioning mode. It never goes into the
repository, the firmware image, a log or `/health`. Type it once, without echo and
outside the shell history (zsh shown; in bash, use `read -rsp "Setup code: " c`):

```bash
mkdir -p ~/.config/alpstuga-bridge && chmod 700 ~/.config/alpstuga-bridge && (umask 077 && read -rs "c?Setup code: " && printf '%s\n' "$c" > ~/.config/alpstuga-bridge/setup-code && unset c && echo saved)
```

Type the `MT:…` payload of the device's QR code (preferred: it carries the full
discriminator and the vendor and product IDs; any QR reader app shows it) or its
11-digit manual code. `tools/console.py` refuses a file that is not mode 600.

**b. Put the ALPSTUGA in commissioning mode.** If it was ever added to another Matter
controller (Apple Home, Google Home, Home Assistant…), remove it there and
factory-reset it: hold its round button, the device's pairing button, for about 10
seconds ([IKEA's manual](https://www.ikea.com/us/en/manuals/alpstuga-air-quality-sensor-smart__AA-2664585-2-100.pdf)
shows where it is). A
device that belongs to no controller advertises for commissioning for about 15 minutes
after a reset, or after a **short press** on its round button. Keep it within a few
metres of the bridge for this step.


**c. Start the commissioning from the console**, then (if needed) give the short press.
From the repository root, with the ELF you flashed:

```bash
cp target/xtensa-esp32s3-none-elf/release/alpstuga-bridge /tmp/bridge.elf   # frozen copy for decoding
tools/console.py --port /dev/cu.usbmodem101 --elf /tmp/bridge.elf \
    --secret-file ~/.config/alpstuga-bridge/setup-code \
    --step "pair mode=commission vendor=0x117C product=0x3001 scan=1800" \
    --step "until=commission: DONE|commission: phase 2 failed|pairing: failed" \
    --duration 2400 --out commission.log
```

The tool sends `pair <code> …` to the firmware's console; neither the tool nor the
firmware ever prints the code, and every line is redacted before it reaches the screen or
`commission.log`. `vendor=0x117C product=0x3001` (IKEA, ALPSTUGA) narrow the BLE scan;
they are required with an 11-digit manual code, which carries only 4 bits of the
discriminator. `scan=1800` keeps looking for 30 minutes.

What success looks like (about 9 seconds from the first advertisement):

```
pairing: device found after 52500 ms (vendor 0x117c, product 0x3001, discriminator 3980, rssi -55 dBm)
matter: PASE session established in 952 ms (session 1): …
attestation: VERIFIED in 660 ms: DAC vendor 0x117c product 0x3001 <- PAI <- PAA #11 (…), CD certification type 2 (2 = official), certificate id CSA2602MMAT49502-24, nonce and challenge checked
commission: NOC issued by the bridge's root CA: node 0x0000000000000002 in fabric 0x0123456789ABCDEF, 259 B (Matter TLV), NOCSR signed by the DAC
commission: ConnectNetwork: Success after 1149 ms (the device attached)
mesh: the device JOINED our network 1196 ms after ConnectNetwork: RLOC16 0x2001, …, child
matter: CASE ESTABLISHED with node 0x0000000000000002 at [fdde:ad00:beef:0:…]:5540 in 842 ms (attempt 1): …
commission: CommissioningComplete OK over CASE in 94 ms: the device is COMMISSIONED
subscribe: ESTABLISHED: subscription … (max interval 180 s, requested 60-180 s) in 154 ms, priming 1 chunk(s)
```

Then check that nothing leaked into the capture (prints counts only):

```bash
tools/console.py --check --secret-file ~/.config/alpstuga-bridge/setup-code commission.log
```

A refused attestation, a wrong code, a device out of range: each ends with a clear
`failed` line and the BLE link released, and the next attempt works without a reboot.
See [troubleshooting](docs/troubleshooting.md#commissioning).

## Reading the measurements

Values are exported about **one minute after** the subscription starts (the sensor's
first readings after a start are off), then refreshed by the sensor about once a minute.
The bridge answers plain HTTP on port 80, on IPv4 and IPv6, with no authentication: keep
it on a network you trust.

| Endpoint | Content |
|---|---|
| `GET /health` | bridge status: version, uptime, Ethernet link and addresses, Thread network, time, fabric, commissioning and CASE state (public identifiers only) |
| `GET /api/v1/measurements` | JSON: each value in the device's own unit, with its age, staleness and error status, plus the subscription's state |
| `GET /metrics` | Prometheus text format 0.0.4: **only fresh values** |

```console
$ curl -s http://192.0.2.10/api/v1/measurements
{"subscription":{"state":"established","since_s":1035,"subscription_id":2438710638,"max_interval_s":180,"retries":0,"last_failure":"case_failed","next_attempt_in_s":null,"last_report_age_s":13},"warming_up":false,"measurements":{"temperature":{"value":18.4,"unit":"celsius","age_s":13,"stale":false,"error":null},"relative_humidity":{"value":63.45,"unit":"percent","age_s":13,"stale":false,"error":null},"co2":{"value":627,"unit":"ppm","age_s":13,"stale":false,"error":null},"pm25":{"value":2,"unit":"ug/m3","age_s":13,"stale":false,"error":null},"air_quality":{"value":1,"label":"good","unit":null,"age_s":13,"stale":false,"error":null}}}
```

- `subscription.state`: `idle` (no device commissioned), `connecting`, `established`, or
  `lost` (waiting for the next retry, in `next_attempt_in_s`). `last_failure` is the
  last failure since boot, kept for diagnosis even once the subscription is back.
- A value is **stale** when nothing confirmed it for the subscription's maximum interval
  plus 30 s (210 s). `warming_up` is true for 60 s after each (re)subscription and after
  each restart of the sensor.
- `air_quality`: 1 good, 2 fair, 3 moderate, 4 poor, 5 very poor, 6 extremely poor
  (0 unknown).

`/metrics` leaves out every value that is stale, missing, in error or warming up, family
and all, so a dashboard never shows an old number as current. With no device, or while
the subscription is down, it holds only `alpstuga_up 0`,
`alpstuga_subscription_established 0` and the uptime. Metric names:
`alpstuga_temperature_celsius`, `alpstuga_relative_humidity_percent`, `alpstuga_co2_ppm`,
`alpstuga_pm25_ugm3`, `alpstuga_air_quality`, `alpstuga_up`,
`alpstuga_subscription_established`, `alpstuga_bridge_uptime_seconds`.

### Prometheus

```yaml
scrape_configs:
  - job_name: alpstuga
    scrape_interval: 60s
    scrape_timeout: 10s
    static_configs:
      - targets: ["192.0.2.10:80"]     # or "alpstuga-bridge:80" if your DNS knows it
```

The sensor reports about once a minute, so scraping more often only repeats values. An
alert on `alpstuga_up == 0` for 10 minutes catches both a lost sensor and a bridge that
stopped answering (`up{job="alpstuga"} == 0`).

### Grafana

A ready-made dashboard is in [docs/grafana/](docs/grafana/README.md): import
`alpstuga-dashboard.json`, then pick your Prometheus and your bridge.

![Grafana dashboard fed by the bridge](docs/images/grafana-dashboard.png)

### Home Assistant

Home Assistant reads the JSON with its built-in RESTful integration: no add-on, no Matter
server, no Thread border router. A ready-to-paste `rest:` block, whose sensors turn
unavailable instead of showing stale values, is in
[docs/home-assistant.md](docs/home-assistant.md).

A full read-only tour with expected output is in [docs/demo.md](docs/demo.md)
(`tools/demo.sh <address>`).

## Limits

- **One device.** The bridge commissions and follows one ALPSTUGA. A second one would
  need another bridge.
- **No OTA, either way.** The bridge does not update its own firmware over the network
  (flash it over USB), and it is not a Matter OTA provider: the ALPSTUGA's firmware is
  not updated while it is commissioned only to the bridge.
- **`bridge_kv` is not encrypted.** Flash encryption is not enabled. Whoever can read
  the board's flash gets the fabric's root CA key, the IPK and the Thread network key.
  Keep the board where you would keep a router.
- **Erasing `bridge_kv` orphans the device.** It deletes the fabric for good; the
  ALPSTUGA must then be factory-reset and commissioned again. Never erase the whole chip
  of a working bridge.
- **The manual 11-digit code needs the VID/PID filter.** It carries only 4 bits of the
  12-bit discriminator; keep `vendor=0x117C product=0x3001` in the `pair` step (the QR
  payload does not need them).
- **Commissioning is from a computer, over USB.** There is no web page or button to
  commission; it is a one-time step with `tools/console.py`.
- **The clock must be set** (SNTP to `pool.ntp.org` over the Ethernet port) before
  commissioning can start. Reconnecting to an already commissioned device does not wait
  for it.
- **No authentication on HTTP**, read-only endpoints only.
- **Thread channel 25 is fixed** (in `firmware/src/thread.rs`), chosen as the quietest
  channel on the development site; change it before the first boot if needed.
- The bridge does not join or replace an existing Thread network or border router: the
  sensor is on the bridge's own network, invisible to other Matter controllers.

## Developing

```
alpstuga-rust-bridge/
├── core/          pure logic, no_std, tested on the host (cargo test): Spinel/HDLC,
│                  Ethernet link, /health JSON, Thread dataset summary, settings blob,
│                  setup code parsing, BTP, attestation verifier, measurement store,
│                  subscription state machine, JSON and Prometheus encoders
├── firmware/      the ESP32-S3 firmware (esp-hal + Embassy + defmt)
├── paa/           the 74 production PAA certificates of the CSA's DCL (DER), compiled in
├── tools/         console.py (serial console, secret redaction), demo.sh,
│                  fetch_paa_dcl.py (rebuilds paa/)
├── docs/          architecture, troubleshooting, demo, Home Assistant, the W5500 driver,
│                  development log,
│                  backup/restore, PLAN.md (stages R1–R7 with exit criteria and results)
└── partitions.csv flash layout
```

Anything that can be written without hardware (framing, parsers, state machines,
retry and staleness rules) goes into `core/` with unit tests first; the firmware only
wires it to peripherals. CI (GitHub Actions) runs the host tests, clippy with
`-D warnings` and a release build of the firmware with the pinned espup toolchain; no
hardware in CI.

```bash
cargo test --locked
cargo clippy --locked -p alpstuga-bridge-core --all-targets -- -D warnings
cargo clippy --locked -p alpstuga-bridge-core --features defmt -- -D warnings
(cd firmware && . ~/export-esp.sh && cargo build --release --locked)
```

**Console commands** (sent by `tools/console.py`; the firmware never echoes input):
`pair <code> [mode=commission] [scan=<s>] [vendor=<id>] [product=<id>] [drop=<n>]`,
`abort`, `case` (restart the operational session), `srp` (SRP registrations),
`neighbours` (Thread neighbour table), `udp-test` (a datagram to the bridge's own
mesh-local address), `panic` (checks that a panic reboots the bridge after 2 s).

**Rules this project follows:**

- Versions are pinned (`=` in `Cargo.toml`, `Cargo.lock` committed, toolchain recorded).
- No secret in git: no keys, no datasets, no setup codes, no flash images. Setup codes
  live in a mode-600 file outside the repository and reach the firmware at run time.
- Every wait is bounded: no `await` on the network or a peripheral without a timeout.
- Nothing large on the main stack; large buffers and futures live in PSRAM.
- Logic that does not need hardware lives in `core/` and is tested on the host.

The road from R0 to R6, with every measurement, is in [docs/PLAN.md](docs/PLAN.md) and
[docs/development-log.md](docs/development-log.md).

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for
inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual
licensed as above, without any additional terms or conditions.

Third-party data in this repository (the PAA certificates, connectedhomeip test
material) and the licences of the main dependencies, among them the
[fork of embassy-net-wiznet](docs/w5500-driver.md) the firmware builds on, are listed in
[THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md). A compiled
firmware image also contains OpenThread, mbedTLS and Espressif's radio libraries: whoever
distributes one must carry their notices too.

IKEA and ALPSTUGA are trademarks of Inter IKEA Systems B.V.; Matter is a trademark of the
Connectivity Standards Alliance. This project is not affiliated with or endorsed by IKEA,
Espressif or the Connectivity Standards Alliance.
