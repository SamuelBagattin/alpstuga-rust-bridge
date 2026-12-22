//! A small key/value map kept in one buffer, for the `bridge_kv` partition (stage R4).
//!
//! rs-matter persists its state through a key/value interface (`KvBlobStore`, `u16`
//! keys: the fabrics, the next fabric index…), and the bridge adds its own records (the
//! fabric's root CA key, the commissioned device). All of it is a few KiB, so the
//! firmware keeps the whole map in RAM and saves it as one blob ([`crate::blob`]) after
//! every change, like OpenThread's settings.
//!
//! The encoding is [`crate::settings`]'s: `key: u16 LE`, `len: u16 LE`, `len` bytes, in a
//! row. Here every key appears at most once.

use crate::settings;

/// What can go wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Error {
    /// The map would not fit in its buffer.
    Full,
    /// The loaded bytes are not a valid map (bad lengths, or a key twice).
    Corrupt,
}

/// The map, over a caller-provided buffer.
pub struct KvMap<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> KvMap<'a> {
    /// An empty map.
    pub fn new(buf: &'a mut [u8]) -> Self {
        KvMap { buf, len: 0 }
    }

    /// A map from the first `len` bytes of `buf` (a loaded blob), checked.
    pub fn from_loaded(buf: &'a mut [u8], len: usize) -> Result<Self, Error> {
        let data = buf.get(..len).ok_or(Error::Corrupt)?;
        settings::validate(data).map_err(|_| Error::Corrupt)?;
        for (i, (k, _)) in settings::decode(data).enumerate() {
            if settings::decode(data).skip(i + 1).any(|(k2, _)| k2 == k) {
                return Err(Error::Corrupt);
            }
        }
        Ok(KvMap { buf, len })
    }

    /// The encoded map, to be saved.
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    /// Number of keys.
    pub fn count(&self) -> usize {
        settings::decode(self.as_bytes()).count()
    }

    /// The value of `key`.
    pub fn get(&self, key: u16) -> Option<&[u8]> {
        settings::decode(self.as_bytes()).find(|(k, _)| *k == key).map(|(_, v)| v)
    }

    /// Sets `key` to `value` (replacing any previous value).
    pub fn set(&mut self, key: u16, value: &[u8]) -> Result<(), Error> {
        let old = self.find(key).map(|(_, n)| n).unwrap_or(0);
        if value.len() > usize::from(u16::MAX) || self.len - old + 4 + value.len() > self.buf.len() {
            return Err(Error::Full);
        }
        self.remove(key);
        let mut pos = self.len;
        settings::encode_one(self.buf, &mut pos, key, value).map_err(|_| Error::Full)?;
        self.len = pos;
        Ok(())
    }

    /// Removes `key`; returns whether it was there. The freed bytes are zeroed (values
    /// may be secrets).
    pub fn remove(&mut self, key: u16) -> bool {
        let Some((start, n)) = self.find(key) else {
            return false;
        };
        self.buf.copy_within(start + n..self.len, start);
        self.len -= n;
        self.buf[self.len..self.len + n].fill(0);
        true
    }

    /// Start and length (header included) of `key`'s record.
    fn find(&self, key: u16) -> Option<(usize, usize)> {
        let mut pos = 0;
        let data = self.as_bytes();
        while pos + 4 <= data.len() {
            let k = u16::from_le_bytes([data[pos], data[pos + 1]]);
            let n = 4 + usize::from(u16::from_le_bytes([data[pos + 2], data[pos + 3]]));
            if k == key {
                return Some((pos, n));
            }
            pos += n;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_get_replace_remove() {
        let mut buf = [0u8; 64];
        let mut m = KvMap::new(&mut buf);
        m.set(1, b"one").unwrap();
        m.set(0x1000, b"secret").unwrap();
        assert_eq!(m.get(1), Some(&b"one"[..]));
        m.set(1, b"uno!").unwrap();
        assert_eq!(m.get(1), Some(&b"uno!"[..]));
        assert_eq!(m.count(), 2);
        assert!(m.remove(0x1000));
        assert!(!m.remove(0x1000));
        assert_eq!(m.get(0x1000), None);
        assert_eq!(m.as_bytes().len(), 4 + 4);
        // The removed secret is wiped from the buffer.
        assert!(!buf.windows(6).any(|w| w == b"secret"));
    }

    #[test]
    fn full_is_refused_without_damage() {
        let mut buf = [0u8; 16];
        let mut m = KvMap::new(&mut buf);
        m.set(1, b"12345678").unwrap();
        assert_eq!(m.set(2, b"x"), Err(Error::Full));
        // Replacing with a value of the same size still fits.
        m.set(1, b"abcdefgh").unwrap();
        assert_eq!(m.get(1), Some(&b"abcdefgh"[..]));
    }

    #[test]
    fn reload_checks_the_bytes() {
        let mut buf = [0u8; 64];
        let n = {
            let mut m = KvMap::new(&mut buf);
            m.set(7, b"a").unwrap();
            m.set(8, b"bc").unwrap();
            m.as_bytes().len()
        };
        let m = KvMap::from_loaded(&mut buf, n).unwrap();
        assert_eq!(m.get(8), Some(&b"bc"[..]));
        // A duplicated key or a truncated record is refused.
        let mut dup = [7, 0, 1, 0, b'a', 7, 0, 1, 0, b'b'];
        assert_eq!(KvMap::from_loaded(&mut dup, 10).err(), Some(Error::Corrupt));
        let mut cut = [7, 0, 5, 0, b'a'];
        assert_eq!(KvMap::from_loaded(&mut cut, 5).err(), Some(Error::Corrupt));
    }
}
