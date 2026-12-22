# How alpstuga-rust-bridge works

A short tour of the firmware: what runs where, where data lives, and how a reading
gets from the sensor to an HTTP client. The reasons behind each choice, with the
measurements that settled them, are in [PLAN.md](PLAN.md).

## The two crates

| Crate | Target | Role |
|---|---|---|
| `core/` (`alpstuga-bridge-core`) | any, `no_std`, tested on the host | everything that needs no hardware: Spinel/HDLC framing, Ethernet PHY decoding, setup code and BLE advertisement parsing, BTP handshake, the attestation verifier and the PAA store, the settings blob format, the measurement store, the subscription state machine, the `/health`, JSON and Prometheus encoders |
| `firmware/` (`alpstuga-bridge`) | `xtensa-esp32s3-none-elf`, `esp` toolchain | wires `core/` to the peripherals and to the protocol stacks |

`default-members = ["core"]`: `cargo test` at the root never tries to build the firmware
for the host. About 150 host tests run in CI on every change.

## Data flow

```
 IKEA ALPSTUGA                                  ESP Thread Border Router board
 ─────────────                                  ───────────────────────────────────────────────
                     commissioning (once)
   BLE  ◄──────────────────────────────────────►  ESP32-S3 BLE (esp-radio + trouble)
                  BTP → PASE → attestation          │  rs-matter: PASE, CertificateChain/Attestation,
                  → CSR → AddNOC → Thread creds     │  core::attestation, NOC from the bridge's root CA
                                                    ▼
   Thread 802.15.4 ◄──── channel 25 ────►  ESP32-H2 (ot_rcp) ──Spinel/UART 460 800──► ESP32-S3
   (child of the bridge)                                                 OpenThread (FTD, leader,
                                                                         SRP server, DNS-SD server)
                                                                                    │ IPv6 UDP 5540
                                                                                    ▼
                         CASE, one subscription (60–180 s),          rs-matter (controller) +
                         a report about every 60 s           ──────► our responder (reports, CASE)
                                                                                    │
                                                                                    ▼
                                                                         core::store + core::subscription
                                                                         (one blocking mutex)
                                                                                    │ snapshot
                                                                                    ▼
   your network ◄──── Ethernet (W5500, SPI) ──── embassy-net (smoltcp) ◄── picoserve: /health,
   (DHCPv4, SLAAC)                                                         /api/v1/measurements, /metrics
```

- **Commissioning** happens once, over BLE from the S3's own radio. After it the device
  lives on the bridge's Thread network as its child, and registers
  `<compressed fabric id>-<node id>._matter._tcp` with the bridge's SRP server.
- **Operation** is over Thread only. The bridge finds the device through its SRP server
  (or the address stored in `bridge_kv` after a reboot, while the SRP table is still
  empty), establishes CASE, and subscribes to temperature, relative humidity, CO₂,
  PM2.5, the air quality index and the units of CO₂ and PM2.5 on endpoint 1.
- **The bridge registers its own `_matter._tcp` service** with its SRP server (through
  OpenThread's SRP client) and answers DNS-SD, so the device can find the bridge and
  resume the subscription by itself after a power cut.
- **Reports** are applied to `core::store` synchronously, the moment they arrive.
  `core::subscription` decides staleness, liveness, warm-up and when to retry (events
  in, actions out, no I/O, no clock).
- **HTTP handlers** take a snapshot of the store under the same mutex and render it
  straight into a PSRAM buffer: a slow client never holds the store.

## Executors and tasks

The firmware runs on **core 0** only, with two Embassy executors from esp-rtos. The
second core is not used.

| Executor | Tasks |
|---|---|
| **Interrupt executor, priority 2** | one task: draining the H2's UART into a 4 KiB pipe. The UART FIFO holds 2.8 ms of data at 460 800 baud, and with esp-hal an overflow is an error, not a silent loss, so this task pre-empts everything else |
| **Thread-mode executor** (the main one) | `main`, which becomes the OpenThread runner (Spinel radio driver, OpenThread's tasklets and timers) |
| | OpenThread control: network formation or restore, role monitoring, a status line every minute |
| | settings saver: writes OpenThread's settings to `bridge_ot` when they change |
| | Ethernet: the W5500 driver runner, the embassy-net runner, a link and address supervisor (Router Solicitations after each link-up) |
| | SNTP: the time from `pool.ntp.org` at the first DHCP lease, then every hour |
| | HTTP: 3 picoserve server tasks on port 80, every phase timed out |
| | console: commands from the USB-Serial/JTAG (`pair`, `case`, `srp`…) |
| | BLE host runner (trouble) |
| | pairing and operational session: commissioning when asked; otherwise rs-matter on Thread, CASE, the subscription driver and the responder |
| | heartbeat: uptime, free heap, stack low-water mark, every 5 s |

Everything is cooperative on the thread-mode executor: a long computation delays every
other task. The longest blocking steps are the P-256 operations of PASE and CASE in
software (up to about 480 ms at once, during commissioning and at each CASE
establishment). Ethernet and Thread cope with that, and the UART drain does not care,
since it runs on its own interrupt executor.

## Memory

| Region | Used for |
|---|---|
| internal DRAM | `.data`/`.bss`, everything with atomics, DMA buffers, the main stack (about 100 KB, painted at boot to measure its low-water mark), a 64 KiB heap reclaimed from the second-stage bootloader (the BLE controller needs it) |
| PSRAM, 2 MB quad SPI | large and long-lived buffers: the `Matter` object (26.7 KB), BTP, each commissioning attempt's future, HTTP response bodies, the `bridge_kv` table, the Matter UDP receive queue on Thread |

Rule kept since R3: nothing large on the main stack. A response body copied through
generic layers once cost 61 KB of stack per request.

## Flash layout

`partitions.csv`, 8 MB flash:

| Name | Offset | Size | Content |
|---|---|---|---|
| `nvs` | 0x9000 | 24 KiB | not used by the bridge (kept at the offset of the ESP-IDF firmware the project started from) |
| `phy_init` | 0xF000 | 4 KiB | not used |
| `factory` | 0x10000 | 3000 KiB | the bridge's firmware (1.4 MB at R6, 46 % of the slot) |
| `rcp_fw` | 0x2FE000 | 600 KiB | not used (an ESP-IDF border router keeps an H2 RCP image there) |
| `paa_cert` | 0x394000 | 256 KiB | not used (the PAA store is compiled in) |
| `bridge_ot` | 0x3D4000 | 64 KiB | OpenThread settings: active dataset, network info, the bridge's SRP client key |
| `bridge_kv` | 0x3E4000 | 64 KiB | the Matter fabric (root CA key, RCAC, the bridge's NOC and key, IPK), the commissioned device's record and last known address |

Both project partitions use the same scheme (`core::blob`): the whole state is written as
one record per 4 KiB sector, header written last, CRC-32, rotating over the 16 sectors,
and the sector that holds the last valid record is never erased. A power cut at any
moment leaves either the old or the new image. Host tests cut the power at every
elementary flash operation of a save. **Neither partition is encrypted.**

## What is not there

- No Wi-Fi (the S3's radio does BLE only, during commissioning).
- No Matter server side: the bridge exposes no clusters, it only commissions, subscribes
  and receives.
- No OTA (neither for itself nor as a Matter OTA provider).
- No mDNS on Ethernet: find the bridge by its DHCP name or address.
