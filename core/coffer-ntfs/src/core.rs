// SPDX-License-Identifier: GPL-3.0-or-later
//! Volume state: caches, transactions, allocation of clusters and records.
use crate::boot::{parse_boot, BootInfo};
use crate::bytes::{align8, corrupted, now, put, r16, utf16_units};
use crate::index::Index;
use crate::inode::Inode;
use crate::record::{self, Attr, Body, Header, BITMAP, DATA, IN_USE, VOLUME_INFO};
use crate::runs::{self, Run};
use crate::stream::{self, Source};
use crate::{logfile, upcase};
use coffer_crypto::CofferError;
use coffer_volume::BlockDevice;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

pub(crate) const MFT: u64 = 0;
pub(crate) const MFT_MIRROR: u64 = 1;
pub(crate) const LOG_FILE: u64 = 2;
pub(crate) const VOLUME: u64 = 3;
pub(crate) const ROOT: u64 = 5;
pub(crate) const VOLUME_BITMAP: u64 = 6;
pub(crate) const SECURE: u64 = 9;
pub(crate) const UPCASE: u64 = 10;
pub(crate) const EXTEND: u64 = 11;
/// Records below this belong to the filesystem itself.
pub(crate) const FIRST_USER: u64 = 24;

const SECTOR: u64 = 512;
const INODE_CACHE: usize = 256;
const PATH_CACHE: usize = 1024;
/// Records added to the MFT at a time.
const MFT_GROW: u64 = 64;
const DIRTY: u16 = 1;

/// Reference to a record: number in 48 bits, sequence number in 16.
pub(crate) fn reference(num: u64, seq: u16) -> u64 {
    num | u64::from(seq) << 48
}
pub(crate) fn ref_num(r: u64) -> u64 {
    r & 0xFFFF_FFFF_FFFF
}
pub(crate) fn ref_seq(r: u64) -> u16 {
    (r >> 48) as u16
}

/// Allocation state; exists only on writable volumes.
pub(crate) struct Writer {
    /// One bit per cluster / per MFT record.
    pub bitmap: Vec<u8>,
    pub free: u64,
    /// Free clusters never handed out, see [`Core::reserve`].
    reserve: u64,
    mft_bitmap: Vec<u8>,
    bitmap_attr: Attr,
    /// Where the next search for free clusters starts.
    cursor: u64,
    record_cursor: u64,
    // ---- the running transaction ----
    allocated: Vec<Run>,
    freed: Vec<Run>,
    records_changed: Vec<(u64, bool)>,
    bitmap_sectors: BTreeSet<u64>,
    mft_bitmap_sectors: BTreeSet<u64>,
    // ---- across transactions ----
    /// Files whose size or times are newer than the copy in their directory.
    pub stale: HashSet<u64>,
    /// Records of the MFT that $MFTMirr repeats.
    mirrored: u64,
    /// The dirty flag was already set by someone else: never cleared here.
    keep_dirty: bool,
    dirty: bool,
    /// A write failed half way: nothing else is written.
    failed: bool,
}

pub(crate) struct Core {
    pub dev: Arc<dyn BlockDevice>,
    pub boot: BootInfo,
    pub cs: u64,
    pub upcase: Vec<u16>,
    mft: Arc<Inode>,
    inodes: HashMap<u64, Arc<Inode>>,
    /// Resolved paths.
    pub paths: HashMap<String, u64>,
    /// Sectors changed by the running transaction, not on the device yet.
    pending: HashMap<u64, [u8; SECTOR as usize]>,
    /// Descriptor numbers for new files, by descriptor of the directory.
    pub security: HashMap<(Vec<u8>, bool), u32>,
    pub writer: Option<Writer>,
    pub was_dirty: bool,
}

impl Source for Core {
    fn get(&self, off: u64, buf: &mut [u8]) -> Result<(), CofferError> {
        self.dev.read_at(off, buf)?;
        if self.pending.is_empty() || buf.is_empty() {
            return Ok(());
        }
        let end = off + buf.len() as u64;
        for s in off / SECTOR..end.div_ceil(SECTOR) {
            if let Some(d) = self.pending.get(&s) {
                let at = s * SECTOR;
                let (from, to) = (at.max(off), (at + SECTOR).min(end));
                buf[(from - off) as usize..(to - off) as usize]
                    .copy_from_slice(&d[(from - at) as usize..(to - at) as usize]);
            }
        }
        Ok(())
    }
}

