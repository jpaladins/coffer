// SPDX-License-Identifier: GPL-3.0-or-later
//! One file or directory, as stored in the inode tables.
use crate::bytes::{now, r16, r32, w16, w32};
use std::ops::Range;

pub(crate) const ROOT: u32 = 2;
pub(crate) const JOURNAL: u32 = 8;

// File types, in the mode.
const TYPE: u16 = 0xF000;
pub(crate) const REGULAR: u16 = 0x8000;
pub(crate) const DIRECTORY: u16 = 0x4000;
const LINK: u16 = 0xA000;

// Flags.
const IMMUTABLE: u32 = 0x10;
const APPEND_ONLY: u32 = 0x20;
pub(crate) const ENCRYPTED: u32 = 0x800;
pub(crate) const INDEXED: u32 = 0x1000;
const BIG_UNITS: u32 = 0x4_0000;
pub(crate) const EXTENTS: u32 = 0x8_0000;
const VERITY: u32 = 0x10_0000;
pub(crate) const INLINE: u32 = 0x1000_0000;
/// Not to be changed, by decision of who set the flag.
pub(crate) const LOCKED: u32 = IMMUTABLE | APPEND_ONLY | ENCRYPTED | VERITY;

const MODE: usize = 0;
const SIZE: usize = 4;
const CTIME: usize = 0xC;
const MTIME: usize = 0x10;
pub(crate) const LINKS: usize = 0x1A;
const BLOCKS: usize = 0x1C;
const FLAGS: usize = 0x20;
/// Where the contents are: extents, or numbers of blocks.
pub(crate) const MAP: Range<usize> = 0x28..0x64;
const GENERATION: usize = 0x64;
const ACL: usize = 0x68;
const SIZE_HIGH: usize = 0x6C;
const EXTRA_SIZE: usize = 0x80;
const CTIME_EXTRA: usize = 0x84;
const MTIME_EXTRA: usize = 0x88;
const ATIME_EXTRA: usize = 0x8C;
const CRTIME: usize = 0x90;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Inode {
    pub num: u32,
    pub raw: Vec<u8>,
}

impl Inode {
    /// `like`: the directory it is created in. Owner and permissions follow
    /// it, so whoever can use the directory can use what Coffer adds to it.
    pub fn new(num: u32, len: usize, mode: u16, like: Option<&Inode>, extra: u16) -> Self {
        let mut i = Self {
            num,
            raw: vec![0; len],
        };
        w16(&mut i.raw, MODE, mode);
        if let Some(d) = like {
            for o in [2, 0x18, 0x78, 0x7A] {
                w16(&mut i.raw, o, r16(&d.raw, o)); // owner and group
            }
        }
        let t = now();
        w32(
            &mut i.raw,
            GENERATION,
            (t as u32).rotate_left(16) ^ num.wrapping_mul(0x9E37_79B1),
        );
        if len > 128 {
            w16(&mut i.raw, EXTRA_SIZE, extra);
            i.set_time(CRTIME, CRTIME + 4, t);
        }
        i.set_time(8, ATIME_EXTRA, t);
        i.touch(true);
        i
    }

    pub fn mode(&self) -> u16 {
        r16(&self.raw, MODE)
    }
    pub fn is_dir(&self) -> bool {
        self.mode() & TYPE == DIRECTORY
    }
    pub fn is_file(&self) -> bool {
        self.mode() & TYPE == REGULAR
    }
    pub fn is_link(&self) -> bool {
        self.mode() & TYPE == LINK
    }
    pub fn flags(&self) -> u32 {
        r32(&self.raw, FLAGS)
    }
    pub fn has(&self, flag: u32) -> bool {
        self.flags() & flag != 0
    }
    pub fn set_flags(&mut self, f: u32) {
        w32(&mut self.raw, FLAGS, f);
    }
    pub fn links(&self) -> u16 {
        r16(&self.raw, LINKS)
    }
    pub fn generation(&self) -> u32 {
        r32(&self.raw, GENERATION)
    }
    pub fn size(&self) -> u64 {
        u64::from(r32(&self.raw, SIZE)) | u64::from(r32(&self.raw, SIZE_HIGH)) << 32
    }
    pub fn set_size(&mut self, n: u64) {
        w32(&mut self.raw, SIZE, n as u32);
        w32(&mut self.raw, SIZE_HIGH, (n >> 32) as u32);
    }
    pub fn map(&self) -> &[u8] {
        &self.raw[MAP]
    }

    /// Does `i_blocks` count blocks instead of sectors?
    pub fn big_units(&self) -> bool {
        self.has(BIG_UNITS)
    }
    pub fn units(&self) -> u64 {
        u64::from(r32(&self.raw, BLOCKS)) | u64::from(r16(&self.raw, 0x74)) << 32
    }
    pub fn set_units(&mut self, n: u64) {
        w32(&mut self.raw, BLOCKS, n as u32);
        w16(&mut self.raw, 0x74, (n >> 32) as u16);
    }

    /// Block with extended attributes, 0 if there is none.
    pub fn acl(&self) -> u64 {
        u64::from(r32(&self.raw, ACL)) | u64::from(r16(&self.raw, 0x76)) << 32
    }

    /// Are there blocks behind the map? Short links keep their target in
    /// it, and devices their numbers.
    pub fn has_blocks(&self) -> bool {
        !self.has(INLINE)
            && (self.is_file()
                || self.is_dir()
                || self.is_link() && (self.has(EXTENTS) || self.size() >= MAP.len() as u64))
    }

    /// Does the part of the inode beyond the first 128 bytes reach `end`?
    pub fn reaches(&self, end: usize) -> bool {
        self.raw.len() > 128 && 128 + usize::from(r16(&self.raw, EXTRA_SIZE)) >= end
    }

    pub fn modified(&self) -> i64 {
        let low = i64::from(r32(&self.raw, MTIME) as i32);
        if self.reaches(MTIME_EXTRA + 4) {
            low + (i64::from(r32(&self.raw, MTIME_EXTRA) & 3) << 32)
        } else {
            low
        }
    }

    fn set_time(&mut self, at: usize, extra: usize, t: i64) {
        w32(&mut self.raw, at, t as u32);
        if self.reaches(extra + 4) {
            let epoch = (t - i64::from(t as i32)) >> 32;
            w32(&mut self.raw, extra, epoch as u32 & 3);
        }
    }

    /// Updates the times: `contents` if more than names or links changed.
    pub fn touch(&mut self, contents: bool) {
        let t = now();
        self.set_time(CTIME, CTIME_EXTRA, t);
        if contents {
            self.set_time(MTIME, MTIME_EXTRA, t);
        }
    }

    /// Value of the attribute `system.data`: contents that go on after the
    /// map, in files stored inside their inode.
    pub fn inline_rest(&self) -> &[u8] {
        let start = 128 + usize::from(r16(&self.raw, EXTRA_SIZE));
        let empty = &[][..];
        if self.raw.len() <= 128 || r32(&self.raw, start) != 0xEA02_0000 {
            return empty;
        }
        let first = start + 4;
        let mut at = first;
        while at + 16 <= self.raw.len() && r32(&self.raw, at) != 0 {
            let name_len = usize::from(self.raw[at]);
            let name = self.raw.get(at + 16..at + 16 + name_len);
            if self.raw[at + 1] == 7 && name == Some(b"data") {
                let v = first + usize::from(r16(&self.raw, at + 2));
                let n = r32(&self.raw, at + 8) as usize;
                return self.raw.get(v..v.saturating_add(n)).unwrap_or(empty);
            }
            at += 16 + name_len.next_multiple_of(4);
        }
        empty
    }
}
