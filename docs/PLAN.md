# alpstuga-rust-bridge — plan, stages R1 to R7

_Written 2026-12-21, at the end of stage R0. Ecosystem facts were checked that day by
reading crate sources and by compiling throw-away projects for `xtensa-esp32s3-none-elf`;
versions and dates below are those of 2026-12-21. Re-check them at the start of each
stage: several crates are weeks away from breaking releases._

## How to read this plan

Each stage has:
- an **exit criterion** that can be checked on the board, from a serial capture or an
  HTTP request — not "it compiles";
- the **building blocks** (crates, exact versions) and **what we write ourselves**;
- the **risks**, and the **fallback** if a risk materialises.

Stages are ordered from the least to the most uncertain, and each one ends in a
firmware that boots and keeps the previous stages working. Pure logic (parsers, state
machines, retry and staleness rules) goes into `core/` with host tests before it is
wired to hardware.

The reference is a C/C++ firmware (ESP-IDF v6.0.2 + esp-matter v1.6.1) that proved the
whole chain on this board between 2026-12-14 and 2026-12-21: Ethernet, a persistent
Thread network (channel 25), BLE commissioning of the ALPSTUGA with attestation, and a
subscription that recovers by itself. Its behaviour, measured on the real device, sets
the bar for each stage.

## Overview

| Stage | Exit criterion (on the board) | Main crates | Risk |
|---|---|---|---|
| **R0** ✅ | Boot banner, heartbeat, PSRAM tested, H2 reset and Spinel version read | esp-hal 1.3.0, esp-rtos 0.5.0, defmt 1.2.0 | done |
| **R1** ✅ | DHCP lease on the W5500, `GET /health` answers from the Mac, link loss and return survive | embassy-net 0.9.1, embassy-net-wiznet 0.3.0 (patched; a fork branch since R7), picoserve 0.21.0 | done |
| **R2** ✅ | Thread leader on channel 25 through the H2, network survives reboots, SRP server running | openthread 0.5.0 (`rcp`, `ftd`, `srp-server`…) | done |
| **R3** ✅ | BLE connection to the ALPSTUGA, BTP session, PASE established | esp-radio 1.0.0-rc.0, trouble-host 0.8.0, rs-matter 0.5.1 | done |
| **R4** ✅ | ALPSTUGA commissioned onto our Thread network and fabric, attestation verified, CASE session over Thread | rs-matter-cert, our verifier, our SRP server | done |
| **R5** ✅ | One subscription, resubscribes alone in the three failure cases, staleness and start-up rules | rs-matter 0.5.1 IM client + `core::subscription`, OpenThread SRP client | done |
| **R6** ✅ | `GET /api/v1/measurements` (JSON) and `GET /metrics` (Prometheus) from the Mac | picoserve | done (real Prometheus: 241 of 246 scrapes in 61 min, failures = reflash restarts) |
| **R7** ✅ | Open-source release: docs, CI, demo | GitHub Actions | published 2026-12-22 |

## Stage R1 — Ethernet (W5500), DHCP, HTTP skeleton

**Exit criterion.** From a capture and from the Mac:
- the W5500 link comes up at 100 Mbit/s, DHCPv4 gets a lease, and an IPv6 link-local
  (and SLAAC global) address is configured;
- `curl http://<bridge>/health` returns JSON (`{"status":"ok","uptime_s":…,"version":…}`)
  in under 100 ms;
- unplugging the Ethernet cable for 30 s and plugging it back: the firmware logs link
  down/up, renews its lease and `/health` answers again, without a reboot;
- every network wait is bounded (connect, read, write, DHCP), shown by a test with a
  client that opens a connection and never sends.

**Building blocks** (a set that compiles and links together on 2026-12-21):
- embassy-net **0.9.1** (2026-04-16, smoltcp 0.13.1) with `proto-ipv4`, `proto-ipv6`,
  `medium-ethernet`, `dhcpv4`, `slaac`, `multicast`, `tcp`, `udp`;
- embassy-net-wiznet **0.3.0** (crates.io 2026-03-20), W5500 in MACRAW mode, INT pin
  required (GPIO39);
- embedded-hal-bus **0.3.0** (`async`): `ExclusiveDevice` over esp-hal's async `SpiDma`;
- picoserve **0.21.0** (2026-11-14), features `embassy` and `json`. Alternative:
  edge-http 0.9.0 (2026-11-28, no built-in JSON).
- A public W5500 + esp-hal + S3 example exists (windoze/esparrier,
  `src/bin/app_main.rs`), on older esp-hal.

**What we write.**
- A **vendored copy of embassy-net-wiznet 0.3.0** with four fixes that exist only on
  embassy's main branch (an integer-underflow panic in `read_frame`, frames piling up in
  the chip, the driver starving other tasks, RX resynchronisation after a corrupted
  header) and the socket mode changed from `0x84` to `0x04`. The driver enables the
  W5500's MAC filter, which per the datasheet (v1.1.0, p. 44) passes only broadcast and
  unicast frames: **IPv6 multicast (neighbour discovery, router advertisements) and mDNS
  would be dropped**. Unverified on hardware; the first R1 capture must check it.
- The SPI-DMA setup, the network task, link supervision, `/health`.

**Risks.**
- The W5500 multicast filter (above): without IPv6 multicast, no SLAAC, no mDNS.
- **Do not follow embassy's git main**: embassy-net there runs on the new "xarxa"
  stack (xarxa 0.15.0, 2026-12-03) and the wiznet driver moved with it. A future move to
  xarxa is a planned migration, not something to drift into.

**Fallback.** If the vendored driver misbehaves, drive the W5500 in its hardware TCP/IP
mode (IPv4 only) for the HTTP API; IPv6 on the LAN is a convenience, not a requirement.

### R1 result (2026-12-21, done)

Proved on the board from serial captures and from the Mac (excerpts in the README):

- **Link**: 100 Mbit/s full duplex (`PHYCFGR 0xff`) 1.5 s after the W5500 is set up,
  with the MAC the eFuse reserves for Ethernet (base MAC + 3, as ESP-IDF does).
- **DHCPv4**: the router gives back the C firmware's lease, `192.0.2.10/24`,
  gateway `192.0.2.1`, ~12 s after the stack starts.
- **IPv6**: EUI-64 link-local (`fe80::…`) and a SLAAC global address in the
  home router's `/64`, both answering `ping6`.
- **`GET /health`**: one-line JSON (status, version, git revision, stage, uptime, link
  with speed/duplex/transitions, MAC, IPv4, IPv6 addresses) over IPv4 and IPv6, in
  ~20 ms from the Mac on Wi-Fi; unknown paths answer 404.
- **Bounded waits**: a client that connects and sends nothing is dropped after 5.0 s,
  one that stops mid-request after 3 s; the W5500 driver never spins (see below); the
  link wait at start-up is capped at 10 s; the heartbeat runs throughout.
- **Cable out and back in, no reboot**: the firmware logs `link DOWN … after 568053 ms
  up` and `IPv4 address lost`, then `link UP, 100 Mbit/s Full duplex …, after 33002 ms
  down` and the same lease 12 s later; `/health` answers again with the uptime still
  running and `transitions: 2`. The SLAAC address survives the outage. (The Mac itself
  needed ~20 s more: macOS refuses a host for `net.link.ether.inet.host_down_time` =
  20 s after failed ARP attempts made during the outage.)
- **Boot without cable**: `no link after 10 s; starting the IP stack anyway`, `link
  DOWN at start-up`, heartbeat running; cable plugged 41 s later: link up, lease 12 s
  after, `/health` answers. The global IPv6 address came back only 390 s after the
  link, with the router's next unsolicited advertisement (the three Router
  Solicitations went out without a link, see below). Fixing that needs a way to restart
  smoltcp's SLAAC state on link up (none is public in smoltcp 0.13.1 / embassy-net
  0.9.1): a candidate for R2, where Thread also depends on IPv6.

**What the board taught us** (all in [w5500-driver.md](w5500-driver.md); at the time,
`vendor/embassy-net-wiznet/PATCHES.md`):

- **The MAC filter is not a problem.** With upstream's `Sn_MR = 0x84` (MFEN) the
  W5500 passes IP multicast: router advertisements arrive, `ping6 ff02::1` is answered,
  and driver counters show frames to `33:33:…` and to `01:00:5e:…` (mDNS). The datasheet
  wording is misleading; Espressif's driver records the same behaviour. The `0x04`
  change was not applied (`MacFilter::Disabled` exists if mDNS ever needs it).
