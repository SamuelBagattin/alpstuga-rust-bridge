//! HDLC-lite framing (RFC 1662 style), as used by Spinel over a UART.
//!
//! A frame is `payload ‖ FCS` where the FCS is the CRC-16/X.25 of the payload, sent
//! little-endian, then the whole thing is byte-stuffed and closed by a flag byte
//! (`0x7E`). The encoder escapes the same bytes as OpenThread's `Hdlc::Encoder`
//! (flag, escape, XON, XOFF and `0xF8`); the decoder accepts any escaped byte.

/// Frame delimiter.
pub const FLAG: u8 = 0x7E;
/// Escape prefix; the next byte is XOR-ed with [`ESCAPE_XOR`].
pub const ESCAPE: u8 = 0x7D;
/// Value XOR-ed into an escaped byte.
pub const ESCAPE_XOR: u8 = 0x20;

const XON: u8 = 0x11;
const XOFF: u8 = 0x13;
const SPECIAL: u8 = 0xF8;

/// CRC-16/X.25 (the HDLC FCS-16): reflected polynomial `0x8408`, init `0xFFFF`,
/// final XOR `0xFFFF`. `crc16_x25(b"123456789") == 0x906E`.
pub fn crc16_x25(data: &[u8]) -> u16 {
    !data.iter().fold(0xFFFF_u16, |crc, &b| fcs_update(crc, b))
}

fn fcs_update(mut crc: u16, byte: u8) -> u16 {
    crc ^= u16::from(byte);
    for _ in 0..8 {
        crc = if crc & 1 != 0 { (crc >> 1) ^ 0x8408 } else { crc >> 1 };
    }
    crc
}

fn needs_escape(b: u8) -> bool {
    matches!(b, FLAG | ESCAPE | XON | XOFF | SPECIAL)
}

/// The output buffer is too small for the encoded frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct BufferTooSmall;

/// Encodes `payload` as one frame into `out`: a leading flag (harmless, it flushes any
/// noise on the receiver side), the stuffed payload and FCS, and a closing flag.
/// Returns the number of bytes written.
pub fn encode(payload: &[u8], out: &mut [u8]) -> Result<usize, BufferTooSmall> {
    let mut w = Writer { out, n: 0 };
    w.raw(FLAG)?;
    for &b in payload {
        w.stuffed(b)?;
    }
    for b in crc16_x25(payload).to_le_bytes() {
        w.stuffed(b)?;
    }
    w.raw(FLAG)?;
    Ok(w.n)
}

struct Writer<'a> {
    out: &'a mut [u8],
    n: usize,
}

impl Writer<'_> {
    fn raw(&mut self, b: u8) -> Result<(), BufferTooSmall> {
        *self.out.get_mut(self.n).ok_or(BufferTooSmall)? = b;
        self.n += 1;
        Ok(())
    }

    fn stuffed(&mut self, b: u8) -> Result<(), BufferTooSmall> {
        if needs_escape(b) {
            self.raw(ESCAPE)?;
            self.raw(b ^ ESCAPE_XOR)
        } else {
            self.raw(b)
        }
    }
}

/// What [`Decoder::push`] reports for one input byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Event {
    /// Nothing complete yet.
    Pending,
    /// A frame closed with a valid FCS; its payload (FCS stripped) is
    /// `decoder.frame()`, valid until the next call to `push`.
    Frame,
    /// A frame closed but its FCS did not match: dropped.
    BadFcs,
    /// A frame was longer than the buffer: dropped up to the next flag.
    Overflow,
}

/// Streaming HDLC-lite decoder over a caller-provided buffer of `N` bytes.
///
/// Bytes outside a frame (line noise, the ROM boot banner of the radio printed at
/// another baud rate) only produce `BadFcs`/`Overflow` events and never a frame, since
/// a frame needs a matching CRC.
pub struct Decoder<const N: usize> {
    buf: [u8; N],
    len: usize,
    frame_len: usize,
    escaped: bool,
    overflowed: bool,
}

impl<const N: usize> Default for Decoder<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Decoder<N> {
    /// An empty decoder.
    pub const fn new() -> Self {
        Self { buf: [0; N], len: 0, frame_len: 0, escaped: false, overflowed: false }
    }

    /// Feeds one byte.
    pub fn push(&mut self, byte: u8) -> Event {
        match byte {
            FLAG => self.close(),
            ESCAPE => {
                self.escaped = true;
                Event::Pending
            }
            _ => {
                let b = if core::mem::take(&mut self.escaped) { byte ^ ESCAPE_XOR } else { byte };
                if self.len < N {
                    self.buf[self.len] = b;
                    self.len += 1;
                } else {
                    self.overflowed = true;
                }
                Event::Pending
            }
        }
    }

