// SPDX-License-Identifier: GPL-3.0-or-later
//! `Read + Write + Seek` view of a `BlockDevice` for fatfs. Read-only in P2.
use coffer_volume::BlockDevice;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};

/// Marker message for a read budget overrun (cyclic or corrupted chains).
pub const BUDGET_EXCEEDED: &str = "Coffer FAT read budget exceeded";

const SECTOR: u64 = 512;
/// Reads up to this size go through the sector cache (FAT entries,
/// directory entries, small clusters).
const SMALL_READ: usize = 4096;

/// FIFO-evicted cache of decrypted 512-byte sectors, shared across the
/// fatfs instances of one `FatFs`. fatfs reads FAT entries 4 bytes at a time
/// and re-walks chains from the start on every seek; without this cache
/// sequential reads are quadratic in device I/O.
pub struct SectorCache {
    map: HashMap<u64, Vec<u8>>,
    order: VecDeque<u64>,
    cap: usize,
}

impl SectorCache {
    pub fn new(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            cap,
        }
    }

    /// Drops cached copies of sectors overlapping `[off, off + len)`.
    fn invalidate(&mut self, off: u64, len: u64) {
        if len == 0 {
            return;
        }
        let (first, last) = (off / SECTOR, (off + len - 1) / SECTOR);
        if last - first < self.map.len() as u64 {
            for s in first..=last {
                self.map.remove(&s);
            }
        } else {
            self.map.retain(|s, _| *s < first || *s > last);
        }
    }

    /// A successful write: small ones (FAT and directory entries) update the
    /// cached copies in place, since fatfs reads them back at once; large
    /// ones drop them.
    fn written(&mut self, off: u64, data: &[u8]) {
        if data.len() > SMALL_READ {
            return self.invalidate(off, data.len() as u64);
        }
        let mut done = 0usize;
        while done < data.len() {
            let pos = off + done as u64;
            let skip = (pos % SECTOR) as usize;
            let take = (data.len() - done).min(SECTOR as usize - skip);
            if let Some(s) = self.map.get_mut(&(pos / SECTOR)) {
                s[skip..skip + take].copy_from_slice(&data[done..done + take]);
            }
            done += take;
        }
    }

    /// Keeps `order` bounded. Invalidated sectors stay queued, and a sector
    /// cached again is queued twice: drop both kinds, or the queue never
    /// shrinks and every insertion pays for a full scan.
    fn compact(&mut self) {
        if self.order.len() > self.cap * 2 {
            let map = &self.map;
            let mut seen = HashSet::with_capacity(map.len());
            self.order
                .retain(|s| map.contains_key(s) && seen.insert(*s));
        }
    }

    fn get(&mut self, dev: &dyn BlockDevice, sector: u64) -> io::Result<&[u8]> {
        if !self.map.contains_key(&sector) {
            let mut b = vec![0u8; SECTOR as usize];
            dev.read_at(sector * SECTOR, &mut b)
                .map_err(io::Error::other)?;
            // Stale `order` entries (invalidated sectors) evict nothing: keep
            // popping until there is room.
            while self.map.len() >= self.cap {
                match self.order.pop_front() {
                    Some(old) => {
                        self.map.remove(&old);
                    }
                    None => break,
                }
            }
            self.map.insert(sector, b);
            self.order.push_back(sector);
            self.compact();
        }
        self.map
            .get(&sector)
            .map(Vec::as_slice)
            .ok_or_else(|| io::Error::other("sector cache"))
    }
}

/// Each operation gets a byte budget: fatfs follows cluster chains without
/// cycle detection, so an exhausted budget is how a cyclic chain surfaces.
/// Cache hits are charged too, so the bound holds with the cache.
pub struct VolumeIo {
    dev: Arc<dyn BlockDevice>,
    pos: u64,
    budget: u64,
    cache: Arc<Mutex<SectorCache>>,
    writable: bool,
    /// Whether `flush` reaches the storage (fsync) or is left to `sync()`.
    durable: bool,
}

impl VolumeIo {
    pub fn new(
        dev: Arc<dyn BlockDevice>,
        budget: u64,
        cache: Arc<Mutex<SectorCache>>,
        writable: bool,
    ) -> Self {
        Self {
            dev,
            pos: 0,
            budget,
            cache,
            writable,
            durable: true,
        }
    }