- **The PHY must be configured by register.** Left to its PMODE pins, the W5500 came up
  at 10 Mbit/s half duplex where Espressif's driver gets 100 full on the same port; the
  driver now restarts the PHY in "all capable, auto-negotiation" mode.
- **Socket commands must wait for the chip** (`Sn_CR` back to 0, `SEND_OK` after a
  send), bounded at 20 ms, as Espressif does; and sockets 1–7 must give their buffer
  memory back.
- **smoltcp limits**: `SMOLTCP_IFACE_MAX_ADDR_COUNT` defaults to 2. With IPv4 + a SLAAC
  address, embassy-net's link-local no longer fits, and smoltcp *unwraps* the
  link-local when it sends a Router Solicitation: a panic. Raised to 5 (and routes to
  4, prefixes to 2) in `firmware/.cargo/config.toml`.
- **Router Solicitations**: smoltcp sends three, 0, 4 and 8 s after the stack starts,
  and never again (not on link up either). The firmware therefore starts the stack
  once the PHY reports a link (bounded at 10 s). After a boot without cable, the global
  IPv6 address waits for the router's next unsolicited advertisement.
- **SPI clock**: asking 36 MHz gives 80/3 = 26.67 MHz with esp-hal (closest rate not
  above); plenty for this use.
- **HTTP connection teardown takes 1 s on the server side.** Traced with the driver's
  `frame-trace` feature: picoserve closes first (`Connection: close`), the client closes
  at the same moment, macOS acknowledges our FIN only inside a retransmission of its
  own FIN, smoltcp drops that segment as a duplicate (RFC 793 acceptability test) and
  resends its FIN after its initial 1 s RTO. The client has its response in ~20 ms;
  only the server task stays busy, so the firmware runs 3 server tasks. A request
  arriving while all three are tearing down is refused (seen at 5 requests/s from one
  client). Fix for R6 if the API needs the throughput: let picoserve wait for the
  peer's FIN before closing (passive close), or make smoltcp take the ACK field of
  such a segment into account. smoltcp also sends a keep-alive probe right after each
  accept (picoserve sets a 30 s keep-alive); harmless.

### What R2 must know from R1

- The network is up in its own task, ~2 s after boot for the link and ~14 s for the
  lease; nothing waits for it. `net::start` returns the `Stack`, `http::start` spawns
  the server. Thread will bring a second embassy-net stack (planned in R2): the HTTP
  server binds to the W5500 stack only.
- `StackResources` holds DHCP + 3 HTTP sockets + 1 spare (`SOCKETS = 2 + TASKS`);
  raise it for any new socket, or smoltcp panics when the set is full.
- smoltcp's compile-time limits live in `firmware/.cargo/config.toml` `[env]`; Thread
  addresses on a second stack do not count against the W5500 stack's limits (separate
  interfaces), but multicast groups for Thread will.
- Logs now carry a millisecond timestamp (`defmt::timestamp!`, hardware system timer).
- Memory after R1: internal heap untouched (64 KiB free), PSRAM 2 MiB free; the
  network buffers are statics (W5500 channel 4 + 4 × 1514 B, DMA 2 × 1536 B, 3 HTTP
  tasks × 3.5 KiB).
- The W5500 driver is vendored: any upstream fix must be ported by hand; the list of
  what was taken from embassy `main` and what was not is in `PATCHES.md`. (Since R7 the
  driver is a branch of an Embassy fork, pinned by revision: [w5500-driver.md](w5500-driver.md).)
- `GET /health` is the place to add the Thread status (role, channel, dataset
  fingerprint) in R2; its JSON is written by `core::health` with host tests.

## Stage R2 — Thread through the H2 (Spinel), network formation, persistence

**Exit criterion.**
- OpenThread starts on the S3 with the H2 as RCP over UART1 at 460 800 baud, and
  becomes **leader** of a network on **channel 25** (the channel chosen from the energy
  scan done with the C firmware: noise floor ≈ −104 dBm, median −103 dBm, away from the
  Wi-Fi bursts measured on channel 23);
- the active dataset persists: after 20 consecutive hardware resets, the same network
  (dataset fingerprint unchanged) comes back as leader each time;
- the SRP server is enabled and published in the network data (`netdata` shows the
  DNS/SRP service);
- the H2 is reset by GPIO7 at start-up, its RCP version is logged (the R0 probe);
- no UART overrun in a 30-minute soak (Spinel error counters at zero).

**Building blocks.**
- `openthread` **0.5.0** (crates.io 2026-11-27, github.com/esp-rs/openthread):
  - `openthread::spinel::{UartSpinelTransport, SpinelRadio}` over an esp-hal
    `Uart<'_, Async>` (it implements `embedded_io_async` 0.7 with `unstable`);
    sequence `SpinelRadio::new` → `Radio::init` → `OpenThread::new` → `run`;
  - features `rcp`, `ftd`, `use-gcc` (OpenThread built from source by the Xtensa GCC);
  - **SRP server: features `srp-server`, `service`, `netdata-publisher` and `ecdsa`
    together.** The 2026-12-21 study saw `srp-server` fail to compile; the reason is
    that this feature does not pull in the three options OpenThread requires for it.
    Enabled together, it compiles and the final S3 image links with
    `ot::Srp::Server::Start` in it — no fork needed. The server publishes its own
    DNS/SRP entry in the network data when it starts.
  - Dataset: `set_active_dataset_tlv(&[u8])` to adopt an existing network,
    `set_active_dataset(&OperationalDataset { channel: Some(25), … })` to form one.
  - IPv6: OpenThread's own `UdpSocket`, or an embassy-net driver at the IP layer
    (feature `embassy-net-driver-channel`). Two embassy-net stacks (W5500 and Thread)
    were linked in one image on 2026-12-21.
- Settings: trait `openthread_driver::settings::Settings` (openthread-driver 0.1.0);
  esp-storage **0.11.0**, sequential-storage **8.0.2** (async; wrapped with
  embassy-embedded-hal's `BlockingAsync`).

**What we write.**
- A **buffered UART**: a task that drains UART1 into a ~2 KiB `embassy-sync` pipe, and
  a wrapper that pairs it with the TX half. The S3 UART FIFO is 128 bytes (2.8 ms at
  460 800 baud) and the Spinel driver asks for an interrupt- or DMA-buffered UART.
- The hardware reset (GPIO7/GPIO8, already in `core::rcp`) and the RCP version read
  (already in R0); the driver does neither.
- A flash-backed `Settings` over sequential-storage's key-value map, in the
  `bridge_ot` partition (0x3D4000, 64 KiB), with power-loss tests on the host.
- Safe wrappers over the SRP server's C API (host and service iteration, through
  `with_instance`).

**Risks.**
- The Spinel host path has never been shown with an **H2** RCP, nor with an MCU as the
  host (tested against an nRF52840 and an ESP32-C6 `ot_rcp`, from Linux/macOS).
- 0.5.0 has known bugs fixed only on git main (a `UdpSocket` drops a datagram that
  arrives before the previous one is read; the embassy-net driver drops bursts and
  leaks MLE traffic); main also changes the API. **Expect to pin a git revision**, as
  rs-matter-embassy already does.
- Memory: OpenThread, rs-matter, trouble and TLS together have no measured budget yet.
  PSRAM cannot hold atomics on the S3 (esp-hal #2027): anything with atomics stays in
  internal RAM.

**Fallback.** If the UART path is unreliable, drop to 230 400 baud (the RCP firmware is
rebuilt then, through the C toolchain) or use the UHCI DMA per transfer. If OpenThread
on the S3 fails outright, the escape hatch is an ESP-IDF build of OpenThread linked
through FFI — a large step back, to avoid.

**Decision (2026-12-21): the bridge forms its own Thread network, on
channel 25.** The C firmware's dataset (still in its `nvs` partition and in the backup
image) is not adopted: no imported secrets in an open-source project. Channel 25 stays,
the quietest one measured on the development site with the C firmware. The ALPSTUGA stays on the old
network, and reports to nobody, until it is commissioned again in R3–R4.

### R2 result (2026-12-21, done)

Proved on the board from serial captures and from the Mac (excerpts in the README).
Nothing secret was printed or saved: the dataset is only ever shown as its public
fields and an 8-byte SHA-256 fingerprint.

- **Spinel with the H2 works as is.** `openthread` **0.5.0** from crates.io (no git
  pin was needed for R2, since R2 uses neither its `UdpSocket` nor its embassy-net driver)
  talks to the board's RCP firmware `openthread-esp32/7101770d-a98813b` (ESP-IDF v6.0.2
  `ot_rcp`) without any change on the H2. The crate checks only that the Spinel major
  version is non-zero and that the RCP has `CAP_CONFIG_RADIO` and `CAP_MAC_RAW`. The
  handshake takes 19 ms; radio caps `0x017f`.
