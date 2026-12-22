//! A power-loss-safe store for one small blob in a NOR flash partition.
//!
//! The bridge keeps OpenThread's settings (the active dataset, frame counters, the SRP
//! server's state…) as one blob of at most a few KiB, rewritten whole when it changes.
//! This module stores that blob in a partition of `N` erase sectors:
//!
//! - each sector holds at most one **record**: a 16-byte header (magic, sequence number,
//!   payload length, CRC-32) followed by the payload, padded to a whole word;
//! - a save goes to the sector **after** the newest valid record (round robin, so the
//!   erase cycles are spread over the whole partition), which is erased first, then the
//!   payload is written, and the header last;
//! - a load scans every sector and keeps the valid record with the highest sequence
//!   number. A record is valid only if its magic, its length and its CRC (over the
//!   sequence number, the length and the payload) all check out.
//!
//! The sector holding the newest record is never erased by a save, so a power loss at
//! any point of a save leaves either the previous blob or the new one — never a mix,
//! never nothing (the host tests cut the power at every step of a save and check it).
//! Leftover data in the partition (it is not erased when the firmware is flashed) is
//! ignored: it fails the magic or CRC check.
//!
//! The flash is reached through the `embedded-storage` NOR flash traits, which the
//! firmware gets from `esp-bootloader-esp-idf`'s partition regions.

use embedded_storage::nor_flash::{NorFlash, ReadNorFlash};

/// Record magic: `"ABS1"` little-endian (alpstuga-bridge store, format 1).
pub const MAGIC: u32 = u32::from_le_bytes(*b"ABS1");
/// Size of a record header.
pub const HEADER_LEN: usize = 16;

/// What can go wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Error<E> {
    /// The flash driver failed.
    Flash(E),
    /// The payload does not fit in one sector.
    TooLarge,
    /// The partition geometry is unusable (no whole sector, or a sector size that is
    /// not a multiple of the write size).
    Geometry,
}

impl<E> From<E> for Error<E> {
    fn from(e: E) -> Self {
        Error::Flash(e)
    }
}

/// Where the newest valid record is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Head {
    /// Index of the sector holding it.
    pub sector: u32,
    /// Its sequence number.
    pub seq: u32,
    /// Length of its payload.
    pub len: usize,
}

/// The blob store over one partition.
pub struct BlobStore<F> {
    flash: F,
    sector_size: u32,
    sectors: u32,
    head: Option<Head>,
}

impl<F: NorFlash> BlobStore<F> {
    /// Wraps a partition. Call [`BlobStore::load`] before saving, so the store knows
    /// where the newest record is (otherwise the first save may land in its sector).
    pub fn new(flash: F) -> Result<Self, Error<F::Error>> {
        let sector_size = u32::try_from(F::ERASE_SIZE).map_err(|_| Error::Geometry)?;
        let sectors = u32::try_from(flash.capacity()).map_err(|_| Error::Geometry)? / sector_size.max(1);
        let header_ok = HEADER_LEN.is_multiple_of(F::WRITE_SIZE) && HEADER_LEN.is_multiple_of(F::READ_SIZE);
        let words_ok = F::ERASE_SIZE.is_multiple_of(F::WRITE_SIZE) && F::ERASE_SIZE.is_multiple_of(F::READ_SIZE);
        if sectors == 0 || !words_ok || !header_ok {
            return Err(Error::Geometry);
        }
        Ok(Self { flash, sector_size, sectors, head: None })
    }

    /// Largest payload a record can hold.
    pub fn max_payload(&self) -> usize {
        self.sector_size as usize - HEADER_LEN
    }

    /// Number of sectors the records rotate over.
    pub fn sectors(&self) -> u32 {
        self.sectors
    }

    /// The newest valid record found by the last [`BlobStore::load`] or written by the
    /// last [`BlobStore::save`].
    pub fn head(&self) -> Option<Head> {
        self.head
    }

    /// Scans the partition and copies the newest valid payload into `buf`.
    ///
    /// Returns its length, or `None` if the partition holds no valid record (first
    /// boot).
    ///
    /// # Panics
    ///
    /// If `buf` is shorter than [`BlobStore::max_payload`].
    pub fn load(&mut self, buf: &mut [u8]) -> Result<Option<usize>, Error<F::Error>> {
        assert!(buf.len() >= self.max_payload(), "load buffer smaller than a sector's payload");
        self.head = None;
        for sector in 0..self.sectors {
            let base = sector * self.sector_size;
            let mut raw = [0u8; HEADER_LEN];
            self.flash.read(base, &mut raw)?;
            let Some((seq, len, crc)) = parse_header(&raw) else { continue };
            if len > self.max_payload() || self.head.is_some_and(|h| h.seq >= seq) {
                continue;
            }
            self.read_payload(sector, len, buf)?;
            if record_crc(seq, len, &buf[..len]) == crc {
                self.head = Some(Head { sector, seq, len });
            }
        }
        // A later, invalid candidate may have overwritten `buf`: read the winner again.
        match self.head {
            None => Ok(None),
            Some(h) => {
                self.read_payload(h.sector, h.len, buf)?;
                Ok(Some(h.len))
            }
        }
    }

