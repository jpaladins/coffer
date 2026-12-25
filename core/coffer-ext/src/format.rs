// SPDX-License-Identifier: GPL-3.0-or-later
//! Creates an empty ext4 volume, laid out as Linux does it: the tables of
//! 16 groups together, checksums on all metadata, a journal unless the
//! volume is very small.
use crate::bytes::{corrupted, crc32c, now, put, set_bits, w16, w32};
use crate::core::*;
use crate::dir::{put_entry, seal, Entry, TYPE_DIR};
use crate::inode::{Inode, DIRECTORY, EXTENTS, JOURNAL, LINKS, MAP, REGULAR, ROOT};
use crate::superblock as sb;
use crate::superblock::{Super, SUPER_LEN, SUPER_OFFSET};
use coffer_crypto::CofferError;
use coffer_volume::BlockDevice;
use std::sync::Arc;

/// Smallest volume (without the container's headers).
pub const MIN_VOLUME: u64 = 2 << 20;

const BS: u64 = 4096;
const PER_GROUP: u64 = 8 * BS;
const INODE: usize = 256;
const INODES_PER_BLOCK: u64 = BS / INODE as u64;
const DESC: usize = 64;
const FLEX: u64 = 16;
const FIRST_INO: u32 = 11;
/// Blocks of "lost+found": there must be room when the volume is full.
const LOST_BLOCKS: u64 = 4;
/// First user of a computer with Linux, almost everywhere.
const OWNER: u16 = 1000;

/// Blocks of the journal.
fn journal_blocks(blocks: u64) -> u64 {
    match blocks {
        0..8192 => 0,
        8192..32768 => 1024,
        32768..262_144 => 4096,
        262_144..524_288 => 8192,
        _ => 16384,
    }
}

struct Layout {
    blocks: u64,
    groups: u64,
    desc_blocks: u64,
    inodes_per_group: u64,
    table: u64,
}

impl Layout {
    fn new(bytes: u64) -> Result<Self, CofferError> {
        let mut blocks = bytes / BS;
        if bytes < MIN_VOLUME || blocks > u64::from(u32::MAX) {
            return Err(CofferError::InvalidSize(format!("{bytes} bytes for ext4")));
        }
        let ratio = if bytes < 512 << 20 { 8192 } else { 16384 };
        loop {
            let groups = blocks.div_ceil(PER_GROUP);
            let table = (blocks * BS / ratio)
                .div_ceil(groups)
                .div_ceil(INODES_PER_BLOCK)
                .clamp(2, PER_GROUP / INODES_PER_BLOCK);
            let l = Self {
                blocks,
                groups,
                desc_blocks: (groups * DESC as u64).div_ceil(BS),
                inodes_per_group: table * INODES_PER_BLOCK,
                table,
            };
            // A last group with hardly any room for files is left out.
            let last = blocks - (groups - 1) * PER_GROUP;
            if groups == 1 || last >= 1 + l.desc_blocks + 2 + table + 50 {
                return Ok(l);
            }
            blocks -= last;
        }
    }
}

/// The volume while it is being made: what is used in each group.
struct Maker {
    s: Super,
    l: Layout,
    dev: Arc<dyn BlockDevice>,
    descs: Vec<u8>,
    /// Next free block of the first group.
    next: u64,
}

impl Maker {
    fn write(&self, block: u64, d: &[u8]) -> Result<(), CofferError> {
        self.dev.write_at(block * BS, d)
    }

    fn take(&mut self, n: u64) -> u64 {
        self.next += n;
        self.next - n
    }

    /// Blocks at the start of a group with copies of superblock and
    /// descriptors.
    fn head(&self, g: u64) -> u64 {
        if self.s.has_super(g) {
            1 + self.l.desc_blocks
        } else {
            0
        }
    }

    fn seed(&self, ino: &Inode) -> u32 {
        let c = crc32c(self.s.seed, &ino.num.to_le_bytes());
        crc32c(c, &ino.generation().to_le_bytes())
    }

