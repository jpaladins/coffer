// SPDX-License-Identifier: GPL-3.0-or-later
//! Volume state: group descriptors, caches, transactions.
use crate::bytes::{corrupted, crc16, crc32c, r16, r32, w16, w32};
use crate::dir::Names;
use crate::inode::{Inode, JOURNAL};
use crate::superblock::{Super, HAS_JOURNAL, SUPER_LEN, SUPER_OFFSET};
use coffer_crypto::CofferError;
use coffer_volume::BlockDevice;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

const INODE_CACHE: usize = 256;
const PATH_CACHE: usize = 1024;

// Fields of a group descriptor: low half, high half (64-byte ones only).
pub(crate) const BLOCK_BITMAP: (usize, usize) = (0, 0x20);
pub(crate) const INODE_BITMAP: (usize, usize) = (4, 0x24);
pub(crate) const INODE_TABLE: (usize, usize) = (8, 0x28);
pub(crate) const FREE_BLOCKS: (usize, usize) = (0xC, 0x2C);
pub(crate) const FREE_INODES: (usize, usize) = (0xE, 0x2E);
pub(crate) const DIRECTORIES: (usize, usize) = (0x10, 0x30);
pub(crate) const UNUSED_INODES: (usize, usize) = (0x1C, 0x32);
const BLOCK_BITMAP_SUM: (usize, usize) = (0x18, 0x38);
const INODE_BITMAP_SUM: (usize, usize) = (0x1A, 0x3A);
pub(crate) const GROUP_FLAGS: usize = 0x12;
const GROUP_SUM: usize = 0x1E;
/// Bitmaps not written yet: everything the group does not need is free.
pub(crate) const INODES_UNSET: u16 = 1;
pub(crate) const BLOCKS_UNSET: u16 = 2;
pub(crate) const TABLE_ZEROED: u16 = 4;

/// Exists only on writable volumes.
#[derive(Default)]
pub(crate) struct Writer {
    // ---- the running transaction ----
    /// Descriptors changed, as they were before.
    touched: BTreeMap<u64, Vec<u8>>,
    /// Freed only after nothing on the device refers to them any more.
    pub freed: Vec<(u64, u64)>,
    pub freed_inodes: Vec<(u32, bool)>,
    // ---- across transactions ----
    /// The volume was already waiting for a check: it stays so.
    keep_dirty: bool,
    dirty: bool,
    /// A write failed half way: nothing else is written.
    failed: bool,
}

pub(crate) struct Core {
    pub dev: Arc<dyn BlockDevice>,
    pub sb: Super,
    descs: Vec<u8>,
    inodes: HashMap<u32, Arc<Inode>>,
    /// Resolved paths.
    pub paths: HashMap<String, u32>,
    /// Names in the directories used last.
    pub dirs: HashMap<u32, Names>,
    /// Blocks changed by the running transaction, not on the device yet.
    pending: HashMap<u64, Vec<u8>>,
    pub writer: Option<Writer>,
    pub was_dirty: bool,
}

/// Checksum of a group descriptor.
pub(crate) fn desc_sum(sb: &Super, g: u64, d: &[u8]) -> u16 {
    let num = (g as u32).to_le_bytes();
    let (head, tail) = (&d[..GROUP_SUM], &d[GROUP_SUM + 2..]);
    if sb.checksums() {
        let c = crc32c(crc32c(sb.seed, &num), head);
        crc32c(crc32c(c, &[0, 0]), tail) as u16
    } else {
        crc16(crc16(crc16(crc16(!0, sb.uuid()), &num), head), tail)
    }
}

/// Sets the checksums of a descriptor whose bitmaps are the ones given.
pub(crate) fn seal_desc(
    sb: &Super,
    g: u64,
    d: &mut [u8],
    blocks: Option<&[u8]>,
    inodes: Option<&[u8]>,
) {
    let mut set = |f: (usize, usize), b: Option<&[u8]>, bits: u64| {
        if let Some(b) = b.filter(|_| sb.checksums()) {
            let c = crc32c(sb.seed, &b[..(bits / 8) as usize]);
            w16(d, f.0, c as u16);
            if d.len() >= 64 {
                w16(d, f.1, (c >> 16) as u16);
            }
        }
    };
    set(BLOCK_BITMAP_SUM, blocks, sb.per_group);
    set(INODE_BITMAP_SUM, inodes, u64::from(sb.inodes_per_group));
    if sb.group_checksums() {
        let c = desc_sum(sb, g, d);
        w16(d, GROUP_SUM, c);
    }
}