impl Core {
    pub fn open(dev: Arc<dyn BlockDevice>, writable: bool) -> Result<Self, CofferError> {
        let mut s0 = [0u8; 512];
        dev.read_at(0, &mut s0)?;
        let boot = parse_boot(&s0, dev.len())?;
        let mut c = Self {
            dev,
            cs: u64::from(boot.cluster),
            boot,
            upcase: Vec::new(),
            mft: Arc::new(Inode::default()),
            inodes: HashMap::new(),
            paths: HashMap::new(),
            pending: HashMap::new(),
            security: HashMap::new(),
            writer: None,
            was_dirty: false,
        };
        let main = c.bootstrap(c.boot.mft_lcn);
        let damaged = main.is_err();
        if let Err(e) = main {
            // The first records are repeated in $MFTMirr.
            c.bootstrap(c.boot.mirror_lcn).map_err(|_| e)?;
        }
        c.upcase = c.load_upcase();
        let (version, flags) = c.volume_info()?;
        let log = c.load(LOG_FILE)?;
        let closed = match log.attr(DATA, "") {
            Some(a) => logfile::is_closed(&c, a, c.cs)?,
            None => false,
        };
        c.was_dirty = flags & DIRTY != 0 || !closed || damaged;
        let supported = version == (3, 1) && matches!(c.boot.record, 1024 | 4096);
        if writable && supported && closed && !damaged {
            c.writer = Some(c.new_writer(flags & DIRTY != 0)?);
        }
        Ok(c)
    }

    /// Loads record 0, which says where all the records are.
    fn bootstrap(&mut self, lcn: u64) -> Result<(), CofferError> {
        let mut raw = vec![0u8; self.boot.record as usize];
        self.dev.read_at(lcn * self.cs, &mut raw)?;
        let (hdr, attrs) = record::parse_record(&mut raw, self.boot.clusters)?;
        if hdr.flags & IN_USE == 0 {
            return Err(corrupted("the MFT has no first record"));
        }
        // Its own list of extensions may need the runs found so far.
        self.mft = Arc::new(Inode::from_record(MFT, hdr.clone(), attrs.clone()));
        let full = self.assemble(MFT, hdr, attrs, true)?;
        if full.attr(DATA, "").is_none_or(|a| a.runs().is_empty()) {
            return Err(corrupted("the MFT has no data"));
        }
        self.mft = Arc::new(full);
        Ok(())
    }

    /// While [`Self::bootstrap`] is running: the MFT as known so far.
    pub fn set_partial_mft(&mut self, ino: Inode) {
        self.mft = Arc::new(ino);
    }

    fn load_upcase(&self) -> Vec<u16> {
        self.load(UPCASE)
            .ok()
            .and_then(|i| {
                let a = i.attr(DATA, "")?;
                stream::read_all(self, a, self.cs, 0x20000).ok()
            })
            .map(|b| utf16_units(&b))
            .filter(|t| t.len() == 0x10000)
            .unwrap_or_else(upcase::table)
    }

    fn volume_info(&self) -> Result<((u8, u8), u16), CofferError> {
        let v = self.load(VOLUME)?;
        let i = v
            .attr(VOLUME_INFO, "")
            .and_then(Attr::value)
            .filter(|i| i.len() >= 12)
            .ok_or_else(|| corrupted("no volume information"))?;
        Ok(((i[8], i[9]), r16(i, 10)?))
    }

    // ---------------------------------------------------------------- MFT

    pub fn records(&self) -> u64 {
        self.mft
            .attr(DATA, "")
            .map_or(0, |a| a.size() / u64::from(self.boot.record))
    }