    /// An inode whose contents are `len` blocks from `at`.
    fn inode(&self, num: u32, mode: u16, at: u64, len: u64, links: u16) -> Inode {
        let mut i = Inode::new(num, INODE, mode, None, 32);
        i.set_flags(EXTENTS);
        i.set_size(len * BS);
        i.set_units(len * (BS / 512));
        w16(&mut i.raw, LINKS, links);
        let m = &mut i.raw[MAP];
        for (o, v) in [
            (0, 0xF30A),
            (2, 1),
            (4, 4),
            (16, len as u16),
            (18, (at >> 32) as u16),
        ] {
            w16(m, o, v);
        }
        w32(m, 20, at as u32);
        i
    }

    fn store(&self, table: &mut [u8], mut i: Inode) {
        let c = crc32c(self.seed(&i), &i.raw);
        w16(&mut i.raw, 0x7C, c as u16);
        w16(&mut i.raw, 0x82, (c >> 16) as u16);
        put(table, (i.num as usize - 1) * INODE, &i.raw);
    }

    fn directory(
        &self,
        i: &Inode,
        at: u64,
        len: u64,
        names: &[(u32, &str)],
    ) -> Result<(), CofferError> {
        let room = BS as usize - 12;
        for n in 0..len {
            let mut b = vec![0u8; BS as usize];
            let mut o = 0;
            let list = if n == 0 { names } else { &[] };
            for (k, (ino, name)) in list.iter().enumerate() {
                let e = Entry {
                    ino: *ino,
                    kind: TYPE_DIR,
                    name: name.as_bytes().to_vec(),
                };
                let len = (8 + name.len()).next_multiple_of(4);
                let len = if k + 1 == list.len() { room - o } else { len };
                put_entry(&mut b, o, len, &e);
                o += len;
            }
            if list.is_empty() {
                w16(&mut b, 4, room as u16);
            }
            seal(&mut b, self.seed(i));
            self.write(at + n, &b)?;
        }
        Ok(())
    }

    /// Where bitmaps and tables of every group are.
    fn place_tables(&mut self) {
        let mut used = vec![0u64; self.l.groups as usize];
        for g in 0..self.l.groups {
            let lead = g / FLEX * FLEX;
            let n = (self.l.groups - lead).min(FLEX);
            let base = lead * PER_GROUP + self.head(lead);
            let i = g - lead;
            let d = &mut self.descs[g as usize * DESC..][..DESC];
            for (f, at) in [
                (BLOCK_BITMAP, base + i),
                (INODE_BITMAP, base + n + i),
                (INODE_TABLE, base + 2 * n + i * self.l.table),
            ] {
                w32(d, f.0, at as u32);
                w32(d, f.1, (at >> 32) as u32);
            }
            used[lead as usize] = 2 * n + n * self.l.table;
        }
        self.next = self.head(0) + used[0];
        for g in 0..self.l.groups {
            let taken = self.head(g) + used[g as usize];
            let (len, per) = (self.s.group_len(g), self.l.inodes_per_group);
            // Bitmaps that say nothing are left for later; the last group
            // always has its own.
            let mut flags = INODES_UNSET;
            if used[g as usize] == 0 && g + 1 < self.l.groups {
                flags |= BLOCKS_UNSET;
            }
            let d = &mut self.descs[g as usize * DESC..][..DESC];
            w16(d, GROUP_FLAGS, flags);
            w16(d, FREE_BLOCKS.0, (len - taken) as u16);
            w16(d, FREE_INODES.0, per as u16);
            w16(d, UNUSED_INODES.0, per as u16);
        }
    }
}

