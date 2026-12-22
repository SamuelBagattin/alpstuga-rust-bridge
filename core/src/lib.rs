//! Hardware-independent logic of `alpstuga-bridge`.
//!
//! Everything in this crate is `no_std`, allocation-free and free of hardware access,
//! so it builds for the ESP32-S3 firmware **and** runs its unit tests on the host
//! (`cargo test` from the workspace root). Parsers, framing and state machines of the
//! later stages land here first, with their tests.
//!
//! - [`hdlc`]: HDLC-lite framing with the CRC-16/X.25 frame check sequence, as used by
//!   Spinel on the UART link to the ESP32-H2 radio co-processor.
//! - [`spinel`]: the few Spinel messages the bridge builds and parses itself.
//! - [`sntp`]: SNTP request and answer, for the wall-clock time (stage R4).
//! - [`settings`]: OpenThread's settings as one blob (record layout, validation).
//! - [`setup_code`]: Matter onboarding payloads (QR `MT:`, manual code); the passcode is never shown.
//! - [`rcp`]: reset and boot-strap sequence of the ESP32-H2.
//! - [`ble_adv`]: Matter BLE advertisements (service data `0xFFF6`), discriminator match.
//! - [`blob`]: a power-loss-safe store for one small blob (OpenThread's settings) in a
//!   NOR flash partition.
//! - [`btp`]: the BTP handshake, decoded for the logs.
//! - [`eth`]: the W5500's PHY status, the Ethernet link state machine, the MAC address.
//! - [`thread`]: public summary and fingerprint of a Thread dataset, roles, SRP states.
//! - [`pairing`]: state of a BLE pairing attempt (stage R3), for `/health`.
//! - [`attestation`]: Matter device attestation, verified against the production PAA store (stage R4).
//! - [`kv`]: the key/value map of the `bridge_kv` partition (fabric, commissioned device).
//! - [`commissioning`]: state of commissioning and of the CASE session (stage R4), for `/health`.
//! - [`health`]: the `/health` JSON document, written without allocation.
//! - [`store`]: the measurement store (stage R5): units, null, staleness, warm-up.
//! - [`api_json`]: `GET /api/v1/measurements` (stage R6), JSON without allocation.
//! - [`prometheus`]: `GET /metrics` (stage R6), the Prometheus text format.
//! - [`report`]: one attribute value of a subscription report (TLV) for the store (stage R5).
//! - [`subscription`]: the subscription's liveness and resubscription (stage R5), as a
//!   pure state machine.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod api_json;
pub mod attestation;
pub mod ble_adv;
pub mod blob;
pub mod btp;
pub mod commissioning;
pub mod eth;
pub mod hdlc;
pub mod pairing;
pub mod prometheus;
pub mod health;
pub mod kv;
pub mod rcp;
pub mod report;
pub mod settings;
pub mod setup_code;
pub mod sntp;
pub mod spinel;
pub mod store;
pub mod subscription;
pub mod thread;
