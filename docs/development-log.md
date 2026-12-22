# Development log: what each stage added, with captures

The bridge was built in stages, R0 to R6, each ending in a firmware that boots and keeps
the previous stages working; [PLAN.md](PLAN.md) has the exit criteria and the full
results. This page keeps the captures that proved each stage on the board, as they were
printed (2026-12-21). It is not needed to use the bridge: start with the
[README](../README.md).

Addresses and identifiers in these captures were replaced with documentation values:
IPv4 from RFC 5737 (`192.0.2.0/24`), IPv6 from RFC 3849 (`2001:db8::/32`), and
OpenThread's default example values for the Thread network (PAN ID `0x1234`, extended
PAN ID `dead00beef00cafe`, mesh-local prefix `fdde:ad00:beef:0::/64`). Fabric IDs and
dataset fingerprints are made up. Your bridge draws its own at first boot.

## What stage R0 prints

Excerpt of a real capture (2026-12-21, MAC address redacted):

```
alpstuga-bridge 0.1.0 (git …) — stage R0
chip ESP32-S3 rev ChipRevision { major: 0, minor: 2 }, base MAC …, reset reason Some(CoreUsbUart)
PSRAM initialized successfully in Quad SPI mode
PSRAM: 2048 KiB mapped at 0x3c020000
embassy: executor and time driver running
PSRAM self-test OK: 1024 KiB at 0x3c020000, pattern verified (PSRAM free 2097152 -> 1048576 -> 2097152 B)
H2: held in reset for 1000 ms, 0 byte(s) received (expected 0)
H2: released; ROM output at 115200 baud:
  H2 | ESP-ROM:esp32h2-eco5-20240613
  H2 | rst:0x1 (POWERON),boot:0xc (SPI_FAST_FLASH_BOOT)
  H2 | I (23) boot: ESP-IDF v6.0.2 2nd stage bootloader
H2: RCP firmware (Spinel NCP_VERSION, 3 ms): openthread-esp32/7101770d-a98813b; esp32h2;  2026-12-14 13:33:52 UTC
H2: normal reset sequence, listening for the Spinel reset notification
H2: Spinel reset notification (tid 0, LAST_STATUS 112) 205 ms after release
H2: probe done; the H2 runs its RCP firmware (RESET high, BOOT high)
heartbeat #2: uptime 5 s, heap free: internal 65536 B, PSRAM 2097152 B
```

Nothing is written to the H2: the only Spinel request is a read of the firmware
version. `LAST_STATUS 112` is `STATUS_RESET_POWER_ON`. (Since R2 the firmware skips the
1 s demonstration and the ROM banner: it runs the normal reset sequence, then reads
the version and the EUI-64.)

## What stage R1 adds

The network comes up in its own task: nothing else waits for it. Excerpt of a real
capture (2026-12-21; timestamps in seconds since boot, MAC and IPv6 prefix redacted):

```
 0.308 eth: W5500 on SPI2 (asked 36 MHz, esp-hal gives 80/3 = 26.67 MHz), MAC [7c, 4f, ad, …] (eFuse base + 3), MAC filter Enabled
 0.420 eth: W5500 answered (VERSIONR 0x04), socket 0 open in MACRAW mode
 1.921 eth: link up 1500 ms after W5500 init; starting the IP stack
 1.921 http: 3 server tasks on port 80
 1.922 eth: link UP, 100 Mbit/s Full duplex (PHYCFGR 0xff)
 1.922 net:   fe80::…/64
 6.423 net:   <prefix>:…/64
14.424 net: DHCPv4 lease 192.0.2.10/24, gateway 192.0.2.1
61.429 eth: rx 64 frames (broadcast 39, multicast IPv4 8, IPv6 2, other 0), tx 16, rx errors 0, tx dropped 0, command timeouts 0
```

From any machine on the LAN:

```
$ curl http://192.0.2.10/health
{"status":"ok","version":"0.1.0","git":"…","stage":"R1","uptime_s":34,
 "link":{"up":true,"speed_mbps":100,"full_duplex":true,"transitions":0},
 "mac":"7c:4f:ad:…","ipv4":{"address":"192.0.2.10","prefix_len":24,"gateway":"192.0.2.1"},
 "ipv6":["fe80::…/64","<prefix>:…/64"]}
```

(The firmware writes it on one line.) `transitions` counts link up↔down changes since
boot. Every phase of an HTTP connection is timed out: a client that connects and sends
nothing is dropped after 5 s. Pulling the cable out and back in is logged (link down
and up, with how long each lasted) and the lease comes back without a reboot; a boot
without cable waits at most 10 s for the link, then carries on.

The W5500 driver is embassy-net-wiznet 0.3.0 with fixes: bounded waits, an RX path that
drains the chip, PHY auto-negotiation by register (the chip came up at 10 Mbit/s half
duplex without it) and socket commands that wait for the chip. During R1–R6 it was a
patched copy inside the repository; since R7 it is a branch of an Embassy fork, pinned
by revision. The list of changes, with the fixes taken from embassy's main branch, is
in [w5500-driver.md](w5500-driver.md).

## What stage R2 adds

Thread, with no console command. The S3 resets the H2 through its `RESET` line, reads
its RCP version and factory EUI-64 over raw Spinel, then hands the UART to the
`openthread` crate's Spinel driver. At first boot the bridge forms **its own** network on
channel 25. Its keys and identifiers are drawn by OpenThread from the S3's hardware RNG,
never compiled in. It becomes leader and runs the SRP server. The settings (dataset,
frame counters) are saved in the `bridge_ot` partition, and later boots bring the same
network back. Excerpt of the first boot (2026-12-21; EUI-64 redacted, OpenThread's own
lines shortened):

```
 0.371 settings: bridge_ot holds no saved settings (first boot)
 0.748 H2: Spinel reset notification (tid 0, LAST_STATUS 112) 204 ms after release
 2.047 H2: RCP firmware (Spinel NCP_VERSION, 3 ms): openthread-esp32/7101770d-a98813b; esp32h2;  2026-12-14 13:33:52 UTC
 2.069 thread: Spinel handshake with the RCP done in 19 ms
 2.071 thread: OpenThread started 1701 ms after boot
 2.072 thread: no active dataset; forming a new network on channel 25
 2.393 thread: new network formed (draw 1); dataset is active and being saved
 2.395 thread: active dataset: fingerprint [0f, 1e, 2d, 3c, 4b, 5a, 69, 78], channel 25, PAN 0x1234,
       ext PAN [de, ad, 00, be, ef, 00, ca, fe], name alpstuga-bridge, mesh-local [fd, de, …]::/64,
       network key present, PSKc present
 2.395 thread: SRP server enabled
 2.716 settings: saved 1 record(s), 110 B to bridge_ot sector 0 (save #1) in 17 ms
 9.229 [OpenThread] Mle: Role detached -> leader
 9.233 thread: LEADER on channel 25, PAN 0x1234, ext PAN [de, ad, …, fe], dataset [0f, 1e, 2d, 3c, 4b, 5a, 69, 78]
 9.809 thread: SRP server running (port 53536, 9439 ms since boot)
62.397 thread: status: leader on channel 25, PAN 0x1234, SRP running port 53536, dataset […];
       UART rx 1339 B, overruns 0, line errors 0, pipe drops 0
```

The fingerprint is the first 8 bytes of a SHA-256 over the dataset's TLVs. Two boots on
the same network print the same fingerprint, and the TLVs themselves (which contain the
network key) are never printed. After a reboot:

```
 0.374 settings: restored 2/2 record(s), 152 B, from bridge_ot sector 6 (save #23) in 0 ms
 0.374 settings:   key 0x0001 ActiveDataset (106 B)
 0.374 settings:   key 0x0003 NetworkInfo (38 B)
 2.704 thread: active dataset restored from flash; not forming
 2.705 thread: active dataset: fingerprint [0f, 1e, 2d, 3c, 4b, 5a, 69, 78], channel 25, PAN 0x1234, …
36.480 thread: role detached -> leader after 33773 ms (36107 ms since boot), RLOC16 Some(8192), …
39.967 thread: SRP server running (port 53536, 39594 ms since boot)
```

Rejoining takes ~36 s because OpenThread first tries, for ~27 s, to find the partition it
led before the reboot (see [PLAN.md](PLAN.md), R2). `/health` gains a `thread` object:

```
"thread":{"role":"leader","channel":25,"pan_id":"0x1234","ext_pan_id":"dead00beef00cafe",
 "network_name":"alpstuga-bridge","dataset_fingerprint":"0f1e2d3c4b5a6978","rloc16":"0x2000",
 "partition_id":1725438177,"srp_server":"running",
 "rcp":"openthread-esp32/7101770d-a98813b; esp32h2;  2026-12-14 13:33:52 UTC"}
```

To start a new network from scratch (new keys, new identifiers), erase the
`bridge_ot` partition only — never the whole chip:

```bash
espflash erase-parts --chip esp32s3 --partition-table ../partitions.csv bridge_ot
```

## What stage R3 adds

