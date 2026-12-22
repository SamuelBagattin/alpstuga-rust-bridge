# Vendored embassy-net-wiznet

Source: [embassy-net-wiznet 0.3.0](https://crates.io/crates/embassy-net-wiznet/0.3.0)
(crates.io, 2026-03-10), embassy-rs/embassy commit `84444a19eb57d978e3c09fcdc8e60cdd7278eb03`,
`embassy-net-wiznet/`. License: MIT OR Apache-2.0, like this project. Upstream's README
is kept as `README.upstream.md`.

**Why vendored and not a git dependency.** Embassy's git `main` has moved embassy-net
to a new network stack ("xarxa") and the wiznet driver moved with it; this project stays
on embassy-net 0.9.1 until a planned migration. The fixes below are applied to the
0.3.0 code instead.

## Changes against 0.3.0

Fixes merged on embassy `main` after 0.3.0 are backported (their commit and PR are
given); the others are this project's own, found on the board during stage R1.

1. **W5500 only.** `chip/w5100s.rs`, `chip/w6100.rs`, `chip/w6300.rs` removed, and the
   `#![doc = include_str!("../README.md")]` attribute.
2. **MAC filter as a choice** (`MacFilter`, new argument of `new()`). 0.3.0 always
   writes `Sn_MR = 0x84` (MACRAW | `MFEN`). The firmware keeps `MacFilter::Enabled`
   (upstream's value): see the R1 verdict below.
3. **No unbounded wait in `write_frame`** (upstream: `c73a9018`, #7299, yields in the
   loop). 0.3.0 spins on `Sn_TX_FSR` without yielding: if the chip never frees room the
   executor is blocked forever. Here: poll every 200 µs, give up after 50 ms and drop
   the frame (`stats::Stats::tx_dropped`). Oversized frames are dropped too.
4. **Bounded `get_rx_size`.** `Sn_RX_RSR` is read until two reads agree, at most 8
   times (0.3.0: forever).
5. **RX header validation and resynchronisation** (upstream: `14592448`, #5706 and
   `93f49f37`, #7818). 0.3.0 computes `header - 2` (an underflow when the header is 0
   or 1) and slices the frame buffer with an unchecked length. A header outside
   `3..=Sn_RX_RSR` now makes the driver skip every byte the chip holds
   (`Sn_RX_RD += Sn_RX_RSR`, `RECV`), which puts it back on a frame boundary. A
   consistent header for a frame larger than 1514 bytes skips exactly that frame
   (upstream passes it on truncated).
6. **Drain the chip** (upstream: `01302eae`, #6457, issue #6456 reported on an ESP32-S3
   + W5500). 0.3.0 reads one frame per interrupt: the frames behind it stay in the chip
   until another frame arrives. The receive interrupt is now cleared before `Sn_RX_RSR`
   is read (a frame arriving meanwhile raises it again) and the runner reads without
   waiting for INT until the chip is empty; it also looks at the buffer on every
   500 ms tick. If INT is asserted with nothing to read, the runner sleeps 1 ms instead
   of spinning (upstream #7299 yields).
7. **Fairness.** While draining, the runner sends one queued TX frame between two RX
   frames and yields to the executor after each frame.
8. **PHY status and counters** (`stats` module): the `PHYCFGR` value read on each tick
   (link, speed, duplex: 0.3.0 keeps only the link bit) and counters of RX/TX frames,
   RX errors, TX drops, command timeouts, and received frames by destination class
   (broadcast, IPv4 multicast `01:00:5e`, IPv6 multicast `33:33`, other group).
9. **PHY restarted with auto-negotiation set by register.** 0.3.0 never touches
   `PHYCFGR`, so the PHY mode comes from the PMODE pins. On the Sub-Ethernet board that
   gave **10 Mbit/s half duplex** (`PHYCFGR 0xb9`) on a port where the C firmware
   (Espressif's driver) gets 100 Mbit/s full duplex. `new()` now writes `0x78`
   (OPMD = 1, OPMDC = 111 "all capable, auto-negotiation", PHY in reset), waits 10 ms
   and writes `0xF8`, Espressif's sequence: the link comes up at **100 Mbit/s full
   duplex** (`PHYCFGR 0xff`).
10. **Socket commands wait for the chip.** 0.3.0 writes `Sn_CR` and moves on; a command
    written before the previous one is accepted can be lost (datasheet §4.2: `Sn_CR`
    clears itself on acceptance). `command()` now polls `Sn_CR` back to 0, and after
    `SEND` the driver waits for `SEND_OK` and clears it before taking the next frame,
    as Espressif's driver does; both waits are bounded at 20 ms (counted in
    `command_timeouts`).
11. **The other sockets give their buffers back.** 0.3.0 gives socket 0 the full
    16 KiB and leaves sockets 1–7 at their 2 KiB default: 30 KiB in total where the
    datasheet caps the sum at 16 KiB. Their sizes are now set to 0 (Espressif does the
    same).
12. **3-byte SPI header in one write** (upstream: `d58a5410`, #5707): two SPI
    operations per access instead of three.
13. **`frame-trace` feature** (off by default): one log line per IPv4 TCP segment on
    port 80 (direction, flags, sequence and acknowledgement numbers, length), to see
    what happens on the wire without a packet capture.

Not taken from `main`: the logging macros (`fmt.rs`, #5706), the slot API of
embassy-net-driver-channel (#5777), the xarxa port (#6860, #7164), dependency bumps
(#7774) and a W6300-only change (#7838).

## R1 verdict on the MAC filter (2026-12-21, on the board)

The datasheet says `MFEN` passes "broadcasting packet or packet sent to itself" only,
which would drop IPv6 multicast. **On the board, with `Sn_MR = 0x84`, IP multicast
passes:**

- the IPv6 link-local and a SLAAC global address were configured (Router
  Advertisement received), and the Mac's `ping6` to both answered;
- the board answers `ping6 ff02::1` (destination MAC `33:33:00:00:00:01`), so IPv6
  multicast frames reach the stack;
- the per-destination counters showed, after a minute on the LAN, 38 frames to
  `01:00:5e:…` (IPv4 multicast, mainly mDNS) and 12 to `33:33:…`, and 0 to other group
  addresses.

This matches what Espressif's driver (`esp-eth-drivers`, `esp_eth_mac_w5500.c`)
records from hardware: with `MFEN`, the W5500 drops non-IP multicast and lets IP
multicast through (`MMB`, bit 5, would block IPv4 multicast). **The `0x04` fix is not
needed and is not applied**; `MacFilter::Disabled` stays available.
