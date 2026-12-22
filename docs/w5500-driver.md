# The W5500 driver

The bridge talks to the WIZnet W5500 through
[embassy-net-wiznet](https://crates.io/crates/embassy-net-wiznet) 0.3.0 with a set of
fixes. They live on a branch of an Embassy fork, which the firmware uses as a git
dependency pinned by revision:

- branch: [`SamuelBagattin/embassy`, `embassy-net-wiznet-0.3.0-w5500`](https://github.com/SamuelBagattin/embassy/tree/embassy-net-wiznet-0.3.0-w5500)
- revision: `43a26fb117b3f282e8fc2e86966983b63d846590` (in `firmware/Cargo.toml`, and in `Cargo.lock`)

The branch starts from the commit of the 0.3.0 release and touches only
`embassy-net-wiznet/`. It keeps every chip the crate supports (W5500, W5100S, W6100,
W6300). The bridge only uses the W5500.

## Why a fork

Embassy's `main` has moved embassy-net to a new network stack, and the wiznet driver
moved with it. The bridge stays on the released embassy-net 0.9.1, so the fixes it
needs have to sit on top of the released driver, 0.3.0. A branch with one commit per
fix keeps each change readable, and keeps the original authors of the fixes taken
from `main`.

The last commit of the branch exists only in the fork. It makes the crate depend on
crates.io versions of `embassy-time`, `embassy-net-driver-channel` and `embassy-futures`
instead of their sibling paths in the Embassy repository. Otherwise a git dependency
would bring a second copy of those crates into the bridge's build.

## What the branch changes

**Taken from embassy `main`**, with their original authors:

| Change | Upstream |
|---|---|
| No integer underflow on a corrupted frame-size header | #5706 |
| W5500: the 3-byte SPI header in one write | #5707 |
| Drain the chip: read again until it is empty, instead of one frame per interrupt (reported on an ESP32-S3 + W5500) | #6457 |
| Yield while waiting on the controller | #7299 |
| Resynchronise RX after a corrupted frame-size header | #7818 |

**Fixes found on the bridge's board**, one commit each:

- **The PHY register and frame counters** (`embassy_net_wiznet::stats`): link, speed and
  duplex, frames in and out, RX errors, TX drops, command timeouts, and received frames
  by destination class. They showed the problems below.
- **Bounded waits.** The wait for TX space (0.3.0 spins forever if the chip never frees
  room) gives up after 50 ms and drops the frame. The reads of the RX received size
  stop after 8 attempts.
- **RX:** the receive interrupt is cleared before the size is read, so a frame
  arriving meanwhile raises it again. An oversized frame is skipped whole instead of
  being passed on truncated.
- **Fairness:** while draining received frames, one queued TX frame goes out between
  two RX frames, and the runner yields after each frame. A wake-up with nothing to
  read pauses for 1 ms instead of spinning.
- **PHY auto-negotiation set by register (W5500).** Left to its configuration pins,
  the W5500 on the Sub-Ethernet board came up at **10 Mbit/s half duplex**
  (`PHYCFGR 0xb9`) on a port where Espressif's C driver gets 100 Mbit/s full duplex.
  Writing `PHYCFGR` = `0x78`, waiting 10 ms, then `0xF8` (Espressif's sequence) gives
  **100 Mbit/s full duplex** (`PHYCFGR 0xff`).
- **Socket commands wait for the chip.** `Sn_CR` is polled back to 0, and after a SEND
  the driver waits for `SEND_OK`. Each wait is bounded at 20 ms and counted on timeout.
  A command written before the previous one is accepted can be lost, and a lost SEND
  strands its frame.
- **The other sockets give their buffers back (W5500).** 0.3.0 gives socket 0 the
  whole 16 KiB and leaves sockets 1–7 at their 2 KiB default: 30 KiB in total, where the
  datasheet caps the sum at 16 KiB.
- **The MAC filter as a choice.** `new()` keeps it on, as before, and
  `new_with_mac_filter()` takes `MacFilter::Enabled` or `Disabled`. The bridge keeps it
  enabled (see below).

Each commit message gives the symptom and the reasoning. The counters use a relaxed
load and store (one writer, the runner), so the crate still builds for targets without
atomic read-modify-write.

## The MAC filter, measured

The datasheet says the W5500's MAC filter (`MFEN`) passes only unicast frames for our
address and broadcast frames, which would block IPv6 neighbour discovery and mDNS.
**On the board, with the filter on, IP multicast passes:**

- the IPv6 link-local and a SLAAC global address were configured (the router
  advertisement was received), and pings to both answered;
- the board answers `ping6 ff02::1` (destination MAC `33:33:00:00:00:01`);
- after a minute on the LAN, the per-destination counters showed 38 frames to
  `01:00:5e:…` (IPv4 multicast, mainly mDNS), 12 to `33:33:…`, and none to other group
  addresses.

Espressif's driver (`esp-eth-drivers`, `esp_eth_mac_w5500.c`) documents the same
hardware behaviour. The bridge therefore keeps the filter on; `MacFilter::Disabled`
stays available.

## When the fork can go away

When equivalent fixes are in a released embassy-net-wiznet, and the bridge has moved
to the embassy-net release that driver targets, the git dependency can return to
crates.io and the fork branch can be retired. Until then, any further change to the
driver is a new commit on the branch and a new pinned revision here.