fn superblock(l: &Layout, label: &str, id: &[u8; 32], journal: bool) -> Vec<u8> {
    let mut s = vec![0u8; SUPER_LEN];
    let t = now() as u32;
    let compat = sb::EXT_ATTR | sb::DIR_INDEX | if journal { sb::HAS_JOURNAL } else { 0 };
    let ro = sb::SPARSE_SUPER
        | sb::LARGE_FILE
        | sb::HUGE_FILE
        | sb::DIR_NLINK
        | sb::EXTRA_ISIZE
        | sb::METADATA_CSUM;
    for (o, v) in [
        (0, (l.groups * l.inodes_per_group) as u32),
        (4, l.blocks as u32),
        (0x18, 2), // 4 KiB
        (0x1C, 2),
        (0x20, PER_GROUP as u32),
        (0x24, PER_GROUP as u32),
        (0x28, l.inodes_per_group as u32),
        (0x30, t),
        (0x40, t),
        (0x4C, 1),
        (0x54, FIRST_INO),
        (0x5C, compat),
        (0x60, sb::FILETYPE | sb::EXTENTS | sb::BITS64 | sb::FLEX_BG),
        (0x64, ro),
        (0x100, 0xC), // extended attributes and lists of permissions
        (0x108, t),
        (0x160, 1),
    ] {
        w32(&mut s, o, v);
    }
    for (o, v) in [
        (0x36, 0xFFFF),
        (0x38, 0xEF53),
        (0x3A, 1),
        (0x3C, 1),
        (0x58, INODE as u16),
        (0xFE, DESC as u16),
        (0x15C, 32),
        (0x15E, 32),
    ] {
        w16(&mut s, o, v);
    }
    put(&mut s, 0x68, &id[..16]);
    s[0x68 + 6] = s[0x68 + 6] & 0x0F | 0x40; // a random UUID
    s[0x68 + 8] = s[0x68 + 8] & 0x3F | 0x80;
    let mut end = label.len().min(16);
    while !label.is_char_boundary(end) {
        end -= 1;
    }
    put(&mut s, 0x78, &label.as_bytes()[..end]);
    put(&mut s, 0xEC, &id[16..]);
    s[0xFC] = 1; // hash of the names in indexes
    s[0x174] = FLEX.ilog2() as u8;
    s[0x175] = 1; // CRC-32C
    s
}

/// 32 bytes that differ from volume to volume (they only tell volumes apart).
fn identity(serial: u32) -> [u8; 32] {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut id = [0u8; 32];
    let mut c = crc32c(serial, &t.to_le_bytes());
    for part in id.chunks_mut(4) {
        c = crc32c(c, &serial.to_le_bytes())
            .wrapping_mul(0x9E37_79B1)
            .rotate_left(13);
        part.copy_from_slice(&c.to_le_bytes());
    }
    id
}

