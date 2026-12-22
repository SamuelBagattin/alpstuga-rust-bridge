# Third-party notices

This project's own code is licensed under MIT OR Apache-2.0 (see the README). This file
lists what the repository contains that is not the project's own work, and the licences
of the main dependencies. It is a summary, not legal advice.

## Included in this repository

### `vendor/embassy-net-wiznet/`: embassy-net-wiznet 0.3.0, modified

From the [Embassy project](https://github.com/embassy-rs/embassy) (directory
`embassy-net-wiznet`), published on crates.io as version 0.3.0.

- Licence: MIT OR Apache-2.0, `Copyright (c) Embassy project contributors`.
- The licence texts and Embassy's `NOTICE.md` are copied next to the code:
  `vendor/embassy-net-wiznet/LICENSE-MIT`, `LICENSE-APACHE`, `NOTICE.md`.
- **Modified by this project**: reduced to the W5500 and patched. Every change, with the
  upstream fixes it backports, is listed in `vendor/embassy-net-wiznet/PATCHES.md`.

### `paa/`: production PAA certificates

74 root certificates of the Matter ecosystem's Product Attestation Authorities, read
from the Connectivity Standards Alliance's public Distributed Compliance Ledger on
2026-12-21 by `tools/fetch_paa_dcl.py`. Each belongs to its issuer; they are not covered
by this project's licence. See `paa/README.md` and `paa/MANIFEST.tsv`.

### connectedhomeip test material (unit tests only)

`core/src/attestation/testdata/Chip-Test-PAA-FFF1-Cert.der`, and the example DAC, PAI,
DAC private key and Certification Declaration embedded in
`core/src/attestation/tests.rs`, are public **test** credentials from
[project-chip/connectedhomeip](https://github.com/project-chip/connectedhomeip)
(`credentials/test/`).

- Licence: Apache-2.0, `Copyright (c) Project CHIP Authors`. These items stay under
  Apache-2.0 only.
- connectedhomeip's `NOTICE` is reproduced in
  `core/src/attestation/testdata/NOTICE-connectedhomeip`.
- They are used only by host tests and are never compiled into the firmware. The
  firmware refuses them: a test PAA, the test CD key and "development and test" CDs are
  rejected in production.

## Main dependencies (fetched by Cargo, not included)

Cargo downloads each crate with its own licence; nothing below is copied into this
repository. `cargo metadata` lists the licence of every crate in `Cargo.lock`; there is
no copyleft-only licence among them.

| Component | Licence | Copyright / origin |
|---|---|---|
| [rs-matter](https://github.com/project-chip/rs-matter) 0.5.1 (and rs-matter-cert, which carries the CSA's public CD signing keys) | Apache-2.0 | Project CHIP Authors |
| [openthread](https://github.com/esp-rs/openthread) 0.5.0 (Rust crate) | MIT OR Apache-2.0 | esp-rs |
| OpenThread C library, built from source by the crate | BSD-3-Clause | The OpenThread Authors |
| Mbed TLS 3.6.0, bundled with OpenThread and built from source | Apache-2.0 OR GPL-2.0-or-later | The Mbed TLS Contributors |
| [trouble-host](https://github.com/embassy-rs/trouble) 0.8.0 | Apache-2.0 OR MIT | Embassy project contributors |
| [esp-hal](https://github.com/esp-rs/esp-hal) 1.3.0, esp-rtos, esp-alloc, esp-backtrace | MIT OR Apache-2.0 | esp-rs |
| esp-radio 1.0.0-rc.0 | MIT OR Apache-2.0 | esp-rs |
| Espressif's precompiled PHY, BLE controller and coexistence libraries (linked by esp-radio through `esp-wifi-sys-esp32s3`) | Apache-2.0 (object form) | Espressif Systems |
| [Embassy](https://github.com/embassy-rs/embassy) (embassy-executor, -net, -sync, -time, -futures) | MIT OR Apache-2.0 | Embassy project contributors |
| [smoltcp](https://github.com/smoltcp-rs/smoltcp) 0.13.1 | 0BSD | smoltcp contributors |
| [picoserve](https://github.com/sammhicks/picoserve) 0.21.0 | MIT | its author |
| [defmt](https://github.com/knurling-rs/defmt) | MIT OR Apache-2.0 | Ferrous Systems |
| RustCrypto crates (p256, sha2, aes, ccm, hkdf, …) | MIT OR Apache-2.0 | RustCrypto developers |

## If you distribute a compiled firmware image

A firmware image statically links the components above. Whoever distributes one (a
`.bin`, an `.elf`, a pre-flashed board) must carry, at least:

- the OpenThread BSD-3-Clause copyright notice and licence text;
- the Apache-2.0 licence text, for Mbed TLS (Apache-2.0 option), Espressif's libraries,
  rs-matter and the other Apache-2.0 crates;
- the copyright and permission notices of every MIT-licensed crate linked in (Embassy,
  trouble, picoserve, esp-hal, defmt and their transitive dependencies; a tool such as
  `cargo-about` can collect them);
- this file, since the image embeds the PAA certificates.

This repository does not distribute firmware images.
