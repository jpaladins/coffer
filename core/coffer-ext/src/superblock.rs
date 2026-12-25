// SPDX-License-Identifier: GPL-3.0-or-later
//! The superblock: geometry and features of the volume.
use crate::bytes::{corrupted, crc32c, r16, r32, w16, w32};
use coffer_crypto::CofferError;
use coffer_vfs::FsKind;

pub(crate) const SUPER_OFFSET: u64 = 1024;
pub(crate) const SUPER_LEN: usize = 1024;
const MAGIC: u16 = 0xEF53;
const CHECKSUM: usize = 0x3FC;

// Features. `compat`: may be ignored.
pub(crate) const HAS_JOURNAL: u32 = 0x4;
pub(crate) const EXT_ATTR: u32 = 0x8;
pub(crate) const DIR_INDEX: u32 = 0x20;
const SPARSE_SUPER2: u32 = 0x200;
// `incompat`: must be known even to read.
pub(crate) const FILETYPE: u32 = 0x2;
const RECOVER: u32 = 0x4;
const META_BG: u32 = 0x10;
pub(crate) const EXTENTS: u32 = 0x40;
pub(crate) const BITS64: u32 = 0x80;
const MMP: u32 = 0x100;
pub(crate) const FLEX_BG: u32 = 0x200;
const EA_INODE: u32 = 0x400;
const CSUM_SEED: u32 = 0x2000;
const LARGEDIR: u32 = 0x4000;
const INLINE_DATA: u32 = 0x8000;
const ENCRYPT: u32 = 0x1_0000;
const CASEFOLD: u32 = 0x2_0000;
const CAN_READ: u32 = FILETYPE
    | RECOVER
    | META_BG
    | EXTENTS
    | BITS64
    | MMP
    | FLEX_BG
    | EA_INODE
    | CSUM_SEED
    | LARGEDIR
    | INLINE_DATA
    | ENCRYPT
    | CASEFOLD;
const CAN_WRITE: u32 = FILETYPE | META_BG | EXTENTS | BITS64 | FLEX_BG | CSUM_SEED;
// `ro_compat`: must be known to write.
pub(crate) const SPARSE_SUPER: u32 = 0x1;
pub(crate) const LARGE_FILE: u32 = 0x2;
pub(crate) const HUGE_FILE: u32 = 0x8;
pub(crate) const GDT_CSUM: u32 = 0x10;
pub(crate) const DIR_NLINK: u32 = 0x20;
pub(crate) const EXTRA_ISIZE: u32 = 0x40;
pub(crate) const METADATA_CSUM: u32 = 0x400;
const ORPHAN_PRESENT: u32 = 0x1_0000;
/// 4: directory trees of an old kernel, never used.
const CAN_CHANGE: u32 =
    SPARSE_SUPER | LARGE_FILE | 4 | HUGE_FILE | GDT_CSUM | DIR_NLINK | EXTRA_ISIZE | METADATA_CSUM;

const CLEAN: u16 = 1;
const HAS_ERRORS: u16 = 2;

/// Does a volume contain ext2/3/4? `head` is its first 2 KiB or more.
pub fn is_ext(head: &[u8]) -> bool {
    head.len() >= 2048 && r16(head, SUPER_OFFSET as usize + 0x38) == MAGIC
}

#[derive(Clone)]
pub(crate) struct Super {
    pub raw: Vec<u8>,
    pub bs: u64,
    pub blocks: u64,
    pub inodes: u32,
    pub first_data: u64,
    pub per_group: u64,
    pub inodes_per_group: u32,
    pub inode_size: usize,
    pub desc_size: usize,
    pub groups: u64,
    pub first_ino: u32,
    pub compat: u32,
    pub incompat: u32,
    pub ro_compat: u32,
    /// Start value of the checksums.
    pub seed: u32,
}

impl Super {
    /// A superblock just made, without its checksum.
    pub fn parse_new(mut raw: Vec<u8>, dev_len: u64) -> Result<Self, CofferError> {
        let c = crc32c(!0, &raw[..CHECKSUM]);
        w32(&mut raw, CHECKSUM, c);
        Self::parse(raw, dev_len)
    }