- **First boot, no command**: settings partition empty → hardware reset of the H2
  (reset notification 204 ms after release, version and factory EUI-64 read over raw
  Spinel) → OpenThread up 1.7 s after boot → a new dataset from
  `otDatasetCreateNewNetwork` (network key, PSKc, PAN ID, extended PAN ID and mesh-local
  prefix from mbedTLS's CTR-DRBG, seeded from the S3's TRNG) with channel 25 and the
  name `alpstuga-bridge` → **leader 8.9 s after boot** (6.8 s of MLE attach attempts,
  then "Allocate router id 8", RLOC16 `0x2000`) → **SRP server `running` on port 53536**
  0.6 s later, once the network-data publisher had published its entry. The dataset
  (106 B of TLVs) and the network info (38 B) were saved within 0.3 s.
- **Identifiers**: PAN `0x1234`, extended PAN `dead00beef00cafe`. Both differ from the
  C firmware's network, where the ALPSTUGA still lived at that point.
- **Persistence: 20 consecutive resets, same network every time.** Resets came from
  `espflash monitor` attaching (the USB-Serial/JTAG resets the chip), one 48 s capture
  each. Results:
  - **all 20** logged `active dataset restored from flash; not forming`, with
    fingerprint **`0f1e2d3c4b5a6978`**, the one formed at first boot;
  - all 20 became **leader** again, **34.8–37.1 s** after boot (median ~36.3 s), on
    channel 25, PAN `0x1234`;
  - SRP server `running` in all 20;
  - no error and no panic.

  An earlier series of 20 confirms the same for the six boots that could be decoded
  (the ELF had been rebuilt in the middle of it). The save counter kept counting through
  the other 14, which therefore ran and restored too. The partition rotates as designed:
  save #65 after both series, i.e. ~4 erases per sector so far.
- **Rejoining after a reboot takes ~36 s, by OpenThread's design.** A device whose
  saved role is router or leader first runs the *previous-role restorer*: multicast
  Link Requests about 5 s apart for ~27 s, hoping to find its old partition. Only then
  does it attach anew (~6.5 s) and, alone, become leader of a new partition (same
  dataset, new partition ID). This is what we want once the ALPSTUGA is a router of our
  network (R4): a rebooting bridge rejoins the partition the ALPSTUGA keeps alive,
  instead of forming a second one that must merge.
- **UART**: zero overruns, line errors and pipe drops over every capture (RX drained by
  a task on a priority-2 interrupt executor, FIFO interrupt at 32 bytes, 4 KiB pipe).
  **Soak: 31 minutes uninterrupted** (one capture, from boot to 1875 s):
  - leader from 36 s on, with no other role change, and 31 status lines all `leader`;
  - SRP server `running` throughout;
  - 27 630 bytes received from the H2, **0 overruns, 0 line errors, 0 pipe drops**;
  - no warning and no error; internal heap unchanged.
- **`/health`** answers with a `thread` object (role, channel, PAN ID, extended PAN ID,
  network name, fingerprint, RLOC16, partition ID, SRP server state, RCP version), over
  IPv4 (25 ms from the Mac), the global IPv6 address and the link-local one. `ping` and
  `ping6` (global and link-local): 0 % loss. The wired side of R1 is unchanged.
- **Router Solicitations after link-up: the R1 note is fixed and proven on the board.**
  Test: boot with no cable, cable plugged back in ~70 s later, the same day as the rest.
  - **One RS at the instant the PHY reports a link does not work.** Replug at 85.5 s,
    RS logged as sent, embassy-net already link-up: the global address came back at
    204.0 s, **118.5 s after the replug**, with the router's next unsolicited RA. The
    switch port does not forward yet when the PHY reports the link. The boot captures
    agree: the global address answered smoltcp's second solicitation, never its first
    one, sent at stack start.
  - **Fix (`56d2ab9`)**: three RS to `ff02::2` (hop limit 255, through an embassy-net
    ICMP socket), the first 2 s after link-up, then every 4 s (RFC 4861), stopping as
    soon as a global address shows up. smoltcp's SLAAC takes any RA.
  - **Result**: link up at 80.512 s → `Router Solicitation 1/3` at 82.513 s → global
    address at **83.013 s, 2.5 s after the replug** (0.5 s after the RS); one RS was
    enough. With the cable in at boot, the global address now arrives at 4.5 s instead
    of 6.5 s.

**What the board and the sources taught us:**

- **The crate has no flash settings and no SRP server API.** Settings are synchronous
  calls from inside OpenThread's run loop. They are served from the crate's
  `RamSettings`, whose change signal wakes a task that saves the whole list as one
  blob (`core::blob`: one record per 4 KiB sector, header written last, CRC-32,
  rotation over the 16 sectors of `bridge_ot`; host tests cut the power at every
  primitive operation of a save). A burst of changes costs one sector erase (300 ms
  settle). OpenThread rewrites its network info at every boot (frame counters jump
  ahead by a margin), so each boot costs one save. The SRP server is driven through
  `with_instance` and the C API (`otSrpServerSetEnabled`, `…GetState`, `…GetPort`).
- **There is no getter for the active dataset TLVs** either:
  `otDatasetGetActiveTlvs` through `with_instance`. The copy is wiped after it is hashed.
- **`OperationalDataset` derives `defmt::Format`**: logging it would print the network
  key. The firmware never formats it.
- **An esp-hal UART overrun is an error, not a silent drop** (`RxError::FifoOverflowed`).
  Inside the crate it becomes a radio error, and several calls of its run loop
  `unwrap_dbg!` such errors (a panic). Hence the drain task and the `Read` wrapper
  that never fails.
- **An async UART half is not `Send`**: it cannot be handed to an interrupt executor.
  The RX half is moved in blocking mode and made async inside the task.
- **MLE discovery before forming does not transmit**: OpenThread logs `Failed to send
  IPv6 UDP msg … error:Abort` for the Discovery Request with Thread still disabled, and
  the MAC abort counter does not move (the frame never reaches the radio). The beacon
  scan that follows runs but heard nothing on channel 25. So the "draw again if the PAN
  ID is already in use" check is in place, but has nothing to compare against. A clash
  of a random 16-bit PAN ID is unlikely, and the identifiers drawn here were checked by
  hand against the old network.

**Open after R2:**

- **RCP failure mid-run** is not detected: the crate does the Spinel handshake once and
  does no hardware reset. An H2 that reboots on its own goes unnoticed until a Spinel
  call times out, which may hit an `unwrap_dbg!`. A watchdog over the Spinel link
  belongs to R5's liveness work.
- **Flash writes stop the CPU** (caches off) for ~12–18 ms per save. Bytes the H2 sends
  meanwhile can overflow the UART FIFO. None was seen, since saves happen at formation,
  at each boot and at each role change.
- **Settings are stored in clear** in `bridge_ot`, like the C firmware's NVS. There is
  no flash encryption on this board.

### What R3 must know from R2

- **Memory**: `.bss` 195 KB, including OpenThread's instance (24 KB) and its mbedTLS
  heap (64 KB, `ot::sHeapRaw`) and the three HTTP tasks (52 KB). The rest of DRAM
  (~122 KB) is the main stack region. The 64 KiB reclaimed heap is still untouched. BLE
  (esp-radio) will need internal heap: plan where it comes from.
- **One executor for OpenThread**: `OpenThread` is neither `Send` nor `Sync`; every
  call activates a global instance state. Never call an `OpenThread` method from inside
  `with_instance` or from the settings callbacks. Only the UART drain runs elsewhere
  (interrupt executor, priority 2).
- **`ot.wait_changed()` has a single waker**: only the monitor task in `thread.rs` may
  use it. Read `thread::snapshot()` instead.
- **SRP server**: enabled at boot, `running` on port 53536 once leader. OpenThread
  saves its port (`SrpServerInfo`) only after the first registration, then switches
  ports at each restart so that clients re-register (`SRP_SERVER_PORT_SWITCH`, on by
  default). R4 must check that the ALPSTUGA re-registers after a bridge reboot. Hosts
  and services are not persisted.
- **Settings blob**: ~152 B today (dataset + network info), 2 KiB RAM buffer, 4080 B
  max per record. R4's fabric goes in `bridge_kv`, not here.
- **The H2's reset and boot lines** are held by `thread::run` (`Output`s kept alive):
  a later RCP update or watchdog reset should borrow them from there.