    pub fn read_record(&self, num: u64) -> Result<Vec<u8>, CofferError> {
        let size = u64::from(self.boot.record);
        let mut raw = vec![0u8; size as usize];
        let data = self
            .mft
            .attr(DATA, "")
            .ok_or_else(|| corrupted("the MFT has no data"))?;
        let off = num
            .checked_mul(size)
            .ok_or_else(|| corrupted("bad record number"))?;
        if stream::read(self, data, self.cs, off, &mut raw)? < raw.len() {
            return Err(corrupted("record outside the MFT"));
        }
        Ok(raw)
    }

    /// The file `num`, from the cache if it is there.
    pub fn inode(&mut self, num: u64) -> Result<Arc<Inode>, CofferError> {
        if num == MFT {
            return Ok(self.mft.clone());
        }
        if let Some(i) = self.inodes.get(&num) {
            return Ok(i.clone());
        }
        let i = Arc::new(self.load(num)?);
        self.remember(i.clone());
        Ok(i)
    }

    /// Like [`Self::inode`], without filling the cache: for long listings.
    pub fn peek(&self, num: u64) -> Result<Arc<Inode>, CofferError> {
        match self.inodes.get(&num) {
            Some(i) => Ok(i.clone()),
            None => self.load(num).map(Arc::new),
        }
    }

    pub fn inode_ref(&mut self, r: u64) -> Result<Arc<Inode>, CofferError> {
        let i = self.inode(ref_num(r))?;
        if ref_seq(r) != 0 && ref_seq(r) != i.hdr.seq {
            return Err(corrupted("directory entry of a deleted file"));
        }
        Ok(i)
    }

    pub fn remember(&mut self, i: Arc<Inode>) {
        if i.num == MFT {
            self.mft = i;
            return;
        }
        if self.inodes.len() >= INODE_CACHE {
            self.inodes.clear();
        }
        self.inodes.insert(i.num, i);
    }

    pub fn forget(&mut self, num: u64) {
        self.inodes.remove(&num);
    }

    pub fn remember_path(&mut self, path: &str, num: u64) {
        if self.paths.len() >= PATH_CACHE {
            self.paths.clear();
        }
        self.paths.insert(path.to_string(), num);
    }

    // ------------------------------------------------------- transactions

    pub fn writer(&mut self) -> Result<&mut Writer, CofferError> {
        self.writer.as_mut().ok_or(CofferError::ReadOnly)
    }

