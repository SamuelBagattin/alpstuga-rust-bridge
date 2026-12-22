//! Heap setup and PSRAM checks.

use alloc::vec::Vec;
use defmt::{error, info, warn};
use esp_alloc::MemoryCapability;
use esp_hal::peripherals::PSRAM;

/// The main stack (the thread-mode executor and every interrupt it takes) is what is
/// left of the internal DRAM after `.data` and `.bss`. It is painted at boot so that
/// the heartbeat can report how much of it was never touched.
const STACK_PAINT: u32 = 0x5AC3_5AC3;
/// Bytes left alone above the stack guard word (esp-hal's watchpoint).
const STACK_GUARD_MARGIN: usize = 256;

unsafe extern "C" {
    static _stack_end_cpu0: u32;
    static _stack_start_cpu0: u32;
}

/// (lowest, highest) address of the main stack; it grows down from the highest.
fn stack_bounds() -> (usize, usize) {
    (&raw const _stack_end_cpu0 as usize, &raw const _stack_start_cpu0 as usize)
}

/// Size of the main stack, in bytes.
pub fn stack_size() -> usize {
    let (lo, hi) = stack_bounds();
    hi - lo
}

/// Fills the unused part of the main stack with a pattern. Call once, early.
pub fn paint_stack() {
    let marker = 0u32;
    let sp = core::ptr::addr_of!(marker) as usize;
    let (lo, _) = stack_bounds();
    let from = (lo + STACK_GUARD_MARGIN) & !3;
    let to = sp.saturating_sub(1024) & !3;
    // Interrupts push their frames below the stack pointer: keep them out while painting.
    critical_section::with(|_| {
        let mut a = from;
        while a < to {
            // SAFETY: inside the main stack, below the live frames (1 KiB margin under
            // the current stack pointer), interrupts masked.
            unsafe { (a as *mut u32).write_volatile(STACK_PAINT) };
            a += 4;
        }
    });
}

/// Bytes at the bottom of the main stack that were never written since `paint_stack`:
/// the stack's low-water margin.
pub fn stack_never_used() -> usize {
    let (lo, hi) = stack_bounds();
    let from = (lo + STACK_GUARD_MARGIN) & !3;
    let mut a = from;
    // SAFETY: reads inside the main stack.
    while a < hi && unsafe { (a as *const u32).read_volatile() } == STACK_PAINT {
        a += 4;
    }
    a - lo
}

/// Size of the PSRAM self-test allocation: far larger than the internal heap, so it
/// can only be served from PSRAM.
const SELF_TEST_BYTES: usize = 1024 * 1024;

/// Maps the PSRAM and hands it to the heap allocator.
pub fn init_psram(psram: PSRAM<'static>) {
    let psram = esp_hal::psram::Psram::new(psram, Default::default());
    let (start, size) = psram.raw_parts();
    if size == 0 {
        warn!("PSRAM: none detected");
        return;
    }
    info!("PSRAM: {} KiB mapped at {:#010x}", size / 1024, start as usize);
    esp_alloc::psram_allocator!(&psram);
}

/// Free heap bytes: (internal RAM, PSRAM).
pub fn free_bytes() -> (usize, usize) {
    (
        esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into()),
        esp_alloc::HEAP.free_caps(MemoryCapability::External.into()),
    )
}

/// Allocates a 1 MiB buffer (necessarily in PSRAM), writes a position-dependent pattern
/// and reads it back. Proves the PSRAM is wired, mapped and served by the heap.
pub fn psram_self_test() {
    let before = free_bytes();
    let mut buf: Vec<u32> = Vec::with_capacity(SELF_TEST_BYTES / 4);
    let addr = buf.as_ptr() as usize;
    for i in 0..SELF_TEST_BYTES / 4 {
        buf.push((i as u32).wrapping_mul(0x9E37_79B9) ^ 0xA5A5_5A5A);
    }
    let bad = buf
        .iter()
        .enumerate()
        .filter(|&(i, &v)| v != (i as u32).wrapping_mul(0x9E37_79B9) ^ 0xA5A5_5A5A)
        .count();
    let during = free_bytes();
    drop(buf);
    // The S3 maps external RAM in the data bus window 0x3C00_0000..0x3E00_0000.
    let in_psram = (0x3C00_0000..0x3E00_0000).contains(&addr);
    if bad == 0 && in_psram {
        info!(
            "PSRAM self-test OK: {} KiB at {:#010x}, pattern verified (PSRAM free {} -> {} -> {} B)",
            SELF_TEST_BYTES / 1024,
            addr,
            before.1,
            during.1,
            free_bytes().1
        );
    } else {
        error!("PSRAM self-test FAILED: buffer at {:#010x} (in PSRAM window: {}), {} bad words", addr, in_psram, bad);
    }
}