impl Core {
    pub fn open(dev: Arc<dyn BlockDevice>, writable: bool) -> Result<Self, CofferError> {
        let mut raw = vec![0u8; SUPER_LEN];
        dev.read_at(SUPER_OFFSET, &mut raw)?;
        let sb = Super::parse(raw, dev.len())?;
        let mut c = Self {
            dev,
            descs: Vec::new(),
            inodes: HashMap::new(),
            paths: HashMap::new(),
            dirs: HashMap::new(),
            pending: HashMap::new(),
            writer: None,
            was_dirty: !sb.is_clean() || sb.needs_recovery() || sb.has_errors(),
            sb,
        };
        let len = c.sb.groups as usize * c.sb.desc_size;
        for n in 0..c.sb.groups.div_ceil(c.sb.descs_per_block()) {
            let b = c.block(c.sb.desc_block(n))?;
            c.descs.extend(b);
        }
        c.descs.truncate(len);
        let groups_ok = c.check_groups()?;
        // Without the check above nothing below can be trusted.
        let closed = c.journal_closed().unwrap_or(false);
        c.was_dirty |= !groups_ok || !closed;
        if writable && groups_ok && closed && c.sb.can_write() {
            c.writer = Some(Writer {
                keep_dirty: !c.sb.is_clean(),
                ..Default::default()
            });
        }
        Ok(c)
    }

    /// Fails if the tables are outside the volume; false if a checksum or a
    /// count is wrong, or if they overlap what is known to be elsewhere.
    fn check_groups(&self) -> Result<bool, CofferError> {
        let sb = &self.sb;
        let mut ok = true;
        for g in 0..sb.groups {
            let d = self.desc(g);
            for (f, n) in [
                (BLOCK_BITMAP, 1),
                (INODE_BITMAP, 1),
                (INODE_TABLE, self.table_blocks()),
            ] {
                let at = self.location(g, f);
                if at <= sb.first_data || at.checked_add(n).is_none_or(|e| e > sb.blocks) {
                    return Err(corrupted("group descriptor"));
                }
            }
            ok &= !sb.group_checksums() || r16(d, GROUP_SUM) == desc_sum(sb, g, d);
            ok &= self.count(g, FREE_BLOCKS) <= sb.group_len(g)
                && self.count(g, FREE_INODES) <= u64::from(sb.inodes_per_group)
                && self.count(g, UNUSED_INODES) <= u64::from(sb.inodes_per_group);
        }
        Ok(ok)
    }

    /// Is there nothing to replay in the journal?
    fn journal_closed(&self) -> Result<bool, CofferError> {
        if self.sb.compat & HAS_JOURNAL == 0 {
            return Ok(true);
        }
        if r32(&self.sb.raw, 0xE0) != JOURNAL {
            return Ok(false); // on another device
        }
        let ino = self.load(JOURNAL)?;
        let at = self.runs(&ino, 0, 1)?.first().and_then(|r| r.disk);
        let b = self.block(at.ok_or_else(|| corrupted("journal"))?)?;
        // Big-endian, unlike the rest.
        Ok(b[..4] == [0xC0, 0x3B, 0x39, 0x98] && b[0x1C..0x20] == [0; 4])
    }

    // -------------------------------------------------------------- groups

    pub fn desc(&self, g: u64) -> &[u8] {
        let n = self.sb.desc_size;
        &self.descs[g as usize * n..][..n]
    }

    /// The descriptor, to change it.
    pub fn desc_mut(&mut self, g: u64) -> Result<&mut [u8], CofferError> {
        let n = self.sb.desc_size;
        let d = &mut self.descs[g as usize * n..][..n];
        let w = self.writer.as_mut().ok_or(CofferError::ReadOnly)?;
        w.touched.entry(g).or_insert_with(|| d.to_vec());
        Ok(d)
    }

    /// Number of a block, in descriptor `g`.
    pub fn location(&self, g: u64, f: (usize, usize)) -> u64 {
        let d = self.desc(g);
        let high = if d.len() >= 64 { r32(d, f.1) } else { 0 };
        u64::from(r32(d, f.0)) | u64::from(high) << 32
    }

    pub fn count(&self, g: u64, f: (usize, usize)) -> u64 {
        let d = self.desc(g);
        let high = if d.len() >= 64 { r16(d, f.1) } else { 0 };
        u64::from(r16(d, f.0)) | u64::from(high) << 16
    }

    pub fn set_count(&mut self, g: u64, f: (usize, usize), n: u64) -> Result<(), CofferError> {
        let d = self.desc_mut(g)?;
        w16(d, f.0, n as u16);
        if d.len() >= 64 {
            w16(d, f.1, (n >> 16) as u16);
        }
        Ok(())
    }

    pub fn group_flags(&self, g: u64) -> u16 {
        if self.sb.group_checksums() {
            r16(self.desc(g), GROUP_FLAGS)
        } else {
            0
        }
    }

    pub fn table_blocks(&self) -> u64 {
        (u64::from(self.sb.inodes_per_group) * self.sb.inode_size as u64).div_ceil(self.sb.bs)
    }

