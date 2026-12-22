# Troubleshooting

Everything here was hit at least once while the bridge was built (stages R1–R6, see
[PLAN.md](PLAN.md)). Most answers start with a serial capture: keep one running while
you reproduce a problem, and keep the exact ELF you flashed, since defmt needs it to
decode the logs.

```bash
# 2 minutes of logs, with a reset first, decoded with the ELF you flashed
tools/console.py --port /dev/cu.usbmodem101 --elf /tmp/bridge.elf --reset --duration 120 --out boot.log
```

- [USB and serial](#usb-and-serial)
- [The board stops answering on the network and on USB at once](#the-board-stops-answering-on-the-network-and-on-usb-at-once)
- [Ethernet and IP](#ethernet-and-ip)
- [Thread](#thread)
- [The H2 does not answer](#the-h2-does-not-answer)
- [Commissioning](#commissioning)
- [Measurements](#measurements)
- [Starting over](#starting-over)

## USB and serial

**`No serial data received` / the port opens but nothing comes / espflash cannot
connect.** On this board the ESP32-S3's USB-Serial/JTAG has been seen to stop answering
after a reset: about twice in 35 resets with an ESP-IDF firmware (esp-idf issue
#18996). It was not seen with this firmware (14 resets in a row in R0, and every reset
since), but if it happens: **unplug the USB cable and plug it back in.** The bridge
itself keeps running when only the USB side is stuck; check `/health` over the network.

**The port is busy.** Only one program can own it: close `espflash monitor`, another
`tools/console.py` or a serial terminal first.

**The logs are garbage or `defmt` complains about the table.** The ELF does not match
the firmware on the board. Decode with the exact ELF you flashed. Rebuilding (even
with no code change, the git revision is compiled in) produces a different ELF: copy it
aside right after flashing, and decode later captures with that copy.

**`espflash flash` started the firmware and I missed the first lines.** It boots the
firmware right away. To capture a boot from its first line, flash with
`--after no-reset`, then start `tools/console.py ... --reset`, which resets the chip
once it owns the port.

**`console.py` refuses the setup-code file.** It must be mode 600 (`chmod 600
~/.config/alpstuga-bridge/setup-code`); the tool will not send a code that other users
of the machine can read.

## The board stops answering on the network and on USB at once

During R3 this was a **stack overflow** of the main stack: esp-hal's stack guard
fired, the firmware panicked and, at the time, halted for good. The cause was an HTTP
response body copied through picoserve's generic layers (about 61 KB of stack per
request). Fixed in R3, and two safeguards stay:

- **A panic reboots the bridge** 2 seconds after printing the panic message and the
  backtrace. A bridge that keeps rebooting is panicking: capture the console to read
  the backtrace (decode it with the matching ELF).
- **The heartbeat reports the stack's low-water mark** every 5 seconds:
  `heartbeat #N: uptime … s, heap free: internal … B, PSRAM … B; stack never used N of
  M B`. About 79 KB of the main stack stay unused in normal operation. If that number
  falls under a few KB after a change, something new and large is on the stack.

When you change the firmware, check the stack frame of a suspect function with
`xtensa-esp32s3-elf-objdump -d target/xtensa-esp32s3-none-elf/release/alpstuga-bridge |
grep -A2 '<function>:'` (the `entry a1, N` instruction allocates N bytes). Large
buffers and futures belong in PSRAM.

## Ethernet and IP

**No DHCP lease.** The log shows `eth: link UP …` then waits. Check the cable, that
your network has a DHCP server, and the RJ45 LEDs. The bridge waits at most 10 s for a
link at boot and then starts the IP stack anyway; when the cable comes back the lease
follows within about 12 s, without a reboot.

**The link is 10 Mbit/s half duplex.** It should be 100 full (`eth: link UP, 100
Mbit/s Full duplex`). Left to its configuration pins, the W5500 negotiated badly on the
development network; the driver now resets the PHY to auto-negotiation by register
([the W5500 driver](w5500-driver.md)). If you still see 10 half, try another switch port or cable.

**No global IPv6 address after a boot without the cable.** The bridge sends three
Router Solicitations after each link-up (2 s after it, then every 4 s) and stops as soon
as a global address appears. The first frame after a link-up is often lost, which is why
there are three. If your router does not answer solicitations, the address arrives with
its next unsolicited Router Advertisement (390 s and 118 s were measured on the
development router). IPv4 is not affected.

**Connections refused when polling fast.** Each HTTP connection keeps one of the three
server tasks for about 1 second after the response (TCP teardown, smoltcp's initial
retransmission timeout), although the client has its answer in about 20 ms. Five
requests per second from one client can find all three busy. Poll once every few
seconds at most; Prometheus at 15–60 s is fine.

**A client says the status line is odd.** picoserve answers `HTTP/1.1 200` with an empty
reason phrase. curl, Python, Prometheus and Home Assistant accept it.

## Thread

**After a reboot the bridge takes about 36 seconds to become leader again.** This is
OpenThread doing what it should: a node that led a partition before the reboot first
spends about 27 seconds looking for that partition, so that it rejoins it instead of
forming a second one. With the ALPSTUGA on the network the bridge attaches in about
2 seconds. The subscription comes back about 5.5 seconds after boot when the device is
there.

**`another network on channel 25 uses our PAN ID 0x…` at every boot.** Seen with the
ALPSTUGA on the bridge's network: the scan at boot most probably hears the bridge's own
child. It is a warning, not an error; nothing changes in the network.

**The bridge formed a new network after a flash.** It keeps its network in the
`bridge_ot` partition. Erasing the whole chip (or `bridge_ot`) creates a new network
with new keys, and the commissioned device is left on the old one: see
[Starting over](#starting-over).

## The H2 does not answer

At boot the bridge resets the H2 through its RESET line, waits for its Spinel reset
notification and reads its firmware version:

```
H2: RCP firmware (Spinel NCP_VERSION, 3 ms): openthread-esp32/7101770d-a98813b; esp32h2;  2026-12-14 13:33:52 UTC
thread: Spinel handshake with the RCP done in 19 ms
```

If the version is empty or the handshake keeps failing (`Spinel handshake failed …;
resetting the H2 and retrying`), the H2 is probably not running an OpenThread RCP
firmware. The bridge never writes to the H2. Flash ESP-IDF's
`examples/openthread/ot_rcp` for `esp32h2` (the tested build came from ESP-IDF v6.0.2)
through the H2's own USB port (**USB1**), then power-cycle the board. The UART between
the chips runs at 460 800 baud: an RCP built for another speed will not answer.

## Commissioning

Each attempt ends with a `pairing: … failed` or `commission: … failed` line naming the
reason, the BLE link released, and the next attempt working without a reboot.

| Failure | Meaning | What to do |
|---|---|---|
| `time_unknown` | the bridge has no time yet (no SNTP answer) | let it reach `pool.ntp.org` (UDP 123) through the Ethernet port; `/health` shows `"time":{"synced":true}` once set |
| `not_found` | no matching Matter advertisement during the scan | put the device in commissioning mode (short press on the round button, or a power cycle); bring it closer; give a longer `scan=` |
| `connect_timeout` | the device was seen but refused the BLE connection three times | power-cycle the device and retry |
| `pase_refused` | wrong setup code | check the code in the file (the QR payload, or the 11-digit code) |
| `pase_timeout` | no answer during PASE (lost BLE packet, silent device) | retry; the device may have left commissioning mode |
| `attestation_refused` (log: `attestation: REFUSED: …`) | the device's certificates could not be proven: unknown PAA, test certificate, test or "development and test" CD, test vendor ID, expired certificate | this is deliberate: the bridge commissions only devices it can verify. An unknown PAA may mean the PAA snapshot is older than the device: refresh `paa/` with `tools/fetch_paa_dcl.py` and rebuild |
| `phase 2 failed` | the device took the Thread credentials but did not show up on the bridge's network, or CASE failed | keep the device within a few metres; check that the bridge is `leader` in `/health`; retry `case` from the console |

**A manual 11-digit code finds the wrong device or none.** It carries only 4 bits of the
12-bit discriminator, so other Matter devices in commissioning mode nearby can match.
Keep `vendor=0x117C product=0x3001`, or use the QR payload (`MT:…`), which carries the
full discriminator and the IDs.

**Failed PASE attempts are limited.** A Matter device counts failed PASE attempts in a
commissioning window and leaves commissioning mode after too many (the specification
allows up to 20). Each wrong code spends one; three were spent during development
without trouble. If attempts stop finding the device, open a new window with a short
press on the round button or a power cycle.

**The commissioning window is about 15 minutes.** After that the device stops
advertising until the next short press or power cycle. Start the console command first,
then press: the bridge scans for as long as `scan=` says.

## Measurements

**`warming_up: true` and `/metrics` without values for a minute.** By design: for 60 s
after each (re)subscription and after each restart of the sensor, values are held back,
because the sensor's first readings after a start are off.

**CO₂ looks off on a new sensor.** IKEA's manual says the CO₂ reading may take up to
12 hours to become accurate after the sensor is plugged in, and may be inaccurate at
high altitude (1500 m and above). The bridge reports what the sensor measures.

**The temperature reads a little high after the sensor was unplugged.** Observed twice
(not yet confirmed as a rule): +0.2 to +0.5 °C for about two minutes after a power cut
of the sensor, longer than the 60 s warm-up; CO₂ also starts high. If you need exact
values right after a sensor restart, ignore the first few minutes.

**Values are `stale` or missing.** Nothing confirmed them for 210 s (the subscription's
maximum interval plus 30 s). The sensor reports about once a minute; staleness means it
stopped, usually because it lost power or moved out of range. `subscription.state` says
what the bridge does about it:

- `lost`: 253 s without a report. The bridge retries CASE and the subscription with
  randomized backoff (a few seconds, doubling up to a 5-minute cap), for good.
  `next_attempt_in_s` says when.
- after a short power cut (under about 3 minutes) the sensor often resumes the
  subscription by itself, before the bridge notices anything.
- after a long one, the bridge's next retry reconnects; because of the backoff that can
  take up to 5 minutes after the sensor is back.

**`subscription.state` stays `idle`.** No device is commissioned (or the record in
`bridge_kv` was erased). Commission one (README, step 5).

## Starting over

The bridge keeps everything it must not lose in two partitions of its own:

| Partition | Holds | Erasing it |
|---|---|---|
| `bridge_ot` (0x3D4000, 64 KiB) | the Thread network (dataset, keys, frame counters) | the bridge forms a new network at next boot; the commissioned device is stranded on the old one |
| `bridge_kv` (0x3E4000, 64 KiB) | the Matter fabric (root CA key, the bridge's certificate, IPK) and the commissioned device | **the device is orphaned**: it must be factory-reset and commissioned again |

**Never erase the whole chip of a working bridge** (`espflash erase-flash`), and never
erase `bridge_kv` unless you mean to re-commission. Re-flashing the firmware with
`cargo run --release` or `espflash flash` leaves both partitions untouched.

To start from scratch on purpose (new network, new fabric), factory-reset the ALPSTUGA,
then erase both partitions and commission again:

```bash
espflash erase-parts --chip esp32s3 --port /dev/cu.usbmodem101 \
    --partition-table partitions.csv --after no-reset bridge_ot bridge_kv
```