    /// Runs `f`; its metadata changes reach the device only if it succeeds.
    pub fn txn<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, CofferError>,
    ) -> Result<T, CofferError> {
        if self.writer()?.failed {
            return Err(CofferError::Io(
                "an earlier write failed: lock and open the container again".into(),
            ));
        }
        let mft = self.mft.clone();
        match f(self) {
            Ok(v) => {
                if let Err(e) = self.commit() {
                    self.rollback(mft);
                    self.writer()?.failed = true;
                    return Err(e);
                }
                Ok(v)
            }
            Err(e) => {
                self.rollback(mft);
                Err(e)
            }
        }
    }

    fn rollback(&mut self, mft: Arc<Inode>) {
        self.pending.clear();
        self.inodes.clear();
        self.paths.clear();
        self.security.clear();
        self.mft = mft;
        if let Some(w) = &mut self.writer {
            for r in std::mem::take(&mut w.allocated) {
                w.free += r.len;
                mark(&mut w.bitmap, r, false);
            }
            for (n, before) in std::mem::take(&mut w.records_changed).into_iter().rev() {
                mark(
                    &mut w.mft_bitmap,
                    Run {
                        lcn: Some(n),
                        len: 1,
                    },
                    before,
                );
            }
            w.freed.clear();
            w.bitmap_sectors.clear();
            w.mft_bitmap_sectors.clear();
        }
    }

    fn commit(&mut self) -> Result<(), CofferError> {
        let w = self.writer()?;
        for r in std::mem::take(&mut w.freed) {
            w.free += r.len;
            mark(&mut w.bitmap, r, false);
            w.touch_bitmap(r);
        }
        w.allocated.clear();
        w.records_changed.clear();
        let attr = w.bitmap_attr.clone();
        let parts = take_sectors(&mut w.bitmap_sectors, &w.bitmap);
        let mft_parts = take_sectors(&mut w.mft_bitmap_sectors, &w.mft_bitmap);
        for (off, d) in parts {
            self.put_stream(&attr, off, &d)?;
        }
        if !mft_parts.is_empty() {
            let mft = self.mft.clone();
            let a = mft
                .attr(BITMAP, "")
                .ok_or_else(|| corrupted("the MFT has no bitmap"))?;
            for (off, d) in mft_parts {
                self.put_stream(a, off, &d)?;
            }
        }
        if self.pending.is_empty() {
            return Ok(());
        }
        self.set_dirty(true)?;
        let mut sectors: Vec<u64> = self.pending.keys().copied().collect();
        sectors.sort_unstable();
        let mut run: Vec<u8> = Vec::new();
        let mut start = 0;
        for (i, s) in sectors.iter().enumerate() {
            if run.is_empty() {
                start = *s;
            }
            run.extend(self.pending.get(s).into_iter().flatten());
            if sectors.get(i + 1) != Some(&(s + 1)) || run.len() >= 1 << 20 {
                self.dev.write_at(start * SECTOR, &run)?;
                run.clear();
            }
        }
        self.pending.clear();
        Ok(())
    }

    /// Changes metadata: seen at once by reads here, on the device at commit.
    pub fn put(&mut self, off: u64, data: &[u8]) -> Result<(), CofferError> {
        let mut done = 0;
        while done < data.len() {
            let pos = off + done as u64;
            let (s, skip) = (pos / SECTOR, (pos % SECTOR) as usize);
            let n = (SECTOR as usize - skip).min(data.len() - done);
            let mut d = [0u8; SECTOR as usize];
            if n < d.len() {
                self.get(s * SECTOR, &mut d)?;
            }
            d[skip..skip + n].copy_from_slice(&data[done..done + n]);
            self.pending.insert(s, d);
            done += n;
        }
        Ok(())
    }

    /// [`Self::put`] inside a non-resident attribute.
    pub fn put_stream(&mut self, a: &Attr, off: u64, data: &[u8]) -> Result<(), CofferError> {
        for (at, pos, n) in stream::extents(a.runs(), self.cs, off, data.len())? {
            let at = at.ok_or_else(|| corrupted("metadata in a hole"))?;
            self.put(at, &data[pos..pos + n])?;
        }
        Ok(())
    }

    /// Writes file contents (or clusters nothing refers to yet) directly.
    pub fn write_direct(&self, runs: &[Run], off: u64, data: &[u8]) -> Result<(), CofferError> {
        for (at, pos, n) in stream::extents(runs, self.cs, off, data.len())? {
            let at = at.ok_or_else(|| corrupted("write in a hole"))?;
            self.dev.write_at(at, &data[pos..pos + n])?;
        }
        Ok(())
    }

    /// Directly writes zeros over `[from, to)`.
    pub fn zero_direct(&self, runs: &[Run], mut from: u64, to: u64) -> Result<(), CofferError> {
        let zeros = vec![0u8; (to.saturating_sub(from)).min(1 << 20) as usize];
        while from < to {
            let n = (to - from).min(zeros.len() as u64) as usize;
            self.write_direct(runs, from, &zeros[..n])?;
            from += n as u64;
        }
        Ok(())
    }

    /// Puts a whole MFT record, and its copy in $MFTMirr.
    pub fn put_record(&mut self, num: u64, raw: &[u8]) -> Result<(), CofferError> {
        let mft = self.mft.clone();
        let data = mft
            .attr(DATA, "")
            .ok_or_else(|| corrupted("the MFT has no data"))?;
        let off = num * u64::from(self.boot.record);
        self.put_stream(data, off, raw)?;
        if num < self.writer()?.mirrored {
            self.put(self.boot.mirror_lcn * self.cs + off, raw)?;
        }
        Ok(())
    }

    // --------------------------------------------------------- dirty flag

    /// Sets or clears "check this volume" on the device, right away.
    fn set_dirty(&mut self, on: bool) -> Result<(), CofferError> {
        let w = self.writer()?;
        if w.dirty == on || w.keep_dirty {
            return Ok(());
        }
        let mut v = self.load(VOLUME)?;
        let i = v
            .attr_mut(VOLUME_INFO, "")
            .and_then(Attr::value_mut)
            .ok_or_else(|| corrupted("no volume information"))?;
        let flags = r16(i, 10)?;
        let flags = if on { flags | DIRTY } else { flags & !DIRTY };
        put(i, 10, &flags.to_le_bytes());
        if !v.ext.is_empty() {
            return Err(corrupted("unexpected volume record"));
        }
        let size = self.boot.record as usize;
        let raw = record::build_record(VOLUME, &v.hdr, &v.attrs, size);
        let off = VOLUME * size as u64;
        self.dev.flush()?;
        let mft = self.mft.clone();
        self.write_direct(mft.attr(DATA, "").map_or(&[], |a| a.runs()), off, &raw)?;
        self.dev
            .write_at(self.boot.mirror_lcn * self.cs + off, &raw)?;
        self.dev.flush()?;
        self.forget(VOLUME);
        self.writer()?.dirty = on;
        Ok(())
    }

    /// Everything on the device, and the volume marked clean again.
    pub fn finish(&mut self) -> Result<(), CofferError> {
        if self.writer()?.failed {
            return self.dev.flush();
        }
        self.dev.flush()?;
        self.set_dirty(false)
    }

    // --------------------------------------------------------- allocation

    fn new_writer(&mut self, keep_dirty: bool) -> Result<Writer, CofferError> {
        let simple = |a: Option<&Attr>| -> Result<Attr, CofferError> {
            match a {
                Some(a)
                    if a.flags == 0
                        && matches!(&a.body, Body::NonResident(n)
                            if n.init == n.size && n.runs.iter().all(|r| r.lcn.is_some())) =>
                {
                    Ok(a.clone())
                }
                _ => Err(corrupted("unexpected bitmap")),
            }
        };
        let ino = self.load(VOLUME_BITMAP)?;
        let bitmap_attr = simple(ino.attr(DATA, ""))?;
        let mut bitmap =
            stream::read_all(self, &bitmap_attr, self.cs, self.boot.clusters / 8 + 65536)?;
        if (bitmap.len() as u64) * 8 < self.boot.clusters {
            return Err(corrupted("the cluster bitmap is too small"));
        }
        // Bits after the last cluster are never free.
        let total = bitmap.len() as u64 * 8;
        let end = Run {
            lcn: Some(self.boot.clusters),
            len: total - self.boot.clusters,
        };
        mark(&mut bitmap, end, true);
        let free = bitmap.iter().map(|b| u64::from(b.count_zeros())).sum();
        let mft_attr = simple(self.mft.attr(BITMAP, ""))?;
        let mft_bitmap = stream::read_all(self, &mft_attr, self.cs, self.records() / 8 + 65536)?;
        if (mft_bitmap.len() as u64) * 8 < self.records() {
            return Err(corrupted("the MFT bitmap is too small"));
        }
        let mirror = self.load(MFT_MIRROR)?;
        let mirrored = mirror.attr(DATA, "").map_or(0, Attr::size) / u64::from(self.boot.record);
        if !(4..=1024).contains(&mirrored) {
            return Err(corrupted("unexpected $MFTMirr"));
        }
        // Leave room after the MFT, so that it grows in one piece.
        let mft_end = self
            .mft
            .attr(DATA, "")
            .and_then(|a| a.runs().last().copied())
            .map_or(0, |r| r.lcn.unwrap_or(0) + r.len);
        let cursor = (mft_end + self.boot.clusters / 8) % self.boot.clusters;
        Ok(Writer {
            bitmap,
            free,
            reserve: self.reserve()?,
            mft_bitmap,
            bitmap_attr,
            cursor,
            record_cursor: FIRST_USER,
            allocated: Vec::new(),
            freed: Vec::new(),
            records_changed: Vec::new(),
            bitmap_sectors: BTreeSet::new(),
            mft_bitmap_sectors: BTreeSet::new(),
            stale: HashSet::new(),
            mirrored,
            keep_dirty,
            dirty: keep_dirty,
            failed: false,
        })
    }

    /// Allocates `want` clusters, in as few runs as reasonable; `hint` is
    /// where the file would continue.
    pub fn alloc(&mut self, want: u64, hint: Option<u64>) -> Result<Vec<Run>, CofferError> {
        let clusters = self.boot.clusters;
        let w = self.writer()?;
        if want > w.free.saturating_sub(w.reserve) {
            return Err(CofferError::NoSpace);
        }
        let mut out = Vec::new();
        let mut left = want;
        if let Some(h) = hint.filter(|h| *h < clusters && left > 0) {
            let n = free_run(&w.bitmap, h, clusters, left);
            if n > 0 {
                w.take(
                    Run {
                        lcn: Some(h),
                        len: n,
                    },
                    &mut out,
                );
                left -= n;
            }
        }
        if left > 0 {
            // One run for the rest, or else whatever is free, in order.
            let from = w.cursor;
            let whole = find_free(&w.bitmap, from, clusters, left)
                .or_else(|| find_free(&w.bitmap, 0, clusters, left));
            if let Some(at) = whole {
                w.take(
                    Run {
                        lcn: Some(at),
                        len: left,
                    },
                    &mut out,
                );
                w.cursor = (at + left) % clusters;
                left = 0;
            }
            let mut pos = from;
            let mut wrapped = false;
            while left > 0 {
                match find_free(&w.bitmap, pos, clusters, 1) {
                    Some(at) => {
                        let n = free_run(&w.bitmap, at, clusters, left);
                        w.take(
                            Run {
                                lcn: Some(at),
                                len: n,
                            },
                            &mut out,
                        );
                        left -= n;
                        pos = at + n;
                        w.cursor = pos % clusters;
                    }
                    None if !wrapped => {
                        wrapped = true;
                        pos = 0;
                    }
                    // `free` said there was room: the count is wrong.
                    None => return Err(CofferError::NoSpace),
                }
            }
        }
        Ok(out)
    }

    /// Frees clusters when the transaction succeeds; until then nobody can
    /// reuse them, so their old contents survive a failure.
    pub fn release(&mut self, runs: &[Run]) -> Result<(), CofferError> {
        let w = self.writer()?;
        w.freed.extend(runs.iter().filter(|r| r.lcn.is_some()));
        Ok(())
    }

    /// Takes a free MFT record: its number and the header to start from.
    pub fn alloc_record(&mut self) -> Result<(u64, Header), CofferError> {
        for _ in 0..2 {
            let records = self.records();
            let mut pos = self.writer()?.record_cursor.max(FIRST_USER);
            while let Some(n) = find_free(&self.writer()?.mft_bitmap, pos, records, 1) {
                pos = n + 1;
                let raw = self.read_record(n)?;
                let mut h = Header {
                    seq: 1,
                    ..Header::default()
                };
                if raw.get(..4) == Some(b"FILE") {
                    if r16(&raw, 22)? & IN_USE != 0 {
                        continue; // the bitmap is wrong: do not trust it
                    }
                    h.seq = r16(&raw, 16)?.max(1);
                    h.usn = r16(&raw, usize::from(r16(&raw, 4)?)).unwrap_or(0);
                }
                let w = self.writer()?;
                w.set_record(n, true);
                w.record_cursor = pos;
                return Ok((n, h));
            }
            if self.writer()?.record_cursor > FIRST_USER {
                self.writer()?.record_cursor = FIRST_USER;
                continue;
            }
            break;
        }
        self.grow_mft()?;
        let n = self.records() - self.added_records();
        let w = self.writer()?;
        w.set_record(n, true);
        w.record_cursor = n + 1;
        Ok((
            n,
            Header {
                seq: 1,
                usn: 1,
                ..Header::default()
            },
        ))
    }

    /// Marks a record as free. Its sequence number grows, so references to
    /// the deleted file are recognised.
    pub fn free_record(&mut self, num: u64, h: &Header) -> Result<(), CofferError> {
        let h = Header {
            seq: match h.seq.wrapping_add(1) {
                0 => 1,
                s => s,
            },
            flags: h.flags & !IN_USE,
            links: 0,
            base: 0,
            ..h.clone()
        };
        let raw = record::build_record(num, &h, &[], self.boot.record as usize);
        self.put_record(num, &raw)?;
        self.forget(num);
        let w = self.writer()?;
        w.stale.remove(&num);
        w.set_record(num, false);
        w.record_cursor = w.record_cursor.min(num);
        Ok(())
    }

    fn added_records(&self) -> u64 {
        let size = u64::from(self.boot.record);
        stream::clusters_of(MFT_GROW * size, self.cs) * self.cs / size
    }

    fn grow_mft(&mut self) -> Result<(), CofferError> {
        let size = u64::from(self.boot.record);
        let mut mft = (*self.mft).clone();
        if !mft.ext.is_empty() {
            // An MFT in very many pieces: only its free records are used.
            return Err(CofferError::NoSpace);
        }
        let added = self.added_records();
        let first = self.records();
        if first + added >= 1 << 32 {
            return Err(CofferError::NoSpace);
        }
        let hint = mft
            .attr(DATA, "")
            .and_then(|a| a.runs().last().copied())
            .and_then(|r| r.lcn.map(|l| l + r.len));
        let new = self.alloc(stream::clusters_of(added * size, self.cs), hint)?;
        // New records are written before the MFT points at them.
        let mut raw = Vec::with_capacity((added * size) as usize);
        for i in 0..added {
            let h = Header {
                seq: 1,
                ..Header::default()
            };
            raw.extend(record::build_record(first + i, &h, &[], size as usize));
        }
        self.write_direct(&new, 0, &raw)?;
        mft.extend_stream(DATA, "", &new, first * size + added * size, self.cs)?;
        let need = align8(((first + added).div_ceil(8)) as usize) as u64;
        let (have, room, end) = match mft.attr(BITMAP, "") {
            Some(a) => (
                a.size(),
                stream::allocated(a) * self.cs,
                a.runs().last().and_then(|r| r.lcn.map(|l| l + r.len)),
            ),
            None => return Err(corrupted("the MFT has no bitmap")),
        };
        if need > have {
            let mut more = Vec::new();
            if need > room {
                more = self.alloc(1, end)?;
                self.zero_direct(&more, 0, self.cs)?;
            } else {
                // The rest of the last cluster may hold anything.
                let a = mft.attr(BITMAP, "").cloned();
                if let Some(a) = a {
                    self.put_stream(&a, have, &vec![0u8; (need - have) as usize])?;
                }
            }
            mft.extend_stream(BITMAP, "", &more, need, self.cs)?;
            self.writer()?.mft_bitmap.resize(need as usize, 0);
        }
        self.store(&mut mft)
    }

    pub fn touch(ino: &mut Inode, contents: bool) {
        let t = now().to_le_bytes();
        if let Some(si) = ino.standard_info_mut() {
            if contents {
                put(si, 8, &t);
            }
            put(si, 16, &t);
            put(si, 24, &t);
        }
    }

    /// Entries to hide from users.
    pub fn is_system(num: u64) -> bool {
        num < FIRST_USER
    }

    /// Clusters kept free for Windows. At its first mount it adds its own
    /// files to $Extend: without room for them (the file table may have to
    /// grow too, about 24 clusters in all) it refuses the volume.
    fn reserve(&self) -> Result<u64, CofferError> {
        const FOR_WINDOWS: u64 = 128;
        let name: Vec<u16> = "$RmMetadata".encode_utf16().collect();
        let extend = self.load(EXTEND)?;
        let done = Index::open(self, &extend, "$I30")?.find_name(&name)?;
        Ok(if done.is_some() { 0 } else { FOR_WINDOWS })
    }

    pub fn free_clusters(&self) -> Result<u64, CofferError> {
        if let Some(w) = &self.writer {
            return Ok(w.free.saturating_sub(w.reserve));
        }
        let ino = self.load(VOLUME_BITMAP)?;
        let a = ino
            .attr(DATA, "")
            .ok_or_else(|| corrupted("no cluster bitmap"))?;
        let mut left = self.boot.clusters;
        let mut buf = vec![0u8; 1 << 20];
        let (mut off, mut free) = (0u64, 0u64);
        while left > 0 {
            let n = stream::read(self, a, self.cs, off, &mut buf)?;
            if n == 0 {
                return Err(corrupted("the cluster bitmap is too small"));
            }
            for b in &buf[..n] {
                let bits = left.min(8) as u32;
                free += u64::from((!*b & (0xFFu16 >> (8 - bits)) as u8).count_ones());
                left -= u64::from(bits);
            }
            off += n as u64;
        }
        Ok(free.saturating_sub(self.reserve()?))
    }
}

