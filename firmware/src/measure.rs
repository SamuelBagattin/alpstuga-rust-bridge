//! The measurement store and the subscription state machine (stage R5), shared between
//! the Matter task that feeds them (`subscribe.rs`) and the HTTP handlers that read them
//! (stage R6, `http.rs`).
//!
//! Both live behind one blocking mutex. A reader copies the store's snapshot and the
//! subscription's status out (both `Copy`, a few hundred bytes), releases the lock, then
//! renders: no lock is ever held across an `await` or while a response is written.

use core::cell::RefCell;

use alpstuga_bridge_core::store::{Snapshot, Store};
use alpstuga_bridge_core::subscription::{Config, Status, Subscription};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::Instant;

struct Shared {
    store: Store,
    sub: Subscription,
}

static SHARED: Mutex<CriticalSectionRawMutex, RefCell<Shared>> =
    Mutex::new(RefCell::new(Shared { store: Store::new(), sub: Subscription::new(Config::DEFAULT) }));

/// The clock of the store and of the state machine: milliseconds since boot.
pub fn now_ms() -> u64 {
    Instant::now().as_millis()
}

/// The store's snapshot and the subscription's status, as of `now_ms`.
pub fn views(now_ms: u64) -> (Snapshot, Status) {
    SHARED.lock(|s| {
        let s = s.borrow();
        (s.store.snapshot(now_ms), s.sub.status(now_ms))
    })
}

/// Runs `f` with the store and the state machine, under the lock. `f` must not block.
pub fn with<R>(f: impl FnOnce(&mut Store, &mut Subscription) -> R) -> R {
    SHARED.lock(|s| {
        let mut s = s.borrow_mut();
        let Shared { store, sub } = &mut *s;
        f(store, sub)
    })
}
