//! Matter over our Thread network (stage R4): a UDP socket on OpenThread's IPv6 stack,
//! the SRP server's host table, and the neighbour table.
//!
//! **UDP.** The `openthread` crate's `UdpSocket` (0.5.0) keeps a single receive slot
//! (a second datagram arriving before the first is read is dropped without a log), leaks
//! message buffers when a send fails, and needs `OpenThread::new_with_udp`. This module
//! uses OpenThread's C API instead: `otUdpOpen`/`otUdpBind` on port 5540, a receive
//! callback that copies each datagram into a queue of [`QUEUE`] slots (in PSRAM), and a
//! send that frees the message on every error path. [`OtUdp`] implements rs-matter's
//! `NetworkSend`/`NetworkReceive`.
//!
//! Everything here runs on the thread-mode executor, like OpenThread itself: the instance
//! is only touched inside `with_instance`, never across an `.await`, and the receive
//! callback (which runs inside OpenThread's own processing) only copies and queues.

use core::cell::UnsafeCell;
use core::ffi::{CStr, c_void};
use core::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
use core::sync::atomic::{AtomicU32, Ordering};

use defmt::{info, warn};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use openthread::{OpenThread, sys};
use rs_matter::error::{Error as MatterError, ErrorCode};
use rs_matter::transport::network::{Address, NetworkReceive, NetworkSend};
use rs_matter::transport::session::PeerMrpParams;

/// Matter's UDP port.
pub const PORT: u16 = 5540;
/// Largest UDP payload over Thread: 1280 (IPv6 MTU) − 40 (IPv6) − 8 (UDP).
const MAX_DATAGRAM: usize = 1232;
/// Received datagrams waiting for rs-matter.
const QUEUE: usize = 4;

// --- The OpenThread handle for other tasks -------------------------------------------

struct OtSlot(UnsafeCell<Option<OpenThread<'static>>>);
// SAFETY: only touched from tasks of the thread-mode executor (`publish` from
// `thread::run`, `handle` from the pairing task), which never run concurrently.
unsafe impl Sync for OtSlot {}

static OT: OtSlot = OtSlot(UnsafeCell::new(None));
static OT_READY: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Makes OpenThread available to [`handle`] (called once OpenThread runs).
pub fn publish(ot: OpenThread<'static>) {
    // SAFETY: see `OtSlot`.
    unsafe { *OT.0.get() = Some(ot) };
    OT_READY.signal(());
}

/// Waits until OpenThread runs and returns a handle on it.
pub async fn handle() -> OpenThread<'static> {
    loop {
        // SAFETY: see `OtSlot`.
        if let Some(ot) = unsafe { (*OT.0.get()).clone() } {
            return ot;
        }
        OT_READY.wait().await;
    }
}

// --- UDP ---------------------------------------------------------------------------------

struct Datagram {
    len: u16,
    peer: [u8; 16],
    port: u16,
    data: [u8; MAX_DATAGRAM],
}

type Queue = Channel<CriticalSectionRawMutex, Datagram, QUEUE>;

/// Datagrams dropped: queue full or too large.
static DROPPED: AtomicU32 = AtomicU32::new(0);

pub struct OtUdp {
    ot: OpenThread<'static>,
    socket: *mut sys::otUdpSocket,
    queue: &'static Queue,
}