    pub fn parse(raw: Vec<u8>, dev_len: u64) -> Result<Self, CofferError> {
        if r16(&raw, 0x38) != MAGIC {
            return Err(corrupted("no superblock"));
        }
        let old = r32(&raw, 0x4C) == 0;
        let feature = |o| if old { 0 } else { r32(&raw, o) };
        let (compat, incompat, ro_compat) = (feature(0x5C), feature(0x60), feature(0x64));
        if incompat & !CAN_READ != 0 {
            return Err(CofferError::Unsupported(format!(
                "ext4 feature {:#x}",
                incompat & !CAN_READ
            )));
        }
        let wide = incompat & BITS64 != 0;
        let log = r32(&raw, 0x18);
        if log > 6 {
            return Err(corrupted("block size"));
        }
        let bs = 1024u64 << log;
        let blocks = u64::from(r32(&raw, 4))
            | if wide {
                u64::from(r32(&raw, 0x150)) << 32
            } else {
                0
            };
        let first_data = u64::from(r32(&raw, 0x14));
        let per_group = u64::from(r32(&raw, 0x20));
        let inodes_per_group = r32(&raw, 0x28);
        let inode_size = if old {
            128
        } else {
            usize::from(r16(&raw, 0x58))
        };
        let desc_size = if wide {
            usize::from(r16(&raw, 0xFE))
        } else {
            32
        };
        // With clusters of blocks (bigalloc) a bit stands for a cluster.
        let max_group = if ro_compat & 0x200 != 0 {
            u64::from(u32::MAX)
        } else {
            8 * bs
        };
        if first_data != u64::from(bs == 1024)
            || blocks <= first_data
            || blocks.checked_mul(bs).is_none_or(|n| n > dev_len)
            || per_group == 0
            || per_group > max_group
            || inodes_per_group == 0
            || u64::from(inodes_per_group) > 8 * bs
            || !(128..=bs as usize).contains(&inode_size)
            || !inode_size.is_power_of_two()
            || !(32..=1024).contains(&desc_size)
            || !desc_size.is_power_of_two()
        {
            return Err(corrupted("impossible geometry"));
        }
        let groups = (blocks - first_data).div_ceil(per_group);
        let inodes = r32(&raw, 0);
        if u64::from(inodes) > groups * u64::from(inodes_per_group) || inodes < 11 {
            return Err(corrupted("number of inodes"));
        }
        let seed = if incompat & CSUM_SEED != 0 {
            r32(&raw, 0x270)
        } else {
            crc32c(!0, &raw[0x68..0x78])
        };
        let s = Self {
            bs,
            blocks,
            inodes,
            first_data,
            per_group,
            inodes_per_group,
            inode_size,
            desc_size,
            groups,
            first_ino: if old { 11 } else { r32(&raw, 0x54).max(11) },
            compat,
            incompat,
            ro_compat,
            seed,
            raw,
        };
        if s.checksums() && crc32c(!0, &s.raw[..CHECKSUM]) != r32(&s.raw, CHECKSUM) {
            return Err(corrupted("superblock checksum"));
        }
        Ok(s)
    }

    pub fn kind(&self) -> FsKind {
        if self.incompat & !(FILETYPE | RECOVER | META_BG) != 0 || self.ro_compat & !7 != 0 {
            FsKind::Ext4
        } else if self.compat & HAS_JOURNAL != 0 {
            FsKind::Ext3
        } else {
            FsKind::Ext2
        }
    }

    pub fn checksums(&self) -> bool {
        self.ro_compat & METADATA_CSUM != 0
    }
    /// Groups may be marked as never used, and descriptors have a checksum.
    pub fn group_checksums(&self) -> bool {
        self.ro_compat & (METADATA_CSUM | GDT_CSUM) != 0
    }
    pub fn wide(&self) -> bool {
        self.incompat & BITS64 != 0
    }
    pub fn uuid(&self) -> &[u8] {
        &self.raw[0x68..0x78]
    }
    pub fn descs_per_block(&self) -> u64 {
        self.bs / self.desc_size as u64
    }