A BLE central and the first Matter exchange. esp-radio's BLE controller and the
[trouble](https://github.com/embassy-rs/trouble) host scan for a commissionable Matter
device, connect, and open a BTP session on its Matter GATT service;
[rs-matter](https://github.com/project-chip/rs-matter) establishes PASE over it with the
setup passcode and reads Basic Information `VendorName`. Nothing is commissioned: no
fabric, no Thread credentials (stage R4).

**The setup code is a secret.** It never goes into git, a binary, a log or `/health`.
Store it once in a private file, without echo and outside the shell history (zsh):

```bash
mkdir -p ~/.config/alpstuga-bridge && chmod 700 ~/.config/alpstuga-bridge && (umask 077 && read -rs "c?Setup code: " && printf '%s\n' "$c" > ~/.config/alpstuga-bridge/setup-code && unset c && echo saved)
```

Type the `MT:…` payload of the device's QR code (preferred: it carries the full 12-bit
discriminator and the vendor/product IDs) or its 11-digit manual code. Then let
`tools/console.py` send it to the firmware's console as `pair <code>`. The tool owns the
serial port, decodes defmt with `defmt-print` (`cargo install defmt-print --locked`;
`pip install pyserial`), redacts every line and refuses a file
that is not mode 600:

```bash
tools/console.py --port /dev/cu.usbmodem101 --elf <frozen copy of the ELF> \
    --secret-file ~/.config/alpstuga-bridge/setup-code \
    --step "pair vendor=0x117C product=0x3001" --step "until=pairing: (done|failed)" \
    --duration 1200 --out capture.log
tools/console.py --check --secret-file ~/.config/alpstuga-bridge/setup-code capture.log
```

Console commands (the firmware never echoes input): `pair <code> [scan=<s>]
[vendor=<id>] [product=<id>] [drop=<n>]`, `abort`, `panic`. A manual code carries only
4 bits of the discriminator, hence `vendor=`/`product=` (a QR payload's own IDs always
apply). `drop=<n>` drops the n-th BTP indication, to test the lost-indication path.
`panic` checks that the bridge reboots by itself (2 s after the backtrace).

The ALPSTUGA after a factory reset (2026-12-21, clean build `ae92bf0`; secrets absent
by construction, nothing redacted here):

```
  0.507 ble: controller and host up (internal heap 65536 B -> 32284 B free)
  0.633 pairing: looking for Target { discriminator: Short(15), vendor_id: Some(4476), product_id: Some(12289) }
  0.659 ble: Matter advertisement: discriminator 3980, vendor 0x117c, product 0x3001, rssi -40 dBm, extended announcement false — matches the setup code
  0.812 ble: connected in 152 ms (ATT MTU 23 before the GATT client)
  1.228 ble: Matter service found: C1 handle 23, C2 handle 25 (CCCD 26), ATT MTU 247
  1.228 btp: handshake request: version 4, ATT MTU 247, window 6
  1.429 btp: handshake response after 0 ms: version 4, segment 244 B, window 5
  2.432 matter: PASE session established in 1002 ms (session 1): PBKDF2 160 ms (1000 iterations, 32-byte salt), SPAKE2+ and messages 447 ms of CPU, longest blocking step 306 ms
  2.532 matter: read Basic Information VendorName over PASE in 100 ms: "IKEA of Sweden"
  2.578 ble: disconnected
  2.578 pairing: done: attempt #1 in 1945 ms, BLE released
```

Every step is bounded and every failure ends with the link released, the next attempt
working without a reboot (each seen on the board): wrong passcode → `pase_refused`
(0.9 s); lost indication or silent device → `pase_timeout` (30 s); `abort` during the
scan or the BTP handshake → `aborted`; no device → `not_found`; connection refused →
`connect_timeout` after 3 tries. `/health` gains a `pairing` object:

```json
"pairing":{"stage":"done","attempts":8,"failure":null,"vendor_id":4476,"product_id":12289,"discriminator":3980,"att_mtu":247,"btp_segment":244,"btp_window":5,"scan_ms":22,"pase_ms":1052,"pbkdf_ms":161,"spake_ms":447,"vendor_name":"IKEA of Sweden"}
```

The heartbeat now reports the main stack's low-water mark (`stack never used N of
110624 B`): the stack is painted at boot.

## What stage R4 adds

Commissioning onto the bridge's own fabric and Thread network, then CASE over Thread.
Over the PASE session of R3 (`pair <code> mode=commission`):

1. **Device attestation, verified or refused.** The bridge asks for the DAC and the PAI
   (CertificateChainRequest) and for AttestationElements signed over a random nonce
   (AttestationRequest), then `core::attestation` checks the DAC → PAI → PAA chain
   against the **74 production PAA certificates** of the CSA's DCL (`paa/`, rebuilt by
   `tools/fetch_paa_dcl.py`), the Certification Declaration against the CSA's production
   keys, the attestation signature with the DAC key over elements ‖ PASE challenge, the
   nonce, VID/PID along the chain, and validity at the current time. A test PAA, the test
   CD key, a "development and test" CD or a test VID is refused. There is no "warn and
   continue": a refused device is left untouched (fail-safe disarmed). The verifier is
   tested on the host with connectedhomeip's test chain, every refusal path, 4000 random
   mutations and every truncation.
2. **Credentials.** The NOCSR elements must be signed by the attested DAC; the bridge's
   root CA issues the device's NOC; AddTrustedRootCertificate, AddNOC with the fabric's
   random IPK.
3. **Thread network.** SetRegulatoryConfig, AddOrUpdateThreadNetwork with the bridge's
   active dataset (copied out of OpenThread, sent, wiped), ConnectNetwork.

Then BLE is released, and over Thread: the device appears in the bridge's neighbour
table, registers `<CompressedFabricID>-<NodeID>._matter._tcp` with the bridge's SRP
server, the bridge establishes **CASE** to that address (rs-matter over OpenThread's
UDP, port 5540), and CommissioningComplete ends it. After a bridge reboot, CASE comes
back from the stored address (or from SRP) without commissioning again.

**The bridge's fabric** is generated at the first boot of R4: a random fabric ID, a root
CA key pair and certificate, the bridge's own NOC (node 1, issued by the root, no ICAC)
and a random 128-bit IPK. It lives in the `bridge_kv` partition. The C firmware's fabric
is never imported, and the public test IPK is never used. **`bridge_kv` is not
encrypted** (like the C firmware's NVS): whoever reads the board's flash gets the
fabric's keys. Flash encryption is not enabled on this board.

To start a new fabric from scratch, erase the `bridge_kv` partition only (0x3E4000,
64 KiB; never the whole chip). **This deletes the bridge's fabric for good** — root CA
key, NOC, IPK and the commissioned-device record: every device commissioned onto it must
then be factory-reset and commissioned again. `--after no-reset` keeps the chip in the
bootloader, so the next boot (with `tools/console.py --reset`) is captured:

```bash
espflash erase-parts --chip esp32s3 --port /dev/cu.usbmodem101 \
    --partition-table ../partitions.csv --after no-reset bridge_kv
```

**Time.** Certificate validity needs the real time and the S3 has no clock: the bridge
asks `pool.ntp.org` over Ethernet once it has a DHCP lease, then every hour. Until it has
an answer, commissioning is not started (`time_unknown`).

Console commands gain `pair <code> mode=commission`, `case` (establish CASE with the
commissioned device again) and three diagnostics: `udp-test` (a datagram to the bridge's
own mesh-local address on port 5540, back through OpenThread), `srp` (the SRP server's
registrations) and `neighbours` (the neighbour table). `/health` gains `time` and `commissioning` (public
identifiers only: fabric ID, node IDs, compressed fabric ID, the device's mesh address,
the attestation verdict, the CASE state and timings — never a key, the IPK, a
certificate, the dataset or the setup code):

```json
"time":{"synced":true,"unix":1797878651},"commissioning":{"stage":"idle","failure":null,"fabric":{"fabric_id":"0123456789ABCDEF","compressed_fabric_id":"FEDCBA9876543210","node_id":"0000000000000001","fabric_index":1},"device":null,"attestation":null,"case":"none","case_sessions":0,"attestation_ms":null,"join_ms":null,"case_ms":null,"case_cpu_ms":null,"case_block_ms":null}
```

First boot after an erase of `bridge_kv`, then the gesture-free checks (clean build
`acd4029`; no secret in R4's logs by construction):

```
  0.594 kv: bridge_kv is empty (first boot of stage R4)
  1.369 fabric: created in 774 ms: fabric 0x0123456789ABCDEF (compressed 0xFEDCBA9876543210), bridge node 0x0000000000000001, index 1, RCAC 267 B and NOC in Matter TLV, random IPK; saved to bridge_kv
  3.055 mesh: UDP socket bound to [::]:5540 on the Thread interface
 16.014 time: SNTP pool.ntp.org: unix 1797878570 (16 s after boot)
 38.061 thread: role detached -> leader after 34374 ms (37471 ms since boot), RLOC16 Some(8192), partition Some(1043601815)
 38.148 mesh: UDP self-test OK via own ML-EID: 29 B sent to [fdde:ad00:beef:0:99ee:0575:2207:a3a7]:5540 and received in 0 ms from [fdde:ad00:beef:0:99ee:0575:2207:a3a7]:5540 (0 stale datagram(s) drained, 0 dropped since boot)
```

After a reset the fabric comes back in 3 ms with the same identifiers.

The ALPSTUGA, one short press on its round button later (same build; the setup code is
never logged):

```
2574.237 pairing: device found after 52500 ms (vendor 0x117c, product 0x3001, discriminator 3980, rssi -55 dBm)
2575.865 matter: PASE session established in 952 ms (session 1): PBKDF2 161 ms (1000 iterations, 32-byte salt), SPAKE2+ and messages 448 ms of CPU, longest blocking step 307 ms
2576.967 commission: attestation data: DAC 481 B, PAI 494 B, elements 277 B, signature 64 B (1100 ms since ArmFailSafe)
2577.302 attestation: longest blocking signature check 81 ms
2577.627 attestation: VERIFIED in 660 ms: DAC vendor 0x117c product 0x3001 <- PAI <- PAA #11 (SKID [6B, 31, 8C, FC, E9, 99, 20, D7, 32, 8F, 5F, 43, 6D, 5E, A3, 32, B8, B7, 5D, 9A]), CD certification type 2 (2 = official), certificate id CSA2602MMAT49502-24, nonce and challenge checked
2578.208 commission: NOC issued by the bridge's root CA: node 0x0000000000000002 in fabric 0x0123456789ABCDEF, 259 B (Matter TLV), NOCSR signed by the DAC
2578.616 commission: AddNOC OK: our fabric is index 1 on the device
2580.266 commission: ConnectNetwork: Success after 1149 ms (the device attached)
2580.313 mesh: the device JOINED our network 1196 ms after ConnectNetwork: RLOC16 0x2001, ext address 1a2b3c4d5e6f7081, child
2582.314 mesh: SRP registration of FEDCBA9876543210-0000000000000002._matter._tcp seen 2001 ms after the join: [fdde:ad00:beef:0:5b14:3157:7e92:d0b9]:5540, SII Some(800) ms, SAI Some(2000) ms, SAT Some(4000) ms
2583.157 matter: CASE ESTABLISHED with node 0x0000000000000002 at [fdde:ad00:beef:0:5b14:3157:7e92:d0b9]:5540 in 842 ms (attempt 1): 558 ms of CPU, longest blocking step 479 ms; session 3
2583.252 commission: CommissioningComplete OK over CASE in 94 ms: the device is COMMISSIONED
```

And after a reset of the bridge, CASE comes back from the stored address:

```
 34.304 mesh: FEDCBA9876543210-0000000000000002 not in our SRP server (yet); using the stored address [fdde:ad00:beef:0:5b14:3157:7e92:d0b9]:5540
 37.600 matter: CASE ESTABLISHED with node 0x0000000000000002 at [fdde:ad00:beef:0:5b14:3157:7e92:d0b9]:5540 in 3296 ms (attempt 1): 561 ms of CPU, longest blocking step 479 ms; session 1
 37.660 matter: read VendorName over CASE in 59 ms: "IKEA of Sweden"
 37.660 matter: CASE BACK with the commissioned device 3356 ms after Thread attached (1 round(s))
```

## What stages R5 and R6 add

Once a device is commissioned, the bridge subscribes to it as soon as its Thread network
is up: one Matter subscription to temperature, relative humidity, CO₂, PM2.5, the air
quality index and the units of CO₂ and PM2.5 (endpoint 1), with intervals of 60–180 s.
The ALPSTUGA then reports about once a minute.

```
  4.322 subscribe: idle -> connecting (retries 0, last failure -, next attempt in 0 ms)
  5.243 matter: CASE ESTABLISHED with node 0x0000000000000002 at [fdde:…:d0b9]:5540 in 920 ms (attempt 1): 558 ms of CPU, longest blocking step 478 ms; session 1
  5.463 subscribe: ESTABLISHED: subscription 855734581 (max interval 180 s, requested 60-180 s) in 154 ms, priming 1 chunk(s)
```

The rules come from the C firmware's measurements on the real device:
- **Units are read from the device** (`MeasurementUnit`), never assumed.
- **A value is stale** when nothing confirmed it for the subscription's maximum interval
  plus 30 s (210 s). Every report of the live subscription confirms all values.
- **The subscription is declared lost** after 253 s without a report. The bridge then
  retries CASE and the subscription with randomized backoff, capped at 5 minutes, for
  good.
- **Start-up values are held back for 60 s** after each (re)subscription and after each
  device restart: the ALPSTUGA's first readings after a boot are off.
- **The ALPSTUGA can resume the subscription by itself** after a power cut: the bridge
  registers its own `_matter._tcp` service with its SRP server, and answers CASE.

Measured on the board ([PLAN.md](PLAN.md), "R5 and R6 result"): the subscription comes back
5.5 s after a bridge reboot; after a 30 s power cut of the ALPSTUGA the device resumes
it by itself; after a 10-minute one the bridge resubscribes ~76 s after the device
returns.

**`GET /api/v1/measurements`**: the latest value of each quantity in the device's own
unit, its age, staleness and error status, and the subscription's state. During the
warm-up, values are shown with `warming_up: true`.

```
$ curl http://192.0.2.10/api/v1/measurements
{"subscription":{"state":"established","since_s":902,"subscription_id":855734581,"max_interval_s":180,"retries":0,"last_failure":null,"next_attempt_in_s":null,"last_report_age_s":1},"warming_up":false,"measurements":{"temperature":{"value":17.82,"unit":"celsius","age_s":1,"stale":false,"error":null},"relative_humidity":{"value":62.83,"unit":"percent","age_s":1,"stale":false,"error":null},"co2":{"value":528,"unit":"ppm","age_s":1,"stale":false,"error":null},"pm25":{"value":2,"unit":"ug/m3","age_s":1,"stale":false,"error":null},"air_quality":{"value":1,"label":"good","unit":null,"age_s":1,"stale":false,"error":null}}}
```

`subscription.state` is `idle` (no device, or stopped), `connecting`, `established` or
`lost` (waiting for the next retry, `next_attempt_in_s`).

**`GET /metrics`**: the Prometheus text format. **Only fresh values are exported**: a
value that is stale, missing, null, in error or warming up is left out, family and all,
so a dashboard never shows an old number as current.

```
$ curl http://192.0.2.10/metrics
# HELP alpstuga_up 1 when the subscription to the ALPSTUGA is established and at least one of its values is fresh, else 0.
# TYPE alpstuga_up gauge
alpstuga_up 1
# HELP alpstuga_subscription_established 1 when the Matter subscription to the ALPSTUGA is established, else 0.
# TYPE alpstuga_subscription_established gauge
alpstuga_subscription_established 1
# HELP alpstuga_bridge_uptime_seconds Seconds since the bridge booted.
# TYPE alpstuga_bridge_uptime_seconds gauge
alpstuga_bridge_uptime_seconds 632
# HELP alpstuga_temperature_celsius Temperature measured by the ALPSTUGA, in degrees Celsius.
# TYPE alpstuga_temperature_celsius gauge
alpstuga_temperature_celsius 19.14
# HELP alpstuga_relative_humidity_percent Relative humidity measured by the ALPSTUGA, in percent.
# TYPE alpstuga_relative_humidity_percent gauge
alpstuga_relative_humidity_percent 59.79
# HELP alpstuga_co2_ppm CO2 concentration measured by the ALPSTUGA, in parts per million.
# TYPE alpstuga_co2_ppm gauge
alpstuga_co2_ppm 648
# HELP alpstuga_pm25_ugm3 PM2.5 concentration measured by the ALPSTUGA, in micrograms per cubic metre.
# TYPE alpstuga_pm25_ugm3 gauge
alpstuga_pm25_ugm3 3
# HELP alpstuga_air_quality Air quality reported by the ALPSTUGA: 1 good, 2 fair, 3 moderate, 4 poor, 5 very poor, 6 extremely poor.
# TYPE alpstuga_air_quality gauge
alpstuga_air_quality 1
```

With no device, or while the subscription is down, `/metrics` holds only `alpstuga_up 0`,
`alpstuga_subscription_established 0` and the uptime. A Prometheus scrape job:

```yaml
scrape_configs:
  - job_name: alpstuga
    scrape_interval: 60s
    static_configs:
      - targets: ["alpstuga-bridge:80"]
```

The console commands `srp` and `neighbours` now run alongside the subscription; `case`
restarts the operational session (an existing CASE session is reused).