impl OtUdp {
    /// Opens the socket and binds it to port 5540 on the Thread interface.
    pub fn open(ot: OpenThread<'static>) -> Option<&'static OtUdp> {
        let socket: &'static mut sys::otUdpSocket =
            // SAFETY: a plain C struct, all-zero is its "closed" state.
            crate::pairing::psram_uninit::<sys::otUdpSocket>().write(unsafe { core::mem::zeroed() });
        let queue: &'static Queue = crate::pairing::psram_uninit::<Queue>().write(Channel::new());
        let socket: *mut sys::otUdpSocket = socket;
        let ctx = queue as *const Queue as *mut c_void;
        let err = ot.with_instance(|i| {
            // SAFETY: `i` is the live instance; the socket never moves (PSRAM, for good)
            // and the context outlives it.
            unsafe {
                let e = sys::otUdpOpen(i, socket, Some(on_receive), ctx);
                if e != 0 {
                    return e;
                }
                // SAFETY: all-zero is the unspecified address `::`.
                let name = sys::otSockAddr { mAddress: core::mem::zeroed(), mPort: PORT };
                sys::otUdpBind(i, socket, &name, sys::otNetifIdentifier_OT_NETIF_THREAD_INTERNAL)
            }
        });
        if err != 0 {
            warn!("mesh: UDP socket on port {} failed: otError {}", PORT, err);
            return None;
        }
        info!("mesh: UDP socket bound to [::]:{} on the Thread interface", PORT);
        let udp: &'static OtUdp = crate::pairing::psram_uninit::<OtUdp>().write(OtUdp { ot, socket, queue });
        Some(udp)
    }

    /// Datagrams dropped since boot.
    pub fn dropped() -> u32 {
        DROPPED.load(Ordering::Relaxed)
    }

    /// Sends a marker datagram to our own mesh-local EID on port 5540 (then, if it does
    /// not come back, to the realm-local all-nodes group `ff03::1`) and waits for it in
    /// the receive queue: bind, send, OpenThread's delivery, the callback and the queue,
    /// end to end. Only while rs-matter does not read the queue (no device commissioned).
    pub async fn self_test(&self) {
        let eid = self.ot.with_instance(|i| {
            // SAFETY: `i` is the live instance; the returned address lives in it.
            unsafe { (*sys::otThreadGetMeshLocalEid(i)).mFields.m8 }
        });
        let mut stale = 0;
        while self.queue.try_receive().is_ok() {
            stale += 1;
        }
        let marker: &[u8] = b"alpstuga-bridge UDP self-test";
        let groups: [(&str, [u8; 16]); 2] = [("own ML-EID", eid), ("ff03::1", Ipv6Addr::new(0xff03, 0, 0, 0, 0, 0, 0, 1).octets())];
        for (what, dst) in groups {
            let t = embassy_time::Instant::now();
            if self.send(marker, &SocketAddrV6::new(Ipv6Addr::from(dst), PORT, 0, 0)).is_err() {
                continue;
            }
            match embassy_time::with_timeout(embassy_time::Duration::from_secs(1), self.queue.receive()).await {
                Ok(d) if &d.data[..usize::from(d.len)] == marker => {
                    info!(
                        "mesh: UDP self-test OK via {}: {} B sent to [{}]:{} and received in {} ms from [{}]:{} ({} stale datagram(s) drained, {} dropped since boot)",
                        what,
                        marker.len(),
                        Ipv6Addr::from(dst),
                        PORT,
                        t.elapsed().as_millis(),
                        Ipv6Addr::from(d.peer),
                        d.port,
                        stale,
                        Self::dropped()
                    );
                    return;
                }
                Ok(d) => warn!("mesh: UDP self-test via {}: received {} B that are not the marker", what, d.len),
                Err(_) => warn!("mesh: UDP self-test via {}: nothing back within 1 s", what),
            }
        }
        warn!("mesh: UDP self-test FAILED");
    }

    fn send(&self, data: &[u8], dst: &SocketAddrV6) -> Result<(), MatterError> {
        let len = u16::try_from(data.len()).map_err(|_| ErrorCode::NoSpace)?;
        let err = self.ot.with_instance(|i| {
            // SAFETY: `i` is the live instance; on every error path the message is ours
            // to free (OpenThread's ownership rule for otMessageAppend/otUdpSend).
            unsafe {
                let msg = sys::otUdpNewMessage(i, core::ptr::null());
                if msg.is_null() {
                    return 3; // OT_ERROR_NO_BUFS
                }
                let e = sys::otMessageAppend(msg, data.as_ptr() as *const c_void, len);
                if e != 0 {
                    sys::otMessageFree(msg);
                    return e;
                }
                let mut info: sys::otMessageInfo = core::mem::zeroed();
                info.mPeerAddr.mFields.m8 = dst.ip().octets();
                info.mPeerPort = dst.port();
                let e = sys::otUdpSend(i, self.socket, msg, &info);
                if e != 0 {
                    sys::otMessageFree(msg);
                }
                e
            }
        });
        if err != 0 {
            warn!("mesh: UDP send of {} B to [{}]:{} failed: otError {}", data.len(), dst.ip(), dst.port(), err);
            return Err(ErrorCode::NoNetworkInterface.into());
        }
        Ok(())
    }
}

/// OpenThread's receive callback: copy the payload, queue it, return (OpenThread frees
/// the message afterwards).
unsafe extern "C" fn on_receive(ctx: *mut c_void, msg: *mut sys::otMessage, info: *const sys::otMessageInfo) {
    // SAFETY: `ctx` is the `Queue` given to `otUdpOpen`, alive for good; `msg` and `info`
    // are valid for the duration of the call.
    unsafe {
        let queue = &*(ctx as *const Queue);
        let off = sys::otMessageGetOffset(msg);
        let len = sys::otMessageGetLength(msg).saturating_sub(off);
        if usize::from(len) > MAX_DATAGRAM {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let mut d = Datagram { len, peer: (*info).mPeerAddr.mFields.m8, port: (*info).mPeerPort, data: [0; MAX_DATAGRAM] };
        let n = sys::otMessageRead(msg, off, d.data.as_mut_ptr() as *mut c_void, len);
        d.len = n;
        if queue.try_send(d).is_err() {
            DROPPED.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl NetworkSend for &OtUdp {
    async fn send_to(&mut self, data: &[u8], addr: Address) -> Result<(), MatterError> {
        match addr {
            Address::Udp(SocketAddr::V6(a)) => self.send(data, &a),
            _ => Err(ErrorCode::NoNetworkInterface.into()),
        }
    }
}

impl NetworkReceive for &OtUdp {
    async fn wait_available(&mut self) -> Result<(), MatterError> {
        self.queue.ready_to_receive().await;
        Ok(())
    }

    async fn recv_from(&mut self, buffer: &mut [u8]) -> Result<(usize, Address), MatterError> {
        let d = self.queue.receive().await;
        let n = usize::from(d.len).min(buffer.len());
        buffer[..n].copy_from_slice(&d.data[..n]);
        let peer = SocketAddrV6::new(Ipv6Addr::from(d.peer), d.port, 0, 0);
        Ok((n, Address::Udp(SocketAddr::V6(peer))))
    }
}

// --- The SRP server's host table ----------------------------------------------------

/// A node's operational service, as registered with our SRP server.
#[derive(Clone, Copy)]
pub struct Operational {
    pub address: [u8; 16],
    pub port: u16,
    pub mrp: PeerMrpParams,
}

/// Looks for the service instance `label` (`<CFID>-<NodeID>`) of type `_matter._tcp`
/// among the SRP server's live registrations.
pub fn srp_find(ot: &OpenThread<'static>, label: &str) -> Option<Operational> {
    ot.with_instance(|i| {
        // SAFETY: host and service pointers are only used inside this call (leases may
        // expire between calls); every C string is NUL-terminated by OpenThread.
        unsafe {
            let mut host = sys::otSrpServerGetNextHost(i, core::ptr::null());
            while !host.is_null() {
                if !sys::otSrpServerHostIsDeleted(host) {
                    let mut svc = sys::otSrpServerHostGetNextService(host, core::ptr::null());
                    while !svc.is_null() {
                        if !sys::otSrpServerServiceIsDeleted(svc) && is_matter(svc) && label_is(svc, label) {
                            if let Some(address) = best_address(host) {
                                let mut txt_len: u16 = 0;
                                let txt = sys::otSrpServerServiceGetTxtData(svc, &mut txt_len);
                                let txt = if txt.is_null() { &[][..] } else { core::slice::from_raw_parts(txt, usize::from(txt_len)) };
                                return Some(Operational { address, port: sys::otSrpServerServiceGetPort(svc), mrp: parse_txt(txt) });
                            }
                        }
                        svc = sys::otSrpServerHostGetNextService(host, svc);
                    }
                }
                host = sys::otSrpServerGetNextHost(i, host);
            }
            None
        }
    })
}

/// Logs every live SRP registration (host name, services, addresses): public names.
pub fn srp_log(ot: &OpenThread<'static>) {
    ot.with_instance(|i| {
        // SAFETY: as in `srp_find`.
        unsafe {
            let mut host = sys::otSrpServerGetNextHost(i, core::ptr::null());
            let mut n = 0;
            while !host.is_null() {
                if !sys::otSrpServerHostIsDeleted(host) {
                    n += 1;
                    let name = cstr(sys::otSrpServerHostGetFullName(host));
                    let mut naddr: u8 = 0;
                    let addrs = sys::otSrpServerHostGetAddresses(host, &mut naddr);
                    info!("mesh: SRP host {} ({} address(es))", name, naddr);
                    for k in 0..usize::from(naddr) {
                        info!("mesh:   address {}", Ipv6Addr::from((*addrs.add(k)).mFields.m8));
                    }
                    let mut svc = sys::otSrpServerHostGetNextService(host, core::ptr::null());
                    while !svc.is_null() {
                        if !sys::otSrpServerServiceIsDeleted(svc) {
                            info!(
                                "mesh:   service {} port {}",
                                cstr(sys::otSrpServerServiceGetInstanceName(svc)),
                                sys::otSrpServerServiceGetPort(svc)
                            );
                        }
                        svc = sys::otSrpServerHostGetNextService(host, svc);
                    }
                }
                host = sys::otSrpServerGetNextHost(i, host);
            }
            if n == 0 {
                info!("mesh: SRP server has no registration");
            }
        }
    })
}

unsafe fn cstr<'a>(p: *const core::ffi::c_char) -> &'a str {
    if p.is_null() {
        return "";
    }
    // SAFETY: OpenThread's strings are NUL-terminated and live for the call.
    unsafe { CStr::from_ptr(p) }.to_str().unwrap_or("?")
}

unsafe fn is_matter(svc: *const sys::otSrpServerService) -> bool {
    // SAFETY: valid service pointer (caller).
    let name = unsafe { cstr(sys::otSrpServerServiceGetServiceName(svc)) };
    name.starts_with("_matter._tcp.")
}

unsafe fn label_is(svc: *const sys::otSrpServerService, label: &str) -> bool {
    // SAFETY: valid service pointer (caller).
    let got = unsafe { cstr(sys::otSrpServerServiceGetInstanceLabel(svc)) };
    got.eq_ignore_ascii_case(label)
}

/// The host's first address that is not link-local (an ML-EID or an OMR address).
unsafe fn best_address(host: *const sys::otSrpServerHost) -> Option<[u8; 16]> {
    let mut n: u8 = 0;
    // SAFETY: valid host pointer (caller); `n` addresses follow the returned pointer.
    unsafe {
        let addrs = sys::otSrpServerHostGetAddresses(host, &mut n);
        (0..usize::from(n)).map(|k| (*addrs.add(k)).mFields.m8).find(|a| !(a[0] == 0xfe && a[1] & 0xc0 == 0x80))
    }
}

/// SII/SAI/SAT from the service's TXT record.
fn parse_txt(txt: &[u8]) -> PeerMrpParams {
    let (sii, sai, sat) = alpstuga_bridge_core::commissioning::parse_mrp_txt(txt);
    PeerMrpParams { sii, sai, sat }
}

// --- Neighbours ---------------------------------------------------------------------------

/// One neighbour of the bridge (a child or a router in radio range).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Neighbour {
    pub rloc16: u16,
    pub ext_address: u64,
    pub is_child: bool,
}

/// Logs the neighbour table.
pub fn neighbours_log(ot: &OpenThread<'static>) {
    let n = neighbours(ot);
    info!("mesh: {} neighbour(s)", n.len());
    for x in &n {
        info!("mesh:   RLOC16 0x{:04x}, ext address {:016x}, {}", x.rloc16, x.ext_address, if x.is_child { "child" } else { "router" });
    }
}

/// The bridge's neighbour table.
pub fn neighbours(ot: &OpenThread<'static>) -> heapless::Vec<Neighbour, 16> {
    let mut v = heapless::Vec::new();
    ot.neighbor_table(|n| {
        let _ = v.push(Neighbour { rloc16: n.rloc16, ext_address: n.ext_address, is_child: n.is_child });
    });
    v
}