    /// Changes are waiting in the journal, or files were being deleted.
    pub fn needs_recovery(&self) -> bool {
        self.incompat & RECOVER != 0
            || self.ro_compat & ORPHAN_PRESENT != 0
            || r32(&self.raw, 0xE8) != 0
    }
    pub fn has_errors(&self) -> bool {
        r16(&self.raw, 0x3A) & HAS_ERRORS != 0
    }
    pub fn is_clean(&self) -> bool {
        r16(&self.raw, 0x3A) & CLEAN != 0
    }
    pub fn set_clean(&mut self, clean: bool) {
        let s = r16(&self.raw, 0x3A) & !CLEAN | if clean { CLEAN } else { 0 };
        w16(&mut self.raw, 0x3A, s);
    }
    pub fn can_write(&self) -> bool {
        r32(&self.raw, 0x4C) == 1
            && self.incompat & !CAN_WRITE == 0
            && self.ro_compat & !CAN_CHANGE == 0
            && self.inodes_per_group.is_multiple_of(8)
            && self.per_group.is_multiple_of(8)
            && u64::from(self.inodes) == self.groups * u64::from(self.inodes_per_group)
            && !self.needs_recovery()
            && !self.has_errors()
    }
    pub fn reserved(&self) -> u64 {
        u64::from(r32(&self.raw, 8))
            | if self.wide() {
                u64::from(r32(&self.raw, 0x154)) << 32
            } else {
                0
            }
    }
    pub fn set_free(&mut self, blocks: u64, inodes: u32) {
        w32(&mut self.raw, 0xC, blocks as u32);
        if self.wide() {
            w32(&mut self.raw, 0x158, (blocks >> 32) as u32);
        }
        w32(&mut self.raw, 0x10, inodes);
    }
    pub fn add_ro_feature(&mut self, f: u32) {
        self.ro_compat |= f;
        let v = self.ro_compat;
        w32(&mut self.raw, 0x64, v);
    }
    pub fn seal(&mut self) {
        if self.checksums() {
            let c = crc32c(!0, &self.raw[..CHECKSUM]);
            w32(&mut self.raw, CHECKSUM, c);
        }
    }

    pub fn group_start(&self, g: u64) -> u64 {
        self.first_data + g * self.per_group
    }
    pub fn group_len(&self, g: u64) -> u64 {
        self.per_group.min(self.blocks - self.group_start(g))
    }
    /// Does the group start with a copy of the superblock?
    pub fn has_super(&self, g: u64) -> bool {
        if g == 0 {
            return true;
        }
        if self.compat & SPARSE_SUPER2 != 0 {
            return g == u64::from(r32(&self.raw, 0x24C)) || g == u64::from(r32(&self.raw, 0x250));
        }
        self.ro_compat & SPARSE_SUPER == 0 || g == 1 || [3, 5, 7].iter().any(|b| is_power(g, *b))
    }
    /// Where the `n`-th block of group descriptors is.
    pub fn desc_block(&self, n: u64) -> u64 {
        if self.incompat & META_BG == 0 || n < u64::from(r32(&self.raw, 0x104)) {
            return self.first_data + 1 + n;
        }
        let g = n * self.descs_per_block();
        self.group_start(g) + u64::from(self.has_super(g))
    }
    /// Blocks of descriptors at the start of group `g`, after the superblock.
    pub fn desc_blocks_in(&self, g: u64) -> u64 {
        let per = self.descs_per_block();
        let all = self.groups.div_ceil(per);
        let first_meta = u64::from(r32(&self.raw, 0x104));
        if self.incompat & META_BG != 0 && g / per >= first_meta {
            return u64::from(matches!(g % per, 0 | 1) || g % per == per - 1);
        }
        if !self.has_super(g) {
            return 0;
        }
        let old = if self.incompat & META_BG != 0 {
            all.min(first_meta)
        } else {
            all
        };
        old + u64::from(r16(&self.raw, 0xCE)) // room to grow
    }
}

fn is_power(mut n: u64, base: u64) -> bool {
    while n > 1 && n.is_multiple_of(base) {
        n /= base;
    }
    n == 1
}