    /// Payload of the last frame reported by [`Event::Frame`].
    pub fn frame(&self) -> &[u8] {
        &self.buf[..self.frame_len]
    }

    fn close(&mut self) -> Event {
        let len = core::mem::take(&mut self.len);
        self.escaped = false;
        self.frame_len = 0;
        if core::mem::take(&mut self.overflowed) {
            return Event::Overflow;
        }
        match len {
            // Back-to-back flags (or a leading flag) delimit nothing.
            0 => Event::Pending,
            1..=2 => Event::BadFcs,
            _ => {
                let (payload, fcs) = self.buf[..len].split_at(len - 2);
                if crc16_x25(payload).to_le_bytes() == [fcs[0], fcs[1]] {
                    self.frame_len = len - 2;
                    Event::Frame
                } else {
                    Event::BadFcs
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all<const N: usize>(dec: &mut Decoder<N>, bytes: &[u8]) -> Vec<Result<Vec<u8>, Event>> {
        let mut out = Vec::new();
        for &b in bytes {
            match dec.push(b) {
                Event::Pending => {}
                Event::Frame => out.push(Ok(dec.frame().to_vec())),
                e => out.push(Err(e)),
            }
        }
        out
    }

    #[test]
    fn crc_check_value() {
        assert_eq!(crc16_x25(b"123456789"), 0x906E);
        assert_eq!(crc16_x25(b""), 0x0000);
    }

    #[test]
    fn encodes_plain_frame() {
        let mut out = [0u8; 16];
        let n = encode(&[0x81, 0x02, 0x02], &mut out).unwrap();
        let fcs = crc16_x25(&[0x81, 0x02, 0x02]).to_le_bytes();
        assert_eq!(&out[..n], &[FLAG, 0x81, 0x02, 0x02, fcs[0], fcs[1], FLAG]);
    }

    #[test]
    fn escapes_special_bytes() {
        let mut out = [0u8; 32];
        let payload = [0x7E, 0x7D, 0x11, 0x13, 0xF8, 0x42];
        let n = encode(&payload, &mut out).unwrap();
        assert_eq!(&out[1..11], &[0x7D, 0x5E, 0x7D, 0x5D, 0x7D, 0x31, 0x7D, 0x33, 0x7D, 0xD8]);
        assert_eq!(out[11], 0x42);
        // No raw flag or escape byte inside the frame body.
        assert!(out[1..n - 1].iter().all(|&b| b != FLAG));
    }

    #[test]
    fn round_trip_all_byte_values() {
        let payload: Vec<u8> = (0..=255u8).collect();
        let mut out = [0u8; 600];
        let n = encode(&payload, &mut out).unwrap();
        let mut dec = Decoder::<300>::new();
        assert_eq!(decode_all(&mut dec, &out[..n]), vec![Ok(payload)]);
    }

    #[test]
    fn reports_buffer_too_small() {
        let mut out = [0u8; 5];
        assert_eq!(encode(&[1, 2, 3], &mut out), Err(BufferTooSmall));
    }

    #[test]
    fn rejects_corrupted_frame_then_recovers() {
        let mut out = [0u8; 16];
        let n = encode(&[0x80, 0x06, 0x00, 0x70], &mut out).unwrap();
        let mut bad = out[..n].to_vec();
        bad[2] ^= 0x01;
        let mut stream = bad;
        stream.extend_from_slice(&out[..n]);
        let mut dec = Decoder::<64>::new();
        assert_eq!(decode_all(&mut dec, &stream), vec![Err(Event::BadFcs), Ok(vec![0x80, 0x06, 0x00, 0x70])]);
    }

    #[test]
    fn noise_never_yields_a_frame() {
        // An ASCII boot banner, as the ESP32-H2 ROM prints it at 115200 baud.
        let banner = b"ESP-ROM:esp32h2-20221101\r\nBuild:Nov  1 2022\r\nrst:0x1 (POWERON),boot:0xc (SPI_FAST_FLASH_BOOT)\r\n";
        let mut dec = Decoder::<32>::new();
        let mut stream = banner.to_vec();
        stream.push(FLAG);
        assert!(decode_all(&mut dec, &stream).iter().all(|r| r.is_err()));
    }

    #[test]
    fn overflow_is_reported_and_dropped() {
        let mut out = [0u8; 64];
        let n = encode(&[0xAA; 20], &mut out).unwrap();
        let mut dec = Decoder::<8>::new();
        let mut stream = out[..n].to_vec();
        let m = encode(&[1, 2], &mut out).unwrap();
        stream.extend_from_slice(&out[..m]);
        assert_eq!(decode_all(&mut dec, &stream), vec![Err(Event::Overflow), Ok(vec![1, 2])]);
    }
}