impl Writer {
    fn take(&mut self, r: Run, out: &mut Vec<Run>) {
        mark(&mut self.bitmap, r, true);
        self.touch_bitmap(r);
        self.free -= r.len;
        self.allocated.push(r);
        runs::push(out, r);
    }

    fn touch_bitmap(&mut self, r: Run) {
        if let (Some(l), true) = (r.lcn, r.len > 0) {
            let per = SECTOR * 8;
            self.bitmap_sectors.extend(l / per..=(l + r.len - 1) / per);
        }
    }

    fn set_record(&mut self, n: u64, used: bool) {
        self.records_changed.push((n, !used));
        mark(
            &mut self.mft_bitmap,
            Run {
                lcn: Some(n),
                len: 1,
            },
            used,
        );
        self.mft_bitmap_sectors.insert(n / (SECTOR * 8));
    }
}

fn take_sectors(sectors: &mut BTreeSet<u64>, bits: &[u8]) -> Vec<(u64, Vec<u8>)> {
    std::mem::take(sectors)
        .into_iter()
        .filter_map(|s| {
            let from = (s * SECTOR) as usize;
            let to = (from + SECTOR as usize).min(bits.len());
            Some((from as u64, bits.get(from..to)?.to_vec()))
        })
        .collect()
}

pub(crate) fn mark(bits: &mut [u8], r: Run, used: bool) {
    let Some(first) = r.lcn else { return };
    let mut i = first;
    let end = first + r.len;
    while i < end {
        let byte = (i / 8) as usize;
        if byte >= bits.len() {
            return;
        }
        if i.is_multiple_of(8) && end - i >= 8 {
            bits[byte] = if used { 0xFF } else { 0 };
            i += 8;
            continue;
        }
        let m = 1u8 << (i % 8);
        if used {
            bits[byte] |= m;
        } else {
            bits[byte] &= !m;
        }
        i += 1;
    }
}