    /// Reads a payload of `len` bytes, rounded up to whole words (the padding lands in
    /// `buf` past `len`; `buf` is at least `max_payload` long, itself whole words).
    fn read_payload(&mut self, sector: u32, len: usize, buf: &mut [u8]) -> Result<(), Error<F::Error>> {
        let padded = pad(len, F::READ_SIZE.max(F::WRITE_SIZE).max(1));
        let base = sector * self.sector_size + HEADER_LEN as u32;
        self.flash.read(base, &mut buf[..padded])?;
        Ok(())
    }

    /// Writes `data` as the new newest record.
    ///
    /// The target is the sector after the current newest record; it is erased, the
    /// payload is written, then the header. Until the header is complete the previous
    /// record stays the newest valid one.
    pub fn save(&mut self, data: &[u8]) -> Result<Head, Error<F::Error>> {
        if data.len() > self.max_payload() {
            return Err(Error::TooLarge);
        }
        let (sector, seq) = match self.head {
            Some(h) => ((h.sector + 1) % self.sectors, h.seq.wrapping_add(1)),
            None => (0, 1),
        };
        let base = sector * self.sector_size;
        self.flash.erase(base, base + self.sector_size)?;

        // Payload: whole words straight from `data`, the tail through a padded word.
        let ws = F::WRITE_SIZE.max(1);
        let whole = data.len() - data.len() % ws;
        if whole > 0 {
            self.flash.write(base + HEADER_LEN as u32, &data[..whole])?;
        }
        if whole < data.len() {
            let mut tail = [0xFFu8; 16];
            let tail_len = pad(data.len() - whole, ws);
            tail[..data.len() - whole].copy_from_slice(&data[whole..]);
            self.flash.write(base + (HEADER_LEN + whole) as u32, &tail[..tail_len])?;
        }

        // Header last: the record exists only once it is written.
        let crc = record_crc(seq, data.len(), data);
        let mut raw = [0u8; HEADER_LEN];
        raw[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        raw[4..8].copy_from_slice(&seq.to_le_bytes());
        raw[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
        raw[12..16].copy_from_slice(&crc.to_le_bytes());
        self.flash.write(base, &raw)?;

        let head = Head { sector, seq, len: data.len() };
        self.head = Some(head);
        Ok(head)
    }

    /// Gives the flash back.
    pub fn into_inner(self) -> F {
        self.flash
    }
}

impl<F: ReadNorFlash> BlobStore<F> {
    /// The wrapped flash.
    pub fn flash(&self) -> &F {
        &self.flash
    }
}

fn pad(len: usize, to: usize) -> usize {
    len.div_ceil(to) * to
}

fn parse_header(raw: &[u8; HEADER_LEN]) -> Option<(u32, usize, u32)> {
    let word = |i: usize| u32::from_le_bytes([raw[i], raw[i + 1], raw[i + 2], raw[i + 3]]);
    if word(0) != MAGIC {
        return None;
    }
    Some((word(4), word(8) as usize, word(12)))
}

fn record_crc(seq: u32, len: usize, payload: &[u8]) -> u32 {
    let mut crc = Crc32::new();
    crc.update(&seq.to_le_bytes());
    crc.update(&(len as u32).to_le_bytes());
    crc.update(payload);
    crc.finish()
}

/// CRC-32/ISO-HDLC (the zlib/Ethernet CRC), bitwise: the blob is written rarely and is
/// a few KiB at most, so a table is not worth its 1 KiB.
#[derive(Debug, Clone, Copy)]
pub struct Crc32(u32);

impl Crc32 {
    /// Starts a CRC.
    pub const fn new() -> Self {
        Self(0xFFFF_FFFF)
    }

    /// Feeds bytes.
    pub fn update(&mut self, data: &[u8]) {
        for &b in data {
            self.0 ^= u32::from(b);
            for _ in 0..8 {
                self.0 = if self.0 & 1 != 0 { (self.0 >> 1) ^ 0xEDB8_8320 } else { self.0 >> 1 };
            }
        }
    }

    /// The CRC of everything fed so far.
    pub const fn finish(self) -> u32 {
        !self.0
    }
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use embedded_storage::nor_flash::{ErrorType, NorFlashError, NorFlashErrorKind};

    /// A NOR flash in RAM that can lose power after a number of primitive operations.
    ///
    /// Writes only clear bits (`old & new`), erases set a sector to `0xFF`. When the
    /// budget runs out in the middle of an operation, the operation is left half done:
    /// an erase leaves the first half of the sector erased and the rest untouched, a
    /// write lands only its first word(s). Every later operation fails.
    pub(crate) struct SimFlash<const SECTOR: usize, const N: usize> {
        pub(crate) mem: Vec<u8>,
        /// Primitive operations left before the power cut; `None` = unlimited.
        pub(crate) budget: Option<usize>,
        pub(crate) erases: [u32; N],
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct PowerLost;

    impl NorFlashError for PowerLost {
        fn kind(&self) -> NorFlashErrorKind {
            NorFlashErrorKind::Other
        }
    }

    impl<const SECTOR: usize, const N: usize> SimFlash<SECTOR, N> {
        pub(crate) fn new() -> Self {
            Self { mem: vec![0xFF; SECTOR * N], budget: None, erases: [0; N] }
        }

        /// Takes one unit of the budget; `Err` once the power is gone, `Ok(false)` when
        /// this is the operation during which it goes.
        fn tick(&mut self) -> Result<bool, PowerLost> {
            match &mut self.budget {
                None => Ok(true),
                Some(0) => Err(PowerLost),
                Some(n) => {
                    *n -= 1;
                    Ok(*n > 0)
                }
            }
        }
    }

    impl<const SECTOR: usize, const N: usize> ErrorType for SimFlash<SECTOR, N> {
        type Error = PowerLost;
    }

    impl<const SECTOR: usize, const N: usize> ReadNorFlash for SimFlash<SECTOR, N> {
        const READ_SIZE: usize = 4;
        fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), PowerLost> {
            if self.budget == Some(0) {
                return Err(PowerLost);
            }
            assert!((offset as usize).is_multiple_of(4) && bytes.len().is_multiple_of(4), "unaligned read");
            let o = offset as usize;
            bytes.copy_from_slice(&self.mem[o..o + bytes.len()]);
            Ok(())
        }
        fn capacity(&self) -> usize {
            SECTOR * N
        }
    }

    impl<const SECTOR: usize, const N: usize> NorFlash for SimFlash<SECTOR, N> {
        const WRITE_SIZE: usize = 4;
        const ERASE_SIZE: usize = SECTOR;
        fn erase(&mut self, from: u32, to: u32) -> Result<(), PowerLost> {
            let (from, to) = (from as usize, to as usize);
            assert!(from.is_multiple_of(SECTOR) && to.is_multiple_of(SECTOR), "unaligned erase");
            for s in (from..to).step_by(SECTOR) {
                let complete = self.tick()?;
                self.erases[s / SECTOR] += 1;
                let end = if complete { s + SECTOR } else { s + SECTOR / 2 };
                self.mem[s..end].fill(0xFF);
                if !complete {
                    return Err(PowerLost);
                }
            }
            Ok(())
        }
        fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), PowerLost> {
            assert!((offset as usize).is_multiple_of(4) && bytes.len().is_multiple_of(4), "unaligned write");
            let o = offset as usize;
            for (i, chunk) in bytes.chunks(4).enumerate() {
                let complete = self.tick()?;
                for (j, &b) in chunk.iter().enumerate() {
                    self.mem[o + i * 4 + j] &= b;
                }
                if !complete {
                    return Err(PowerLost);
                }
            }
            Ok(())
        }
    }

    type Small = SimFlash<256, 4>;

    fn blob(tag: u8, len: usize) -> Vec<u8> {
        (0..len).map(|i| tag.wrapping_mul(31).wrapping_add(i as u8)).collect()
    }

    fn load_all<F: NorFlash>(store: &mut BlobStore<F>) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; store.max_payload()];
        store.load(&mut buf).unwrap().map(|n| buf[..n].to_vec())
    }

    #[test]
    fn crc32_check_value() {
        let mut c = Crc32::new();
        c.update(b"123456789");
        assert_eq!(c.finish(), 0xCBF4_3926);
    }

    #[test]
    fn empty_partition_has_no_blob() {
        let mut s = BlobStore::new(Small::new()).unwrap();
        assert_eq!(load_all(&mut s), None);
        assert_eq!(s.max_payload(), 240);
    }

    #[test]
    fn save_then_load_round_trips_any_length() {
        for len in [0, 1, 3, 4, 5, 239, 240] {
            let mut s = BlobStore::new(Small::new()).unwrap();
            s.load(&mut [0u8; 240]).unwrap();
            s.save(&blob(7, len)).unwrap();
            // A fresh store over the same flash finds it (as after a reboot).
            let mut again = BlobStore::new(s.into_inner()).unwrap();
            assert_eq!(load_all(&mut again), Some(blob(7, len)), "len {len}");
        }
    }

    #[test]
    fn too_large_is_refused_without_touching_the_flash() {
        let mut s = BlobStore::new(Small::new()).unwrap();
        s.load(&mut [0u8; 240]).unwrap();
        assert_eq!(s.save(&blob(1, 241)), Err(Error::TooLarge));
        assert!(s.flash().mem.iter().all(|&b| b == 0xFF));
    }

    #[test]
    fn newest_wins_and_saves_rotate_over_all_sectors() {
        let mut s = BlobStore::new(Small::new()).unwrap();
        s.load(&mut [0u8; 240]).unwrap();
        for i in 0..10u8 {
            s.save(&blob(i, 50 + usize::from(i))).unwrap();
        }
        assert_eq!(s.head().map(|h| h.seq), Some(10));
        let flash = s.into_inner();
        // 10 saves over 4 sectors: erase counts 3,3,2,2.
        assert_eq!(flash.erases, [3, 3, 2, 2]);
        let mut again = BlobStore::new(flash).unwrap();
        assert_eq!(load_all(&mut again), Some(blob(9, 59)));
        // The next save continues the rotation and the sequence.
        again.save(&blob(42, 10)).unwrap();
        assert_eq!(again.head().map(|h| (h.sector, h.seq)), Some((2, 11)));
    }

    #[test]
    fn leftover_garbage_is_ignored() {
        let mut flash = Small::new();
        // Random-looking residue, and a header with the right magic but a bad CRC.
        for (i, b) in flash.mem.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37) ^ 0x5A;
        }
        flash.mem[256..260].copy_from_slice(&MAGIC.to_le_bytes());
        flash.mem[264..268].copy_from_slice(&8u32.to_le_bytes());
        let mut s = BlobStore::new(flash).unwrap();
        assert_eq!(load_all(&mut s), None);
        s.save(&blob(3, 33)).unwrap();
        let mut again = BlobStore::new(s.into_inner()).unwrap();
        assert_eq!(load_all(&mut again), Some(blob(3, 33)));
    }

    #[test]
    fn a_corrupted_newest_record_falls_back_to_the_previous_one() {
        let mut s = BlobStore::new(Small::new()).unwrap();
        s.load(&mut [0u8; 240]).unwrap();
        s.save(&blob(1, 40)).unwrap();
        let h = s.save(&blob(2, 40)).unwrap();
        let mut flash = s.into_inner();
        // Flip one payload bit of the newest record.
        flash.mem[h.sector as usize * 256 + HEADER_LEN + 5] ^= 0x01;
        let mut again = BlobStore::new(flash).unwrap();
        assert_eq!(load_all(&mut again), Some(blob(1, 40)));
    }

    /// Cuts the power at every primitive operation of a save, in every rotation
    /// position, and checks that a reboot finds the old blob or the new one, and that
    /// the store keeps working afterwards.
    #[test]
    fn power_loss_at_any_point_of_a_save_keeps_old_or_new() {
        for previous_saves in 0..6u8 {
            let mut cut = 1;
            loop {
                let mut s = BlobStore::new(Small::new()).unwrap();
                s.load(&mut [0u8; 240]).unwrap();
                for i in 0..previous_saves {
                    s.save(&blob(i, 100)).unwrap();
                }
                let old = previous_saves.checked_sub(1).map(|i| blob(i, 100));
                let new = blob(200, 150);

                let mut flash = s.into_inner();
                flash.budget = Some(cut);
                let mut s = BlobStore::new(flash).unwrap();
                s.load(&mut [0u8; 240]).unwrap();
                let finished = s.save(&new).is_ok();

                // Reboot: power back, fresh store.
                let mut flash = s.into_inner();
                flash.budget = None;
                let mut s = BlobStore::new(flash).unwrap();
                let got = load_all(&mut s);
                if finished {
                    assert_eq!(got.as_ref(), Some(&new), "completed save must be visible");
                } else {
                    assert!(got == old || got.as_ref() == Some(&new), "cut {cut} after {previous_saves}: got {got:?}");
                }
                // And it keeps working.
                s.save(&blob(99, 20)).unwrap();
                let mut s = BlobStore::new(s.into_inner()).unwrap();
                assert_eq!(load_all(&mut s), Some(blob(99, 20)));

                if finished {
                    break;
                }
                cut += 1;
            }
            // 1 erase + 38 payload words + 4 header words: the loop must have covered
            // every primitive operation of the save.
            assert!(cut >= 43, "only {cut} cut points");
        }
    }
}