    pub fn free_blocks(&self) -> u64 {
        (0..self.sb.groups)
            .map(|g| self.count(g, FREE_BLOCKS))
            .sum()
    }

    // ------------------------------------------------------------- reading

    pub fn check_block(&self, n: u64, len: u64) -> Result<(), CofferError> {
        if n <= self.sb.first_data || n.checked_add(len).is_none_or(|e| e > self.sb.blocks) {
            return Err(corrupted("block outside the volume"));
        }
        Ok(())
    }

    pub fn block(&self, n: u64) -> Result<Vec<u8>, CofferError> {
        if let Some(b) = self.pending.get(&n) {
            return Ok(b.clone());
        }
        let mut b = vec![0u8; self.sb.bs as usize];
        self.dev.read_at(n * self.sb.bs, &mut b)?;
        Ok(b)
    }

    /// Part of a block.
    pub fn get(&self, n: u64, skip: usize, len: usize) -> Result<Vec<u8>, CofferError> {
        if let Some(b) = self.pending.get(&n) {
            return Ok(b[skip..skip + len].to_vec());
        }
        let mut b = vec![0u8; len];
        self.dev.read_at(n * self.sb.bs + skip as u64, &mut b)?;
        Ok(b)
    }

    /// Block of the inode tables with inode `num`, and the place inside it.
    pub fn inode_place(&self, num: u32) -> Result<(u64, usize), CofferError> {
        if num == 0 || num > self.sb.inodes {
            return Err(corrupted("number of a file"));
        }
        let i = u64::from(num - 1);
        let per = u64::from(self.sb.inodes_per_group);
        let off = i % per * self.sb.inode_size as u64;
        let table = self.location(i / per, INODE_TABLE);
        Ok((table + off / self.sb.bs, (off % self.sb.bs) as usize))
    }

    pub fn inode_sum(&self, ino: &Inode) -> (u32, bool) {
        let mut raw = ino.raw.clone();
        let wide = ino.reaches(0x84);
        w16(&mut raw, 0x7C, 0);
        if wide {
            w16(&mut raw, 0x82, 0);
        }
        let c = crc32c(self.file_seed(ino), &raw);
        (if wide { c } else { c & 0xFFFF }, wide)
    }

    /// Start of the checksums of everything that belongs to a file.
    pub fn file_seed(&self, ino: &Inode) -> u32 {
        let c = crc32c(self.sb.seed, &ino.num.to_le_bytes());
        crc32c(c, &ino.generation().to_le_bytes())
    }

    pub fn parse_inode(&self, num: u32, raw: &[u8]) -> Result<Inode, CofferError> {
        let ino = Inode {
            num,
            raw: raw.to_vec(),
        };
        if ino.links() == 0 && num != JOURNAL {
            return Err(corrupted("file already deleted"));
        }
        if self.sb.checksums() {
            let (want, wide) = self.inode_sum(&ino);
            let high = if wide { r16(raw, 0x82) } else { 0 };
            if want != u32::from(r16(raw, 0x7C)) | u32::from(high) << 16 {
                return Err(corrupted("checksum of a file"));
            }
        }
        Ok(ino)
    }

    pub fn load(&self, num: u32) -> Result<Inode, CofferError> {
        let (n, skip) = self.inode_place(num)?;
        let raw = self.get(n, skip, self.sb.inode_size)?;
        self.parse_inode(num, &raw)
    }

    /// The file `num`, from the cache if it is there.
    pub fn inode(&mut self, num: u32) -> Result<Arc<Inode>, CofferError> {
        if let Some(i) = self.inodes.get(&num) {
            return Ok(i.clone());
        }
        let i = Arc::new(self.load(num)?);
        self.remember(i.clone());
        Ok(i)
    }

    pub fn cached(&self, num: u32) -> Option<Arc<Inode>> {
        self.inodes.get(&num).cloned()
    }

    fn remember(&mut self, i: Arc<Inode>) {
        if self.inodes.len() >= INODE_CACHE {
            self.inodes.clear();
        }
        self.inodes.insert(i.num, i);
    }

    pub fn forget(&mut self, num: u32) {
        self.inodes.remove(&num);
        self.dirs.remove(&num);
    }

    pub fn remember_path(&mut self, path: &str, num: u32) {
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
        let done = f(self);
        let ready = match &done {
            Ok(_) => self.commit(),
            Err(_) => Ok(()),
        };
        if let Err(e) = ready {
            self.rollback();
            self.writer()?.failed = true;
            return Err(e);
        }
        if done.is_err() {
            self.rollback();
        }
        done
    }

    fn rollback(&mut self) {
        self.pending.clear();
        self.inodes.clear();
        self.paths.clear();
        self.dirs.clear();
        let n = self.sb.desc_size;
        if let Some(w) = &mut self.writer {
            for (g, old) in std::mem::take(&mut w.touched) {
                self.descs[g as usize * n..][..n].copy_from_slice(&old);
            }
            w.freed.clear();
            w.freed_inodes.clear();
        }
    }