## Stage R3 — BLE central, BTP, PASE with the ALPSTUGA

**Exit criterion.** With the ALPSTUGA in commissioning mode:
- the bridge finds its advertisement (Matter service data `0xFFF6`, discriminator from
  its setup code), connects, and opens a BTP session (handshake, MTU and window agreed);
- PASE completes with the setup passcode (`PASE session established`), within a bounded
  time, and the bridge reads one attribute over it (e.g. Basic Information
  `VendorName`); the time spent in PBKDF2 and in SPAKE2+ is logged;
- a failed attempt (wrong passcode, device out of range, lost indication) ends in a
  clean error and BLE is released, never a hang.

**Building blocks** (resolved and type-checked for the S3 on 2026-12-21):
- esp-radio **1.0.0-rc.0** (crates.io 2026-12-10), features `ble` and `unstable`;
- trouble-host **0.8.0** (2026-08-25) on bt-hci **0.10.1**, with features
  `central`, `gatt`, `default-packet-pool-mtu-255` and
  `gatt-client-notification-max-subscribers-2`;
- **two bt-hci versions are unavoidable** today: esp-radio's `ble` feature still pulls
  bt-hci 0.9.0, but it also implements `bt_hci_transport::Transport`, which bt-hci ≥ 0.10
  re-exports, so trouble 0.8 talks to it directly. rs-matter-embassy (2026-12-17) ships
  exactly this combination (as a peripheral);
- rs-matter (BTP with an initiator role, `Btp::set_initiator`, #507; PASE initiator
  `Exchange::establish_pase(…, Address::Btp(addr), passcode)`; setup-code parsing in
  rs-matter-pairing), **pinned to a git revision of main** (see R5).