pub fn format(dev: Arc<dyn BlockDevice>, label: &str, serial: u32) -> Result<(), CofferError> {
    let l = Layout::new(dev.len())?;
    let journal = journal_blocks(l.blocks);
    let raw = superblock(&l, label, &identity(serial), journal > 0);
    let s = Super::parse_new(raw, dev.len())?;
    // Until the end there is no volume here.
    dev.write_at(0, &[0; BS as usize])?;
    let mut m = Maker {
        descs: vec![0; l.groups as usize * DESC],
        s,
        l,
        dev,
        next: 0,
    };
    m.place_tables();
    let (l_groups, per, table_blocks) = (m.l.groups, m.l.inodes_per_group, m.l.table);

    let mut table = vec![0u8; (table_blocks * BS) as usize];
    let root_at = m.take(1);
    let mut root = m.inode(ROOT, DIRECTORY | 0o777, root_at, 1, 3);
    for o in [2, 0x18] {
        w16(&mut root.raw, o, OWNER);
    }
    m.directory(
        &root,
        root_at,
        1,
        &[(ROOT, "."), (ROOT, ".."), (FIRST_INO, "lost+found")],
    )?;
    let lost_at = m.take(LOST_BLOCKS);
    let lost = m.inode(FIRST_INO, DIRECTORY | 0o700, lost_at, LOST_BLOCKS, 2);
    m.directory(
        &lost,
        lost_at,
        LOST_BLOCKS,
        &[(FIRST_INO, "."), (ROOT, "..")],
    )?;
    m.store(&mut table, root);
    m.store(&mut table, lost);
    if journal > 0 {
        let at = m.take(journal);
        let ino = m.inode(JOURNAL, REGULAR | 0o600, at, journal, 1);
        let zeros = vec![0u8; 1 << 20];
        for n in (0..journal).step_by(zeros.len() / BS as usize) {
            m.write(at + n, &zeros)?;
        }
        // Big-endian, unlike the rest.
        let mut b = vec![0u8; BS as usize];
        for (o, v) in [
            (0, 0xC03B_3998u32),
            (4, 4),
            (0xC, BS as u32),
            (0x10, journal as u32),
            (0x14, 1),
            (0x18, 1),
            (0x40, 1),
        ] {
            put(&mut b, o, &v.to_be_bytes());
        }
        m.write(at, &b)?;
        w32(&mut m.s.raw, 0xE0, JOURNAL);
        m.s.raw[0xFD] = 1; // where the journal is, once more
        put(&mut m.s.raw, 0x10C, ino.map());
        w32(&mut m.s.raw, 0x10C + 64, (journal * BS) as u32);
        m.store(&mut table, ino);
    }
    let first = m.s.group_len(0);
    if m.next >= first {
        return Err(corrupted("first group too small"));
    }
    {
        let used = u64::from(FIRST_INO);
        let d = &mut m.descs[..DESC];
        w16(d, GROUP_FLAGS, TABLE_ZEROED);
        w16(d, FREE_BLOCKS.0, (first - m.next) as u16);
        w16(d, FREE_INODES.0, (per - used) as u16);
        w16(d, UNUSED_INODES.0, (per - used) as u16);
        w16(d, DIRECTORIES.0, 2);
    }

    let mut free = 0;
    for g in 0..l_groups {
        let d = m.descs[g as usize * DESC..][..DESC].to_vec();
        let at = |f: (usize, usize)| {
            u64::from(crate::bytes::r32(&d, f.0)) | u64::from(crate::bytes::r32(&d, f.1)) << 32
        };
        let flags = crate::bytes::r16(&d, GROUP_FLAGS);
        let len = m.s.group_len(g);
        let left = u64::from(crate::bytes::r16(&d, FREE_BLOCKS.0));
        free += left;
        let (mut blocks, mut inodes) = (None, None);
        if flags & BLOCKS_UNSET == 0 {
            let mut b = vec![0u8; BS as usize];
            set_bits(&mut b, 0, len - left, true);
            set_bits(&mut b, len, 8 * BS - len, true);
            m.write(at(BLOCK_BITMAP), &b)?;
            blocks = Some(b);
        }
        if flags & INODES_UNSET == 0 {
            let mut b = vec![0u8; BS as usize];
            set_bits(&mut b, 0, u64::from(FIRST_INO), true);
            set_bits(&mut b, per, 8 * BS - per, true);
            m.write(at(INODE_BITMAP), &b)?;
            inodes = Some(b);
        }
        let d = &mut m.descs[g as usize * DESC..][..DESC];
        seal_desc(&m.s, g, d, blocks.as_deref(), inodes.as_deref());
    }
    let at = u64::from(crate::bytes::r32(&m.descs, INODE_TABLE.0));
    m.write(at, &table)?;
    let inodes = l_groups * per - u64::from(FIRST_INO);
    m.s.set_free(free, inodes as u32);
    let mut descs = m.descs.clone();
    descs.resize((m.l.desc_blocks * BS) as usize, 0);
    // The copies first, the volume itself last.
    for g in (0..l_groups).rev() {
        if !m.s.has_super(g) {
            continue;
        }
        w16(&mut m.s.raw, 0x5A, g as u16);
        m.s.seal();
        m.write(g * PER_GROUP + 1, &descs)?;
        let skip = if g == 0 { SUPER_OFFSET } else { 0 };
        m.dev.write_at(g * PER_GROUP * BS + skip, &m.s.raw)?;
    }
    m.dev.flush()
}