    /// Two rounds, so that being stopped in the middle can only leave space
    /// marked as used by nobody: first what was allocated and everything
    /// that refers to it, then what was freed.
    fn commit(&mut self) -> Result<(), CofferError> {
        self.write_pending()?;
        let w = self.writer()?;
        let (blocks, inodes) = (
            std::mem::take(&mut w.freed),
            std::mem::take(&mut w.freed_inodes),
        );
        if blocks.is_empty() && inodes.is_empty() {
            return Ok(());
        }
        for (at, len) in blocks {
            self.release_blocks(at, len)?;
        }
        for (num, dir) in inodes {
            self.release_inode(num, dir)?;
        }
        self.write_pending()
    }

    fn write_pending(&mut self) -> Result<(), CofferError> {
        // Bitmaps first: see `commit`.
        let mut order = Vec::new();
        for g in std::mem::take(&mut self.writer()?.touched).into_keys() {
            let maps = [BLOCK_BITMAP, INODE_BITMAP].map(|f| self.location(g, f));
            let [blocks, inodes] = maps.map(|n| self.pending.get(&n).cloned());
            order.extend(maps.iter().filter(|n| self.pending.contains_key(n)));
            let mut d = self.desc(g).to_vec();
            seal_desc(&self.sb, g, &mut d, blocks.as_deref(), inodes.as_deref());
            let per = self.sb.descs_per_block();
            let n = d.len();
            let skip = (g % per) as usize * n;
            self.put(self.sb.desc_block(g / per), skip, &d)?;
            self.descs[g as usize * n..][..n].copy_from_slice(&d);
        }
        if self.pending.is_empty() {
            return Ok(());
        }
        self.set_dirty(true)?;
        order.sort_unstable();
        order.dedup();
        let first = order.len();
        let mut rest: Vec<u64> = self.pending.keys().copied().collect();
        rest.sort_unstable();
        order.extend(rest);
        let bs = self.sb.bs;
        let mut run: Vec<u8> = Vec::new();
        let mut start = 0;
        for (i, n) in order.iter().enumerate() {
            if run.is_empty() {
                start = *n;
            }
            run.extend(self.pending.get(n).into_iter().flatten());
            let last = i + 1 == first || order.get(i + 1) != Some(&(n + 1));
            if last || run.len() >= 1 << 20 {
                self.dev.write_at(start * bs, &run)?;
                run.clear();
            }
        }
        self.pending.clear();
        Ok(())
    }

    /// Changes metadata: seen at once by reads here, on the device at commit.
    pub fn put(&mut self, n: u64, skip: usize, data: &[u8]) -> Result<(), CofferError> {
        self.writer()?;
        if n >= self.sb.blocks || skip + data.len() > self.sb.bs as usize {
            return Err(corrupted("metadata outside its block"));
        }
        if !self.pending.contains_key(&n) {
            let b = if data.len() < self.sb.bs as usize {
                self.block(n)?
            } else {
                vec![0; data.len()]
            };
            self.pending.insert(n, b);
        }
        if let Some(b) = self.pending.get_mut(&n) {
            b[skip..skip + data.len()].copy_from_slice(data);
        }
        Ok(())
    }

    pub fn store(&mut self, mut ino: Inode) -> Result<(), CofferError> {
        if self.sb.checksums() {
            let (sum, wide) = self.inode_sum(&ino);
            w16(&mut ino.raw, 0x7C, sum as u16);
            if wide {
                w16(&mut ino.raw, 0x82, (sum >> 16) as u16);
            }
        }
        let (n, skip) = self.inode_place(ino.num)?;
        self.put(n, skip, &ino.raw)?;
        self.remember(Arc::new(ino));
        Ok(())
    }

    // --------------------------------------------------------- clean flag

    fn write_super(&mut self) -> Result<(), CofferError> {
        let blocks = self.free_blocks();
        let inodes: u64 = (0..self.sb.groups)
            .map(|g| self.count(g, FREE_INODES))
            .sum();
        self.sb.set_free(blocks, inodes as u32);
        w32(&mut self.sb.raw, 0x30, crate::bytes::now() as u32);
        self.sb.seal();
        self.dev.write_at(SUPER_OFFSET, &self.sb.raw)
    }

    /// Sets or clears "check this volume" on the device, right away.
    fn set_dirty(&mut self, on: bool) -> Result<(), CofferError> {
        let w = self.writer()?;
        if w.dirty == on {
            return Ok(());
        }
        let clean = !on && !w.keep_dirty;
        self.dev.flush()?;
        self.sb.set_clean(clean);
        self.write_super()?;
        self.dev.flush()?;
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
}