**What we write.**
- **A trouble central that drives rs-matter's `Btp`.** There is no backend trait: the
  contract is the concrete `Btp` (`process_outgoing` → write to characteristic C1,
  `process_incoming` ← each indication on C2, `wait_outgoing`, `wait_timeout`). The
  desktop BlueZ central is ~280 lines; a trouble one is estimated at 200–250 lines:
  scan and filter on the service data (rs-matter's `AdvData::matches` is reusable),
  connect, `GattClient::new`, find service `0xFFF6` and C1/C2, write the handshake to C1
  first, then subscribe to C2, passing the negotiated ATT MTU to `Btp`.
- **Three trouble pitfalls, found by reading its source** (≈ 15 lines of care):
  - `subscribe()` writes the CCCD before it creates its listener, and the pub-sub
    channel drops messages that have no subscriber: the BTP handshake response, which
    arrives right after the CCCD write, would be lost. Call `listen(&c2)` before
    `subscribe(&c2, true)`, with two notification subscribers enabled.
  - Indications are not confirmed automatically: `confirm_indication()` after each
    `process_incoming`.
  - The queue holds one message and BTP has no retransmission: a lost indication kills
    the session, so confirm only after consuming.
- **MTU negotiated by the peer.** The ALPSTUGA exchanges the ATT MTU first (the C
  firmware had to treat CHIP's `EALREADY` as success). trouble #619 is still open, but
  0.8.0 skips its own MTU request when the exchange already happened and gives up after
  30 s; call `GattClient::new` right after connecting, and retry the connection on
  timeout.
- ~50 lines of glue to run `Btp` beside UDP in rs-matter (`ChainedNetwork`).

**Risks.** The highest of the plan, with R4: no Rust Matter controller has ever
commissioned a device over BLE from a microcontroller. PASE speed is unmeasured: in
software, SPAKE2+ should take a few hundred milliseconds on the S3, and PBKDF2 depends on
the device's iteration count (CHIP's default is 1 000; up to 100 000 is allowed, which
would take seconds — the S3's SHA accelerator can be plugged in through rs-matter's
`Crypto` trait if needed).

**Fallback (keeps the project moving).** Commission with another tool, then take over
by IP: either the C firmware (its image is kept) or `chip-tool` on a Mac, both putting
the ALPSTUGA on **our** Thread network, followed by an Enhanced Commissioning Window and
an IP commissioning by the bridge (rs-matter's commissioner over UDP). The BLE path
stays the target for parity.

**Decision (2026-12-21): the ALPSTUGA is factory-reset (long press, ~10 s)
when R3 needs it**. The reset removes it from the C firmware's fabric; from then on, until
R4 is done, it reports to nobody.

### R3 result (2026-12-21, done)

Proved on the board with the ALPSTUGA (IKEA VID `0x117C`, PID `0x3001`), right after
its factory reset, from clean builds (`ae92bf0`, ELF frozen before the series). The
setup code was an 11-digit manual code in a mode-600 file outside the repository; it
appears in no capture (`tools/console.py --check`: 0 occurrences in every capture).

- **Exit criterion met, in 1.9 s per attempt** (three successes, identical figures):
  - advertisement found 22–41 ms into the scan (discriminator 3980, −40 dBm; the
    manual code gives 4 bits, so the scan also filters on vendor and product);
  - connected in 27–157 ms; the GATT client then reads ATT MTU **247** (the peer
    exchanged it; trouble answered, no `EALREADY`-like trouble);
  - Matter service: C1 handle 23, C2 handle 25, CCCD 26;
  - BTP handshake: request version 4, MTU 247, window 6 → response **200 ms** later
    (sent on the CCCD write): version 4, **segment 244 B, window 5**;
  - **PASE established in 1002–1052 ms**: PBKDF2 **160 ms** (1 000 iterations, 32-byte
    salt), SPAKE2+ and message handling **447 ms** of CPU, longest single blocking step
    **306 ms**;
  - `VendorName` read over PASE in 100 ms: **"IKEA of Sweden"**;
  - disconnection awaited, BLE released.
- **Every failure path ended clean, and the next attempt worked without a reboot**
  (eight attempts in one boot, one commissioning window):
  - wrong passcode (same discriminator, derived by the tool) → rs-matter logs
    `PASE: cB verification failed` → `pase_refused` in 0.9 s;
  - indication #2 dropped on purpose (`drop=2`, 132 B) → `pase_timeout` after 30.4 s
    (rs-matter's receive timeout over BTP), link released;
  - device silent after the handshake (it sent nothing for 30 s, 30 s after the wrong
    passcode) → `pase_timeout`, released; the next attempt, 60 s later, succeeded;
  - `abort` during the BTP handshake → released 3 ms later; `abort` during a scan;
  - no device (CHIP's public test code) → `not_found`;
  - connection refused → three tries, `connect_timeout` (the bug below).
- **Memory**: `.bss` **169.6 KB** (R2: 195 KB), main stack **110.6 KB** (R2: ~72 KB),
  peak stack use 13.5 KB with PASE. Internal heap: 65 536 B → **32 284 B** free once
  the BLE controller is up, stable over eight attempts. PSRAM: `Matter` 26.7 KB,
  `Btp` 4.5 KB, each attempt's future ~9 KB (freed after it). App image 967 KB.
- **Non-regression**: leader of the same network all along (fingerprint
  `0f1e2d3c4b5a6978`, never reformed), SRP `running` on port 53536, UART 0 overruns,
  `/health` 200 in IPv4 with the new `pairing` object, Ethernet unchanged.

**What the board and the sources taught us:**

- **rs-matter 0.5.1 from crates.io is enough** (no git pin): `Btp` with
  `set_initiator`, `establish_pase`, generated IM clients. `main` has moved to
  embassy-sync 0.9, which would break our version alignment. Features: no defaults,
  `defmt` + `rustcrypto` (pure Rust; the `mbedtls` backend would clash with
  OpenThread's mbedTLS). No `alloc` needed.
- **trouble 0.8 confirms indications itself** (the host sends `ATT_HANDLE_VALUE_CFM`
  on receipt): the plan's `confirm_indication()` would send a spurious confirmation.
  The pitfall that is real is the listener: `listen(&c2)` first, then write the CCCD
  (`0x0002`) by handle; `subscribe()` would lose the handshake response. The
  notification queue (default 1, drops the oldest) is set to 8, above the BTP window.
- **esp-radio's `max_connections` is the controller's `ble_max_act`** (activity slots
  for scanning, initiating and links). With 1, LE Create Connection failed at once with
  HCI *Memory Capacity Exceeded*. 3 works; it costs 1.7 KB more internal heap.
- **The freeze after captures was a main-stack overflow.** picoserve moves the response
  by value through many generic layers: the inline 1.5 KB `/health` body gave the
  handler a **26.5 KB stack frame** and cost **~61 KB of stack per request**. R2 got by
  with ~6.7 KB to spare out of 72 KB; R3's statics shrank the stack to 51 KB and the
  first `/health` hit esp-hal's stack guard → panic → halt (no network, no logs, then
  a USB port the Mac could not open: replug). Fix: the body is a PSRAM `Vec` (frame
  3.6 KB, ~1.2 KB per request), which also shrank the HTTP task futures (stack back to
  110 KB). Each pairing attempt's future is boxed in PSRAM. The stack is painted at
  boot and the heartbeat reports its low-water mark. `objdump -d … | grep entry`
  gives every function's frame size: check it when a generic type grows.
- **A panic now reboots** after 2 s (esp-backtrace `custom-halt`), backtrace first:
  a bridge left alone recovers instead of halting for good. Proved with the `panic`
  console command (`rst:0x3 RTC_SW_SYS_RST`).
- **The console**: esp-hal's USB-Serial/JTAG driver in blocking mode, polled every
  10 ms, no interrupt handler; it coexists with esp-println's logging. espflash cannot
  send input without a terminal and only opens real USB ports, hence
  `tools/console.py`.
- **Timing is measured, not hooked**: PBKDF2 through a `Crypto` decorator that only
  wraps `pbkdf()`; SPAKE2+ as the CPU time spent inside the PASE future's polls minus
  PBKDF2.

### What R4 must know from R3

- **The ALPSTUGA is factory-reset and commissioned to nothing.** Its 15-minute window
  has closed: R4 needs a short press on
  the round system button (or a USB-C power cycle) to reopen it. Three failed PASE
  attempts were spent in that window (wrong code, silent device, dropped indication).
- **The setup code is a manual code** (short discriminator): keep `vendor=0x117C
  product=0x3001`, or use the QR payload.
- **PASE blocks the thread-mode executor** up to 306 ms at once (OpenThread and HTTP
  wait meanwhile; the UART drain runs on its interrupt executor). R4 adds attestation
  (ECDSA verifications) and CASE (Sigma, ECDH): measure again, and consider running
  Matter's crypto on the second core if the blocking grows.
- **Sessions**: rs-matter removes a failed PASE session itself (`Removing session with
  ID …`), but successful ones stay in the table after the BLE link goes down (session
  IDs reached 11). R4 continues on the PASE session, so it must keep the link up from
  PASE to `AddNOC` and the Thread credentials, then close it.
- **Reuse**: one BLE stack for the whole run (esp-radio's controller teardown is
  `todo!()`), one `Matter`, one `Btp` (`reset()` between attempts). trouble logs
  `connection ConnHandle(1) not found` once after each successful read (a last send
  after the disconnect request): harmless.
- **Memory headroom**: 32 KB internal heap, ~97 KB of stack never used, 2 MB PSRAM.
  Keep large objects and futures in PSRAM.
- **R4's commissioning flow lives in rs-matter-onboard** (`Commissioner::commission`
  over PASE, `complete_via_case`), with the fabric to persist in `bridge_kv`. CASE goes
  over Thread, i.e. rs-matter over OpenThread UDP sockets, plus resolving the
  ALPSTUGA's operational service through our SRP server.

## Stage R4 — finishing commissioning: attestation, fabric, Thread credentials, CASE

**Exit criterion.**
- Attestation: the ALPSTUGA's DAC → PAI → PAA chain verifies against a **production PAA
  store** (the 74 PAA certificates of the DCL, fetched by the C project's
  `fetch_paa_dcl.py`), the Certification Declaration verifies against the CSA keys, and
  the attestation signature over the elements and the session challenge verifies with
  the DAC key; VID/PID are consistent; a test certificate is refused;
- the bridge issues a NOC from **its own fabric CA**, persisted in `bridge_kv`;
- NetworkCommissioning: `AddOrUpdateThreadNetwork` with our dataset, `ConnectNetwork`;
  the ALPSTUGA joins (router or child table shows it);
- operational discovery on the mesh (below), then a **CASE** session over Thread;
- `CommissioningComplete` succeeds; after a bridge reboot, CASE comes back without
  re-commissioning.

**Building blocks.**
- rs-matter-onboard: Pase → ArmFailSafe → DeviceAttestation → CsrRequest →
  AddTrustedRootCertificate → AddNoc → FindOperational (CASE) → CommissioningComplete.
  The PASE session stays open after `commission_over_pase`, which is where the Thread
  step goes. ICAC is optional (`NocGenerator::create` with no ICAC: RCAC-direct). The
  root CA key comes out of `RcacGenerator` as raw bytes; persisting it is ours.
- Generated cluster clients (`OperationalCredentialsClient`,
  `NetworkCommissioningClient`, `GeneralCommissioningClient`) for the steps onboard
  leaves out.
- **rs-matter-cert already holds most of an attestation verifier** (no alloc, `der`
  0.8): X.509 parsing of DAC/PAI/PAA (keys, SKID/AKID, VID/PID, validity), a PAA trust
  store built from `include_bytes!`, Certification Declaration (CMS) parsing and
  signature verification against the CSA keys.

**What we write.**
- **The attestation verifier, completed**: X.509 signature checks along DAC ← PAI ← PAA
  (rs-matter-cert keeps the to-be-signed bytes private, so we slice them with `der`),
  decoding the AttestationElements, the nonce check, the signature over
  elements ‖ challenge, VID/PID cross-checks. 250–400 lines, fuzzed on the host. The
  RustCrypto alternative (x509-cert 0.3.2, cms 0.3.0-rc) needs `alloc` and drags a
  second `der`.
- **A time source** for certificate validity: the S3 has no RTC. SNTP over the Ethernet
  link (R1), or validity checks skipped with an explicit log until time is known.
- The steps onboard leaves out: `SetRegulatoryConfig`, `AddOrUpdateThreadNetwork`,
  `ConnectNetwork` (~120 lines with the attestation hook).
- **Operational discovery.** rs-matter resolves peers through a registered "mDNS
  responder" hook (`try_deposit_mdns_resolve`); its multicast mDNS is useless on a
  Thread mesh. Two ways, in order:
  1. **From our own SRP server** (enabled in R2): the ALPSTUGA registers `_matter._tcp`
     and its addresses with it; we feed rs-matter's resolver from the SRP host table.
     This is the path the Matter specification expects, and the one the ALPSTUGA itself
     will use to find the bridge (R5).
  2. Fallback: ping `ff03::1` with `openthread::ping`, try CASE on port 5540 with each
     replying address (only the right node completes Sigma1), and persist its
     mesh-local EID, stable on that network.
- Persistence of the fabric (root key, NOC chain, IPK) in `bridge_kv`.

**Risks.** Software P-256 on the S3 (no ECC accelerator; CHIP took 1.8 s per CASE) to
be measured. The SRP server links but has not run on hardware yet.

**Decision (2026-12-21): a device whose attestation cannot be proven is
refused**, as the C firmware and the Matter specification do. There is no "warn and
continue" mode: if the verifier is not ready, commissioning waits for it (completing
and fuzzing it on the host is part of R4).

**Decision (2026-12-21): a new fabric of the bridge's own**, generated at
first boot and stored in flash; the ALPSTUGA is commissioned from scratch. The C
firmware's fabric is not imported: it used CHIP's *test* operational credentials issuer
(CA key pair readable in its NVS, public IPK, CA valid until 2030), which has no place
in a project meant for others.

### R4 result (2026-12-21, done)

Proved on the board with the ALPSTUGA (factory-reset in R3, commissioned to nothing),
from the clean build `acd4029` (`/health` `git acd40295ae`, ELF frozen before the
series). One short press on its round button opened the window; commissioning succeeded
**on the first attempt**. The setup code appears in no capture
(`tools/console.py --check`: 0 everywhere).

- **Exit criterion met, ~8.7 s from advertisement to CommissioningComplete:**
  - advertisement after 52 s of scan (discriminator 3980, −55 dBm);
  - PASE in 952 ms (PBKDF2 161 ms, SPAKE2+ 448 ms of CPU, longest step 307 ms);
  - attestation data in 1.1 s after ArmFailSafe: DAC 481 B, PAI 494 B, elements 277 B;
  - **attestation VERIFIED in 660 ms.** The chain is DAC (vendor 0x117C, product 0x3001)
    ← PAI ← **PAA #11, IKEA of Sweden Matter PAA G1** (SKID 6B318CFC…). The CD is
    **official** (type 2), certificate id `CSA2602MMAT49502-24`. Nonce and challenge
    were checked. Each of the four ECDSA verifications took 80–81 ms, and the
    non-crypto checks 5 ms;
  - NOCSR verified with the DAC key; **NOC issued** by the bridge's root: node 2,
    259 B; AddNOC OK, our fabric is index 1 on the device;
  - AddOrUpdateThreadNetwork OK (network index 0, dataset `0f1e2d3c4b5a6978`). The
    device announces concurrent BLE + Thread, and **ConnectNetwork answered Success
    after 1149 ms over BLE**;
  - **joined 1196 ms after ConnectNetwork: RLOC16 `0x2001`**, ext address
    `1a2b3c4d5e6f7081`, a child of the bridge;
  - **SRP registration seen 2 s later** in our server: host
    `1A2B3C4D5E6F7081.default.service.arpa.`, ML-EID
    `fdde:ad00:beef:0:5b14:3157:7e92:d0b9`, `FEDCBA9876543210-0000000000000002._matter._tcp`
    port 5540 (plus its `_matterc._udp`), SII 800 ms, SAI 2000 ms, SAT 4000 ms;
  - **CASE established in 842 ms** (558 ms of CPU, longest blocking step 479 ms);
  - **CommissioningComplete OK over CASE in 94 ms**; device record saved.
- **CASE back after a bridge reset, without commissioning again.** The fabric reloaded
  in 3 ms and the bridge was leader 31 s after boot. SRP was still empty, so CASE used
  the **stored address**: established in 3296 ms (first round, first attempt), then
  `VendorName` read **over CASE** in 59 ms ("IKEA of Sweden"). The ALPSTUGA was back in
  the neighbour table as child `0x2001` and re-registered with our SRP server within
  ~40 s of the reboot.
- **CPU blocking.** Over the whole PASE phase: 1086 ms of CPU, longest step 407 ms.
  CASE: 557–561 ms of CPU, longest step 477–479 ms (software P-256). During
  commissioning, **UART overruns stayed at 0** (52 KB received from the H2) and Thread
  and HTTP kept running. The second core was not needed.
- **Memory**: internal heap 32 252 B free throughout (= R3); peak main-stack use
  **27.7 KB** of 103 KB (R3: 13.5 KB); PSRAM ~2.05 MB free; `.bss` 175.8 KB.
- **`/health` after commissioning**:

  ```json
  "commissioning":{"stage":"done","failure":null,"fabric":{"fabric_id":"0123456789ABCDEF","compressed_fabric_id":"FEDCBA9876543210","node_id":"0000000000000001","fabric_index":1},"device":{"node_id":"0000000000000002","vendor_id":4476,"product_id":12289,"address":"fdde:ad00:beef:0:5b14:3157:7e92:d0b9","rloc16":"0x2001"},"attestation":"verified","case":"established","case_sessions":2,"attestation_ms":1761,"join_ms":1196,"case_ms":855,"case_cpu_ms":557,"case_block_ms":477}
  ```

**Before the device (same build, no gesture):**
- **The verifier**: 99 core tests in all. They cover connectedhomeip's test chain
  (accepted by the test policy, refused by the production policy), every refusal path,
  4000 random bit flips, every truncation and random garbage, and the 74-PAA store
  (each PAA parses and its self-signature verifies, and the IKEA PAA's SHA-256 is
  checked).
- **Two facts about the PAA and CD material:**
  - connectedhomeip's example CD is signed by a **production** CSA key (FE:34:3F:95…)
    but is "development and test", so the type check is what refuses it;
  - one DCL PAA (NXP, `9797A42F…`) has explicit NULL algorithm parameters.
- **The fabric**: generated in **774 ms** at first boot (after an erase of `bridge_kv`
  from the Mac; see README), 3 keys / 1263 B, reloaded in 3 ms.
- **SNTP**: answers 15–16 s after boot.
- **UDP self-test** (`udp-test`): 0 ms round trip to our own ML-EID.

**Not done (not needed for the exit criterion):** the plan's fallback discovery (ping
`ff03::1`, CASE on each replying address); `otIp6SetReceiveFilterEnabled`; rs-matter's
RTC from SNTP.

**Re-running a commissioning** (start the capture first, then the short press):

```bash
tools/console.py --port /dev/cu.usbmodem101 --elf <frozen ELF> \
    --secret-file ~/.config/alpstuga-bridge/setup-code \
    --step "pair mode=commission vendor=0x117C product=0x3001 scan=1800" \
    --step "until=commission: DONE|commission: phase 2 failed|pairing: failed" \
    --duration 2400 --out commission.log
tools/console.py --port /dev/cu.usbmodem101 --elf <same ELF> --reset \
    --step "until=CASE BACK|CASE round 3" --duration 360 --out reboot.log
tools/console.py --check --secret-file ~/.config/alpstuga-bridge/setup-code *.log
```

### What R5 must know from R4

- **The ALPSTUGA is commissioned to the bridge's fabric** (`0x0123456789ABCDEF`, node
  2), on our Thread network as child `0x2001`. Erasing `bridge_kv` would orphan it: it
  would then need a factory reset.
