//! Compact trace of IPv4 TCP segments on one port (feature `frame-trace`, off by
//! default). alpstuga-bridge addition for diagnosing the link without a packet capture:
//! one defmt line per segment with direction, flags, sequence numbers and length.

/// Port whose segments are traced (the HTTP server).
const PORT: u16 = 80;

pub(crate) fn frame(dir: &str, f: &[u8]) {
    if f.len() < 54 || f[12..14] != [0x08, 0x00] || f[23] != 6 {
        return;
    }
    let ihl = ((f[14] & 0x0f) as usize) * 4;
    let total = u16::from_be_bytes([f[16], f[17]]) as usize;
    let t = 14 + ihl;
    if f.len() < t + 20 {
        return;
    }
    let sport = u16::from_be_bytes([f[t], f[t + 1]]);
    let dport = u16::from_be_bytes([f[t + 2], f[t + 3]]);
    if sport != PORT && dport != PORT {
        return;
    }
    let seq = u32::from_be_bytes([f[t + 4], f[t + 5], f[t + 6], f[t + 7]]);
    let ack = u32::from_be_bytes([f[t + 8], f[t + 9], f[t + 10], f[t + 11]]);
    let doff = ((f[t + 12] >> 4) as usize) * 4;
    let fl = f[t + 13];
    let len = total.saturating_sub(ihl + doff);
    defmt::info!(
        "tcp {=str} {=u16}->{=u16} {=str}{=str}{=str}{=str}{=str} seq {=u32} ack {=u32} len {=usize}",
        dir,
        sport,
        dport,
        if fl & 0x02 != 0 { "S" } else { "" },
        if fl & 0x01 != 0 { "F" } else { "" },
        if fl & 0x04 != 0 { "R" } else { "" },
        if fl & 0x08 != 0 { "P" } else { "" },
        if fl & 0x10 != 0 { "." } else { "" },
        seq,
        ack,
        len
    );
}
