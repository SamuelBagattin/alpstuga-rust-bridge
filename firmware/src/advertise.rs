//! The bridge's own Matter operational service on the mesh (stage R5).
//!
//! The ALPSTUGA resumes its subscriptions by itself after a restart, by opening CASE
//! towards its controller; for that it must resolve the bridge as
//! `<CompressedFabricID>-<NodeID>._matter._tcp` by DNS-SD on the Thread network. Our node
//! is also the network's SRP server, and OpenThread's SRP server has no API to add a
//! local record. So OpenThread's SRP *client*, on the same node, registers the bridge
//! with its own server (OpenThread's unit tests do the same), and OpenThread's DNS-SD
//! server (started with the interface) answers the device's queries from the server's
//! table:
//! - host: the factory EUI-64 in 16 upper-case hex digits (as connectedhomeip names
//!   hosts), with the addresses OpenThread picks (the ML-EID on our network);
//! - service `_matter._tcp`, instance `<CFID>-<NodeID>` (upper-case hex), sub-type
//!   `_I<CFID>`, port 5540;
//! - no TXT entries: rs-matter uses the Matter default MRP intervals, which is what a
//!   peer assumes when `SII`/`SAI`/`SAT` are absent.
//!
//! The client starts by itself (auto-start: it waits for our SRP server in the network
//! data and follows its port, which changes at each reboot). Every string and the service
//! structure are given to OpenThread for good: they live in PSRAM and never move.

use core::ffi::{CStr, c_char};
use core::fmt::Write as _;
use core::sync::atomic::{AtomicBool, Ordering};

use defmt::{info, warn};
use openthread::{OpenThread, sys};

/// Everything OpenThread keeps a pointer to.
struct Records {
    host: [u8; 17],
    instance: [u8; 34],
    subtype: [u8; 19],
    subtypes: [*const c_char; 2],
    service: sys::otSrpClientService,
}

static STARTED: AtomicBool = AtomicBool::new(false);

const SERVICE: &CStr = c"_matter._tcp";

/// Copies `s` into `buf` with a terminating NUL (truncated if needed).
fn put_c(buf: &mut [u8], s: &str) {
    let n = s.len().min(buf.len() - 1);
    buf[..n].copy_from_slice(&s.as_bytes()[..n]);
    buf[n] = 0;
}

/// Registers the bridge's operational service with our own SRP server, once per boot.
pub fn register(ot: &OpenThread<'static>, compressed_fabric_id: u64, node_id: u64) {
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let r: &'static mut Records = crate::pairing::psram_uninit::<Records>().write(Records {
        host: [0; 17],
        instance: [0; 34],
        subtype: [0; 19],
        subtypes: [core::ptr::null(); 2],
        service: sys::otSrpClientService::default(),
    });
    let eui = ot.with_instance(|i| {
        let mut e = sys::otExtAddress { m8: [0; 8] };
        // SAFETY: `e` outlives the call.
        unsafe { sys::otLinkGetFactoryAssignedIeeeEui64(i, &mut e) };
        e.m8
    });
    let mut s: heapless::String<40> = heapless::String::new();
    let _ = write!(s, "{:016X}", u64::from_be_bytes(eui));
    put_c(&mut r.host, &s);
    s.clear();
    let _ = write!(s, "{compressed_fabric_id:016X}-{node_id:016X}");
    put_c(&mut r.instance, &s);
    s.clear();
    let _ = write!(s, "_I{compressed_fabric_id:016X}");
    put_c(&mut r.subtype, &s);
    r.subtypes = [r.subtype.as_ptr().cast(), core::ptr::null()];
    r.service.mName = SERVICE.as_ptr();
    r.service.mInstanceName = r.instance.as_ptr().cast();
    r.service.mSubTypeLabels = r.subtypes.as_ptr();
    r.service.mTxtEntries = core::ptr::null();
    r.service.mNumTxtEntries = 0;
    r.service.mPort = crate::mesh::PORT;
    let service: *mut sys::otSrpClientService = &raw mut r.service;
    let host: *const c_char = r.host.as_ptr().cast();
    let (e_host, e_addr, e_svc) = ot.with_instance(|i| {
        // SAFETY: every pointer refers to `Records`, leaked in PSRAM and never moved or
        // written again: OpenThread may keep them for good.
        unsafe {
            let e_host = sys::otSrpClientSetHostName(i, host);
            let e_addr = sys::otSrpClientEnableAutoHostAddress(i);
            let e_svc = sys::otSrpClientAddService(i, service);
            sys::otSrpClientEnableAutoStartMode(i, None, core::ptr::null_mut());
            (e_host, e_addr, e_svc)
        }
    });
    let name = core::str::from_utf8(&r.instance[..33]).unwrap_or("?");
    if e_host == 0 && e_addr == 0 && e_svc == 0 {
        info!("advertise: {}._matter._tcp (sub-type _I{:016X}, port {}) handed to our SRP client", name, compressed_fabric_id, crate::mesh::PORT);
    } else {
        warn!("advertise: SRP client refused: host name {}, addresses {}, service {}", e_host, e_addr, e_svc);
    }
}

/// The SRP client's host state, and DNS-SD queries our server answered from the SRP
/// table, for the status line.
pub fn state(ot: &OpenThread<'static>) -> (&'static str, u32) {
    ot.with_instance(|i| {
        // SAFETY: OpenThread returns pointers to its own long-lived state and to static
        // NUL-terminated strings.
        unsafe {
            let info = sys::otSrpClientGetHostInfo(i);
            let state = if info.is_null() || !STARTED.load(Ordering::Acquire) {
                "off"
            } else {
                let p = sys::otSrpClientItemStateToString((*info).mState);
                if p.is_null() { "?" } else { CStr::from_ptr(p).to_str().unwrap_or("?") }
            };
            let c = sys::otDnssdGetCounters(i);
            let resolved = if c.is_null() { 0 } else { (*c).mResolvedBySrp };
            (state, resolved)
        }
    })
}