- **rs-matter runs on Thread only while the pairing task is idle with a device on
  record** (`operational()` in `pairing.rs`: `Matter::run` on the UDP socket, plus the
  CASE keeper). The future is boxed in PSRAM. Subscriptions go there.
- **Two quirks to fix in R5:**
  - **Every console request drops `operational()`**, and its restart redoes CASE. A
    `neighbours` diagnostic re-established CASE (846 ms). The CASE session itself
    survives in `Matter`, so the keeper should reuse an Active session instead of
    removing it;
  - **likewise, right after commissioning** the keeper redid the CASE that
    CommissioningComplete had just used (`case_sessions` 2).
- **The ALPSTUGA's MRP parameters** (TXT): SII 800 ms, SAI 2000 ms, SAT 4000 ms. Pass
  them to CASE, as now.
- **After a bridge reboot**, SRP was empty for ~40 s, and the stored address
  reconnected. Keep the record updated when SRP shows a new address. The SRP server
  port moved from 53536 to 53537 across that reboot; the device followed.
- **The UDP queue** holds 4 datagrams (PSRAM); drops are counted (`OtUdp::dropped`,
  0 so far). Subscription reports arrive unsolicited: watch it.
- **Blocking**: CASE's longest step is 479 ms, with no UART overrun. Resubscription
  after a CASE loss costs the same.

## Stage R5 — subscription, automatic resubscription, measurement store

**Exit criterion.** One subscription, then the three failure cases the C firmware
proved, each from a capture:
- (a) bridge reboot: the subscription is back within ~1 minute;
- (b) ALPSTUGA power cut, 30 s and 10 min: values marked stale after max interval
  + 30 s, subscription declared lost after the liveness timeout, resubscribed alone
  when the device returns;
- (c) bridge boots with the ALPSTUGA absent: retries with backoff, never gives up, and
  subscribes when it appears;
- a 30-minute soak with stable heap figures.

**Rules to reproduce** (measured on the real device with the C firmware):
- **one** subscription grouping the endpoint-1 attributes: `MeasuredValue` of
  Temperature (0x0402), Relative Humidity (0x0405), CO₂ (0x040D), PM2.5 (0x042A), the
  Air Quality attribute (0x005B), and the `MeasurementUnit` of CO₂ and PM2.5;
- requested intervals **60–180 s**; liveness timeout measured at **253 s**;
- **units are read from the device** (`MeasurementUnit`), never assumed;
- a value is **stale** when nothing confirmed it — a report containing it, or the empty
  keep-alive report of a live subscription — for the negotiated max interval + 30 s
  (**210 s**); the empty keep-alive must count as a confirmation;
- resubscribe with backoff **capped at 5 min**, **never** give up;
- **start-up values are discarded**: the first report after the device restarts is off
  (+1.1 °C, 821 ppm then 476 ppm a minute later); a full report that carries
  `MeasurementUnit` outside the initial priming means the device restarted, and starts
  a new one-minute warm-up;
- the ALPSTUGA resumes subscriptions **itself** after a restart, by opening CASE
  towards the controller (with session resumption, `Sigma2Resume`): the bridge must
  answer CASE as a responder and be resolvable as `_matter._tcp` on the mesh, or it
  falls back on its own, slower, resubscription.

