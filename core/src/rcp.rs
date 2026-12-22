//! Reset and boot-strap sequence of the ESP32-H2 radio co-processor.
//!
//! On the ESP Thread Border Router board the ESP32-S3 drives two lines of the H2:
//! `RESET` (the H2's `CHIP_PU`, active low, on S3 GPIO7) and `BOOT` (the H2's GPIO9
//! strapping pin, on S3 GPIO8). The H2 samples `BOOT` when it leaves reset: high runs
//! the flashed firmware (`ot_rcp`), low enters the ROM serial download mode.
//!
//! Timings follow ESP-IDF's `esp_rcp_reset()` (esp-thread-br, `esp_rcp_update.c`):
//! 150 ms in reset, then 850 ms for the RCP firmware to come up.

/// What the H2 should do when it leaves reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum BootMode {
    /// Run the flashed firmware (the OpenThread RCP).
    Firmware,
    /// Enter the ROM serial download mode (to update the RCP; not used yet).
    Download,
}

/// Level of a line: `true` is high.
pub type Level = bool;

/// One step of the sequence: set `RESET` and `BOOT`, then wait `hold_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Step {
    /// Level of `RESET` (low holds the H2 in reset).
    pub reset: Level,
    /// Level of `BOOT`.
    pub boot: Level,
    /// Time to hold these levels before the next step, in milliseconds.
    pub hold_ms: u32,
}

/// Time the H2 is held in reset (ESP-IDF: 150 ms).
pub const RESET_HOLD_MS: u32 = 150;
/// Time for the RCP firmware to come up after reset (ESP-IDF: 850 ms).
pub const BOOT_SETTLE_MS: u32 = 850;

/// The reset sequence for `mode`. `BOOT` is set before `RESET` falls and kept while
/// `RESET` rises, so the strap is stable when the H2 samples it: high throughout in
/// `Firmware` mode, low throughout in `Download` mode (the caller releases it once the
/// ROM loader answers).
pub const fn reset_sequence(mode: BootMode) -> [Step; 3] {
    let boot = matches!(mode, BootMode::Firmware);
    [
        Step { reset: true, boot, hold_ms: 1 },
        Step { reset: false, boot, hold_ms: RESET_HOLD_MS },
        Step { reset: true, boot, hold_ms: BOOT_SETTLE_MS },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firmware_boot_keeps_strap_high_while_leaving_reset() {
        let seq = reset_sequence(BootMode::Firmware);
        assert!(seq.iter().all(|s| s.boot), "BOOT must never go low in firmware mode");
        // The H2 goes through reset exactly once, then is released.
        assert_eq!(seq.iter().map(|s| s.reset).collect::<Vec<_>>(), [true, false, true]);
        assert_eq!(seq[1].hold_ms, RESET_HOLD_MS);
        assert_eq!(seq[2].hold_ms, BOOT_SETTLE_MS);
    }

    #[test]
    fn download_mode_holds_strap_low_across_the_rising_edge() {
        let seq = reset_sequence(BootMode::Download);
        // The strap is low before reset falls and still low when reset rises.
        assert!(!seq[0].boot && !seq[1].boot && !seq[2].boot);
        assert!(seq[2].reset);
    }
}