    /// For file data: fatfs flushes several times per call, and an fsync
    /// each time dominates a long import. The caller syncs once at the end.
    pub fn deferred_flush(mut self) -> Self {
        self.durable = false;
        self
    }
}

impl Read for VolumeIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = self.dev.len();
        if self.pos >= len || buf.is_empty() {
            return Ok(0);
        }
        // Clamp in u64 before narrowing: usize is 32-bit on armeabi-v7a.
        let n = (buf.len() as u64).min(len - self.pos) as usize;
        if n as u64 > self.budget {
            return Err(io::Error::other(BUDGET_EXCEEDED));
        }
        self.budget -= n as u64;
        let end = self.pos + n as u64;
        if n <= SMALL_READ && end.div_ceil(SECTOR) * SECTOR <= len {
            let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            let mut done = 0usize;
            while done < n {
                let p = self.pos + done as u64;
                let s = cache.get(self.dev.as_ref(), p / SECTOR)?;
                let skip = (p % SECTOR) as usize;
                let take = (n - done).min(SECTOR as usize - skip);
                buf[done..done + take].copy_from_slice(&s[skip..skip + take]);
                done += take;
            }
        } else {
            self.dev
                .read_at(self.pos, &mut buf[..n])
                .map_err(io::Error::other)?;
        }
        self.pos = end;
        Ok(n)
    }
}

impl Write for VolumeIo {
    /// Device errors travel inside the io::Error so they can be recovered
    /// with their variant (e.g. HiddenVolumeProtected), see `fs::map_io`.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !self.writable {
            return Err(io::Error::other(coffer_vfs::CofferError::ReadOnly));
        }
        let r = self.dev.write_at(self.pos, buf);
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(e) = r {
            // Part of it may have reached the device.
            cache.invalidate(self.pos, buf.len() as u64);
            return Err(io::Error::other(e));
        }
        cache.written(self.pos, buf);
        drop(cache);
        self.pos += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.writable && self.durable {
            self.dev.flush().map_err(io::Error::other)?;
        }
        Ok(())
    }
}

impl Seek for VolumeIo {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let new = match pos {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.dev.len().checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        match new {
            Some(p) => {
                self.pos = p;
                Ok(p)
            }
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek out of range",
            )),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use coffer_volume::MemDevice;

    fn io(cap: usize) -> VolumeIo {
        let dev = Arc::new(MemDevice::new(vec![0u8; 1 << 20]));
        VolumeIo::new(
            dev,
            u64::MAX,
            Arc::new(Mutex::new(SectorCache::new(cap))),
            true,
        )
    }

    /// Rewriting the same FAT sectors must not leave the eviction queue full
    /// of duplicates: it was then compacted on every write (quadratic).
    #[test]
    fn eviction_queue_stays_bounded_under_rewrites() {
        let mut v = io(16);
        let mut b = [0u8; 4];
        for i in 0..10_000u64 {
            v.seek(SeekFrom::Start((i % 8) * SECTOR)).unwrap();
            v.read_exact(&mut b).unwrap();
            v.seek(SeekFrom::Start((i % 8) * SECTOR)).unwrap();
            v.write_all(&(i as u32).to_le_bytes()).unwrap();
            v.seek(SeekFrom::Start((i % 8) * SECTOR)).unwrap();
            v.read_exact(&mut b).unwrap();
            assert_eq!(u32::from_le_bytes(b), i as u32);
        }
        let c = v.cache.lock().unwrap();
        assert!(c.order.len() <= c.map.len() + 1, "{} queued", c.order.len());
    }

    #[test]
    fn cached_reads_see_small_and_large_writes() {
        let mut v = io(64);
        let mut b = [0u8; 1024];
        v.read_exact(&mut b).unwrap();
        v.seek(SeekFrom::Start(510)).unwrap();
        v.write_all(&[7; 4]).unwrap(); // spans two cached sectors
        v.seek(SeekFrom::Start(0)).unwrap();
        v.read_exact(&mut b).unwrap();
        assert_eq!(&b[508..516], &[0, 0, 7, 7, 7, 7, 0, 0]);
        v.seek(SeekFrom::Start(0)).unwrap();
        v.write_all(&[9; 64 * 1024]).unwrap();
        v.seek(SeekFrom::Start(0)).unwrap();
        v.read_exact(&mut b).unwrap();
        assert!(b.iter().all(|&x| x == 9));
    }
}