**Building blocks.** rs-matter's IM client: `exchange.subscribe_with(…)` returns a
priming chunk, completed until `SubscribeOutcome::Established { subscription_id,
max_int }`; later reports arrive on exchanges the device opens and go to a
`ReportDataHandler`, installed with `InteractionModel::new_with_reports`
(reference: rs-matter's `tests/im/client_subscribes.rs`). Since issue #725
(2026-12-21), `MatterStack` freezes the report handler, so the bridge assembles its own
`InteractionModel`; the fix rs-matter's maintainer accepted that day is not merged yet. Issue
#721 (a controller's receive slot deadlocks and drops subscriptions) is fixed by #723 on
main (2026-12-20), not in 0.5.1: **pin a git revision of rs-matter main**.

**What we write** (~200 lines of firmware glue, plus the logic in `core/` first, as
host-tested state machines — the C equivalents were 600+ lines with 125 host checks):
- a liveness watchdog at the negotiated max interval plus a retransmission margin;
- resubscription with capped backoff: drop the CASE session for the peer, CASE again
  through the resolver of R4, `SubscribeRequest` with `KeepSubscriptions = false`;
- the store with its staleness and warm-up rules;
- publishing the bridge's own `_matter._tcp` on the mesh (a host entry in our SRP
  server) so the ALPSTUGA can resume by itself — to verify against the device.

**Fallback.** Polling reads every 60 s instead of a subscription: simpler, more radio
traffic, no keep-alive subtleties.

## Stage R6 — the measurement API

**Exit criterion.** From the Mac:
- `GET /api/v1/measurements` returns the latest value of each quantity with its unit,
  age, staleness and the subscription state, in JSON;
- `GET /metrics` returns the Prometheus text format (`alpstuga_co2_ppm`,
  `alpstuga_pm25_ugm3`, `alpstuga_temperature_celsius`,
  `alpstuga_relative_humidity_percent`, `alpstuga_air_quality`, plus
  `alpstuga_up`, `alpstuga_subscription_established`, `alpstuga_bridge_uptime_seconds`),
  scraped by a real Prometheus for an hour without error;
- stale values are omitted from `/metrics` (never exported as if fresh) and flagged in
  JSON.

**Building blocks.** picoserve (R1). **What we write.** The two encoders, in `core/`
with tests (the Prometheus exposition format is easy to get subtly wrong: escaping,
`# HELP`/`# TYPE`, no duplicate series).

**Risk.** Low. **Fallback.** None needed.

### R5 and R6 result (2026-12-21, done)

R5 and R6 combine R4 with the host-only core modules (`store`, `subscription`,
`api_json`, `prometheus`) and the CI. Every
capture below is from the clean build `9d9981ab0b` (`/health`: stage R6, Thread
fingerprint `0f1e2d3c4b5a6978`, fabric `0123456789ABCDEF`, the ALPSTUGA as node 2).
Core host tests: 154 (R4's 99, the core modules' 49, and 6 for `core::report`).

**What was written:**
- `firmware/src/subscribe.rs`, the driver of `core::subscription` inside R4's
  operational session:
  - CASE through R4's resolver (`commission::reconnect`); a CASE session already on
    record is reused (the one CommissioningComplete used, or one the device opened);
  - `subscribe_with` on the 7 endpoint-1 paths, 60–180 s, `KeepSubscriptions = false`,
    priming applied to `core::store`;
  - the one timer (liveness, backoff, attempt timeout), staleness transitions logged
    once a second, a status line every minute.