fn is_used(bits: &[u8], i: u64) -> bool {
    bits.get((i / 8) as usize)
        .is_none_or(|b| b & (1 << (i % 8)) != 0)
}

/// Free clusters starting exactly at `at`, up to `max`.
fn free_run(bits: &[u8], at: u64, end: u64, max: u64) -> u64 {
    let stop = end.min(at.saturating_add(max));
    let mut i = at;
    while i < stop {
        if i.is_multiple_of(8) && stop - i >= 8 && bits.get((i / 8) as usize) == Some(&0) {
            i += 8;
        } else if is_used(bits, i) {
            break;
        } else {
            i += 1;
        }
    }
    i - at
}

/// First run of `want` free bits in `[from, end)`.
fn find_free(bits: &[u8], from: u64, end: u64, want: u64) -> Option<u64> {
    let mut i = from;
    while i < end && end - i >= want {
        if i.is_multiple_of(8) && bits.get((i / 8) as usize) == Some(&0xFF) {
            i += 8;
            continue;
        }
        let n = free_run(bits, i, end, want);
        if n >= want {
            return Some(i);
        }
        i += n + 1;
    }
    None
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn bit_search() {
        let mut b = vec![0u8; 8];
        mark(
            &mut b,
            Run {
                lcn: Some(0),
                len: 13,
            },
            true,
        );
        mark(
            &mut b,
            Run {
                lcn: Some(20),
                len: 2,
            },
            true,
        );
        assert_eq!(find_free(&b, 0, 64, 1), Some(13));
        assert_eq!(find_free(&b, 0, 64, 8), Some(22));
        assert_eq!(find_free(&b, 0, 64, 42), Some(22));
        assert_eq!(find_free(&b, 0, 64, 43), None);
        assert_eq!(free_run(&b, 13, 64, 100), 7);
        mark(
            &mut b,
            Run {
                lcn: Some(0),
                len: 13,
            },
            false,
        );
        assert_eq!(find_free(&b, 0, 64, 20), Some(0));
        assert!(is_used(&b, 64)); // outside: never free
    }
}