- **A responder next to rs-matter's transport**, with 3 accept loops: rs-matter 0.5.1
  has one receive slot (issue #721), so nothing is ever awaited while a received
  message is held. Two handlers, chained:
  - **reports** of the subscription: store updated synchronously, `StatusResponse`,
    and `InvalidSubscription` for a subscription that is not ours;
  - **CASE** (`SecureChannel`), so the device can open a session towards us.

  No `InteractionModel` and no data model: the bridge serves nothing, it only receives.
  rs-matter stays at 0.5.1 from crates.io: #721 is avoided without the git revision.
- **`firmware/src/advertise.rs`: the bridge's own `_matter._tcp`.** OpenThread's SRP
  client registers `FEDCBA9876543210-0000000000000001._matter._tcp` (sub-type `_I<CFID>`,
  port 5540, no TXT: rs-matter uses the default MRP intervals) with our own SRP server.
  The DNS-SD server answers the device from that server's table. New features:
  `srp-client`, `dnssd-server`.
- `core::report`: a TLV attribute value to the store's `RawValue` (6 tests).
- **R6:** `GET /api/v1/measurements` and `GET /metrics`, rendered straight into PSRAM
  from a snapshot taken under one blocking mutex (`firmware/src/measure.rs`).
- **R4's two quirks are fixed:** a console diagnostic no longer drops the operational
  session, and the CASE session CommissioningComplete used is reused.

**Proved on the board:**
- **Subscription:** established **5.5 s after boot**: CASE 920 ms (558 ms of CPU,
  longest blocking step 478 ms), subscribe 154 ms, one priming chunk, max interval
  180 s. The device then reports **every ~60 s**, and no report was ever empty: every
  report confirms all values (notes-r5-r6-core.md, choice 1), as the C firmware found.
- **Units** are read from the device: `ppm`, `ug/m3`.
- **Warm-up:** during the 60 s after the establishment, the JSON shows the priming
  values with `warming_up: true` and `/metrics` holds them back; they are exported
  from 65 s on.
- **Soak:** 35 min of serial capture (uptime 320 → 2416 s, 420 heartbeats). No warning.
  Internal heap 32 252 B and PSRAM 2 044 976 B on every heartbeat. Main stack peak
  21.7 KB of 100.8 KB, constant (22.1 KB during R5(c)'s failing CASE rounds). Subscription established once and lost 0 times; 0 UDP
  drops; the last report was always under 59 s old.
- **Scrape loop** every 15 s with a strict text-format parser (`promtool` is not
  installed on the Mac), checking HELP/TYPE order, duplicates, values, content types,
  the uptime and JSON/metrics consistency:
  - soak: 179 scrapes over 44 min, 0 failures;
  - across R5(b): 161 scrapes, 0 failures;
  - across R5(c): 51 scrapes over 13 min, 0 failures (35 with `alpstuga_up 0` while the
    device was away).

  `/metrics` is 1351–1353 B (limit 1536), the JSON 623–638 B (limit 1024).
- **R5(a), bridge reset with the subscription live:** back **5.45 s after boot** (CASE
  890 ms from the stored address, subscribe 174 ms, new subscription). The device sent
  nothing for the old subscription: `KeepSubscriptions = false` replaced it.
- **R5(b), ALPSTUGA unplugged 30 s:** the device resumed the subscription **by itself**,
  ~95 s after the replug:
  - it resolved the bridge through our DNS-SD server (counter `ResolvedBySrp` 0 → 1);
  - it opened CASE to the bridge;
  - it sent a report of **our existing subscription ID** carrying `MeasurementUnit`.

  The bridge logged the device restart and restarted the warm-up (`/metrics` had no
  values from 616 to 676 s). It never declared the subscription lost, and nothing went
  stale: the outage stayed under 210 s.
- **R5(b), ALPSTUGA unplugged 10 min:**
  - all 5 values **stale at 210.0 s** after the last report;
  - subscription **lost at 252.5 s** (liveness 180 + 73 s), session dropped, `/metrics`
    `alpstuga_up 0` with no values;
  - CASE retried with randomized backoff (3.1, 6.1, 13.9, 24.3, 44.0, 97.3 s, doubling
    to the 5 min cap), each round 3 tries of 16.3 s (MRP gives up);
  - after the replug, the device resolved the bridge again (counter → 2) and opened
    CASE to us. Our next retry, ~76 s after the replug, **reused that session** and
    subscribed in 188 ms.
- **R5(c), bridge booting with the ALPSTUGA unplugged:**
  - Thread attached in 34 s (R2's known delay when no other node is around, 2 s when
    the device is present);
  - CASE retried from the stored address (SRP is empty after a reboot), each round 3
    tries of 10.2 s (default MRP timings with no TXT);
  - backoff 7.6, 15.9, 34.6, 71.0, 126.3 s, never giving up;
  - after the replug, the retry at 514 s got CASE on its third try (4.7 s, the device
    still booting) and **subscribed at 544 s**.

**Two observations about the device, not proved:**
- **Temperature after a device boot reads high, longer than the 60 s warm-up.** With
  the device left in place, the first exported values were +0.24 °C (10-min unplug) and
  +0.45 °C (R5(c)) above the value before the unplug. After R5(c) it fell back within
  about 2 minutes (19.14, 18.75, 18.60 °C, against 18.69 °C before). After the 30 s unplug it was +1.3 °C, but the device may have been moved
  then: **unconfirmed**. CO₂ also starts high (609 ppm against 523;
  648 against 625). The 60 s warm-up comes from the C firmware's measurements; a longer
  one for temperature, or for all values, needs a dedicated measurement first.
- **The device resumes by itself when it still holds its subscription** (30 s outage).
  After the 10 min outage, it opened CASE but our retry came first; after a bridge
  reboot, a resumed report would carry a subscription the bridge no longer knows, and
  it would be answered `InvalidSubscription` (not seen in the captures).

**Not done or not proved:**
- **A real Prometheus scraping for an hour** (R6 criterion): at R6, replaced by the strict
  parser over 44 min plus the R5 captures (`promtool` was not installed then). Done
  afterwards, during R7: a real Prometheus scraped the bridge for 61 minutes, and the
  few failed scrapes match bridge restarts caused by reflashing during development
  (see "R6's open point closed" below). That run was judged sufficient; no
  uninterrupted hour was recorded.
- **The bridge staying idle with no stored device:** proving it would mean erasing
  `bridge_kv`, which would orphan the ALPSTUGA. The code path is R4's (no device → no
  operational session), and the endpoints were seen in the empty state (state `idle`,
  `alpstuga_up 0`) on the R6-only build before R5 ran.
- **`REPORTS_DROPPED`** (the driver's report queue full) and the `InvalidSubscription`
  answer never triggered.

### What R7 must know from R5 and R6

- **CI:** `.github/workflows/ci.yml` had not run on GitHub yet. Core clippy
  `-D warnings` is clean (two collapsible `if`s in R4's attestation were fixed).
- **OpenThread features grew** (`srp-client`, `dnssd-server`): the bridge's own SRP key
  and client state are now in the `bridge_ot` blob.
- **`commission::case_connect` removes every session with the peer before CASE.** The
  driver avoids it by reusing a session on record, but a forced CASE (after a subscribe
  failure) still drops a session the device opened.
- **`commission::reconnect` reads `VendorName` after every CASE**: one extra exchange
  per resubscription, harmless.
- **Backoff and the device's return can miss each other** by up to the 5 min cap. The
  device's own resumption covers short outages; for long ones a retry on "device
  seen again" (SRP registration, child table) would cut the wait.
- **Every boot logs `another network on channel 25 uses our PAN ID 0x1234`** (R2's
  check). It appears with the ALPSTUGA on our network, so it is probably our own child
  answering the scan (see troubleshooting.md).
- picoserve answers `HTTP/1.1 200` with an empty reason phrase; curl and Python accept
  it.

## Stage R7 — open-source release

- **Docs**: README with photos and wiring, architecture notes, a troubleshooting guide
  from the R1–R6 captures.
- **CI** (GitHub Actions): host tests of `core/`, `cargo clippy` and a firmware build
  with the espup toolchain; no hardware in CI.
- **Demo**: a short recording of commissioning and `curl /metrics`.

### R7 result (published 2026-12-22)

- **Docs for strangers:** the README is now a quick start from zero (hardware, toolchain,
  build, flash, first boot, commissioning, endpoints, Prometheus, Home Assistant,
  limits). New pages: [architecture.md](architecture.md),
  [troubleshooting.md](troubleshooting.md), [demo.md](demo.md) (with a real, read-only
  transcript of the board), [backup-restore.md](backup-restore.md), and
  [development-log.md](development-log.md), which keeps the stage-by-stage captures
  that used to be in the README; photos of the board and of the sensor; a Grafana
  dashboard (`docs/grafana/`).
- **Redaction:** addresses and network identifiers in every doc and capture were
  replaced with documentation values (RFC 5737, RFC 3849, OpenThread's example values).
- **Licences:** `THIRD-PARTY-NOTICES.md`; connectedhomeip's `NOTICE` next to its test
  material; provenance of the PAA certificates in `paa/README.md`.
- **No third-party code in the repository:** the patched W5500 driver moved from
  `vendor/` to a branch of an Embassy fork, with one commit per fix, used as a git
  dependency pinned by revision ([w5500-driver.md](w5500-driver.md)).
- **CI:** `actionlint` clean; the workflow's commands run locally (host tests, both
  clippy runs, the firmware release build), also in a standalone export candidate.
  `firmware/build.rs` no longer assumes the repository layout for its rerun paths.
  On GitHub it runs on every push; its first run there passed both jobs.
- **Publication:** the public repository starts from one fresh commit of this
  directory, audited for secrets and personal data first; the development history
  before it is summarised in this plan and in [development-log.md](development-log.md).

**R6's open point closed: a real Prometheus (2026-12-21).** Prometheus 3.17.0 scraped
`/metrics` every 15 s for 61 minutes. During that time the board was reflashed three
times as part of development (git `9d9981ab0b` → `d49f14c62c`), so this was not an
uninterrupted hour; it was judged sufficient. Final numbers, from Prometheus:
- 246 scrapes, 241 successful; the 5 failures (`up` 0, 10 s timeouts) all fall inside
  the three restarts. Scrape duration 11–34 ms otherwise.
- 13 series with 13 distinct names (the 8 bridge metrics plus Prometheus's 5 per-target
  series), no duplicates; Prometheus's duplicate-timestamp, out-of-order, sample-limit
  and body-size counters stayed at 0, and `promtool check metrics` accepts the page.
- `scrape_samples_scraped` 8 when the values are fresh, 3 during each warm-up (`alpstuga_up`
  0, the subscription and the uptime), 0 on a failed scrape.
- **Stale values were never exported.** A parallel poller read the JSON and `/metrics`
  back to back every 15 s (234 polls): no value was ever stale, the 12 polls taken during
  the warm-ups had no value in `/metrics`, and no value was ever exported while stale,
  warming up, null or in error. The largest value age seen was 56 s. After each restart
  the subscription was back within about 30 s and values returned 60 s later.
- The same data feeds the Grafana dashboard shipped in `docs/grafana/`; its screenshot
  in the README covers a 33-minute stretch with no restart.

**Open after publication:** builds from a fresh clone by other people (reports welcome).

## Cross-cutting

**Flash layout.** `partitions.csv` keeps the C firmware's first five partitions at the
same offsets, so its data (`nvs`, `rcp_fw`, `paa_cert`) stays readable. Project data
goes in `bridge_ot` (OpenThread settings) and `bridge_kv` (fabric, configuration). The
3 000 KiB application slot leaves ample room (R0 uses 115 KB).

**H2 firmware updates.** The H2 runs ESP-IDF's `ot_rcp` (`openthread-esp32/7101770d-a98813b`),
flashed by the C firmware's automatic update. The bridge only reads its version for now.
A Rust updater exists in early form (nanoflash-espressif 0.3.0, 2026-12-08, one
maintainer, ROM serial protocol, lists the H2); it would use the R0 reset sequence in
download mode. Not done yet.

**Pinned git revisions: none were needed.** The plan expected to pin `openthread` (UDP
and embassy-net driver fixes on main) and `rs-matter` (#721 fixed on main, #725 pending)
to git revisions. In the end the releases from crates.io suffice (`openthread` 0.5.0,
`rs-matter` 0.5.1): the bridge uses OpenThread's C API for UDP and runs a responder next
to rs-matter's transport (#721). Re-check both when upgrading.

**Memory.** Internal RAM for anything with atomics, DMA buffers and stacks; PSRAM for
large buffers (OpenThread and Matter heaps where possible). Log heap figures at every
stage exit.

**USB-Serial/JTAG freeze.** With the C firmware, the S3's USB-Serial/JTAG froze about
twice in 35 resets (esp-idf #18996) until an ESP-IDF option avoided it. With the Rust
firmware and espflash's bootloader: 14 resets in R0 (10 in a row through the monitor),
no freeze. Keep counting; if it shows up, unplugging and replugging the USB cable
recovers it.

**Reliability proofs to redo before any production use** (all done for the C
firmware): Thread network persistent over ~50 reboots, subscription cases (a)(b)(c),
30-minute soak, link loss on Ethernet.

## Decisions taken along the way

| When | Decision |
|---|---|
| R2 | ✅ 2026-12-21: **the bridge forms its own Thread network on channel 25**; the C firmware's dataset is not adopted |
| Before R3 | ✅ 2026-12-21: **the ALPSTUGA is factory-reset (≈ 10 s press) when R3 needs it** |
| R4 | ✅ 2026-12-21: **a new fabric of the bridge's own**, generated at first boot and stored in flash; the ALPSTUGA is commissioned from scratch; the C firmware's test fabric is not imported |
| R4 | ✅ 2026-12-21: **attestation is strict**: a device whose attestation cannot be proven is refused (no "warn and continue") |
| R7 | ✅ 2026-12-21: the project is named **alpstuga-rust-bridge** (the firmware keeps the short name `alpstuga-bridge` on the device); published on 2026-12-22 under MIT OR Apache-2.0 |
