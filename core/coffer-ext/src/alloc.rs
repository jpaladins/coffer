// SPDX-License-Identifier: GPL-3.0-or-later
//! Free space: blocks and inodes, one bitmap of each per group.
use crate::bytes::{corrupted, find_clear, get_bit, set_bits, w16};
use crate::core::*;
use coffer_crypto::CofferError;

impl Core {
    /// Block bitmap of group `g`; made up if it was never written.
    pub fn block_bitmap(&self, g: u64) -> Result<Vec<u8>, CofferError> {
        if self.group_flags(g) & BLOCKS_UNSET == 0 {
            return self.block(self.location(g, BLOCK_BITMAP));
        }
        let sb = &self.sb;
        let mut b = vec![0u8; sb.bs as usize];
        let (start, len) = (sb.group_start(g), sb.group_len(g));
        let head = u64::from(sb.has_super(g)) + sb.desc_blocks_in(g);
        set_bits(&mut b, 0, head.min(len), true);
        set_bits(&mut b, len, 8 * sb.bs - len, true); // not there
        for other in 0..sb.groups {
            for (f, n) in [
                (BLOCK_BITMAP, 1),
                (INODE_BITMAP, 1),
                (INODE_TABLE, self.table_blocks()),
            ] {
                let at = self.location(other, f);
                let (from, to) = (at.max(start), (at + n).min(start + len));
                if from < to {
                    set_bits(&mut b, from - start, to - from, true);
                }
            }
        }
        Ok(b)
    }

    fn inode_bitmap(&self, g: u64) -> Result<Vec<u8>, CofferError> {
        if self.group_flags(g) & INODES_UNSET == 0 {
            return self.block(self.location(g, INODE_BITMAP));
        }
        let mut b = vec![0u8; self.sb.bs as usize];
        let per = u64::from(self.sb.inodes_per_group);
        set_bits(&mut b, per, 8 * self.sb.bs - per, true);
        Ok(b)
    }

    fn put_block_bitmap(&mut self, g: u64, b: &[u8]) -> Result<(), CofferError> {
        self.put(self.location(g, BLOCK_BITMAP), 0, b)?;
        self.clear_flag(g, BLOCKS_UNSET)
    }

    fn clear_flag(&mut self, g: u64, flag: u16) -> Result<(), CofferError> {
        if self.group_flags(g) & flag != 0 {
            let f = self.group_flags(g) & !flag;
            w16(self.desc_mut(g)?, GROUP_FLAGS, f);
        }
        Ok(())
    }

    /// Takes `want` blocks, as few pieces as possible, near `near`.
    pub fn alloc(&mut self, want: u64, near: u64) -> Result<Vec<(u64, u64)>, CofferError> {
        if want > self.free_blocks().saturating_sub(self.sb.reserved()) {
            return Err(CofferError::NoSpace);
        }
        let (groups, per, first) = (self.sb.groups, self.sb.per_group, self.sb.first_data);
        let near = near.clamp(first, self.sb.blocks - 1) - first;
        let (home, skip) = (near / per, near % per);
        let mut out: Vec<(u64, u64)> = Vec::new();
        let mut left = want;
        // Longer runs first; at the end any free block is good.
        for min in [2048, 256, 16, 1] {
            // The group of `near` is seen twice: from there on, then whole.
            for i in 0..=groups {
                if left == 0 {
                    return Ok(out);
                }
                let g = (home + i) % groups;
                if self.count(g, FREE_BLOCKS) == 0 {
                    continue;
                }
                let mut from = if i == 0 { skip } else { 0 };
                let mut b = self.block_bitmap(g)?;
                let mut got = 0;
                // Right after the last piece of the file even short runs help.
                let next_to = i == 0 && !get_bit(&b, skip);
                let mut need = if next_to { 1 } else { min.min(left) };
                while left > got {
                    let limit = self.sb.group_len(g);
                    let Some((at, n)) = find_clear(&b, from, limit, need, left - got) else {
                        break;
                    };
                    set_bits(&mut b, at, n, true);
                    got += n;
                    from = at + n;
                    need = min.min(left - got).max(1);
                    let at = first + g * per + at;
                    match out.last_mut() {
                        Some(l) if l.0 + l.1 == at => l.1 += n,
                        _ => out.push((at, n)),
                    }
                }
                if got > 0 {
                    let free = self.count(g, FREE_BLOCKS);
                    let free = free
                        .checked_sub(got)
                        .ok_or_else(|| corrupted("count of free blocks"))?;
                    self.put_block_bitmap(g, &b)?;
                    self.set_count(g, FREE_BLOCKS, free)?;
                    left -= got;
                }
            }
        }
        if left > 0 {
            return Err(corrupted("less free space than the counts say"));
        }
        Ok(out)
    }

    pub fn alloc_one(&mut self, near: u64) -> Result<u64, CofferError> {
        let got = self.alloc(1, near)?;
        got.first().map(|r| r.0).ok_or(CofferError::NoSpace)
    }

    /// The blocks become free when the transaction is on the device.
    pub fn free(&mut self, at: u64, len: u64) -> Result<(), CofferError> {
        self.check_block(at, len)?;
        let blocks = self.sb.blocks;
        let w = self.writer()?;
        match w.freed.last_mut() {
            Some(l) if l.0 + l.1 == at => l.1 += len,
            _ => w.freed.push((at, len)),
        }
        // More than all there is: the volume refers to blocks twice.
        if w.freed.len() % 1024 == 0 && w.freed.iter().map(|r| r.1).sum::<u64>() > blocks {
            return Err(corrupted("blocks used twice"));
        }
        Ok(())
    }

    pub fn release_blocks(&mut self, mut at: u64, mut len: u64) -> Result<(), CofferError> {
        while len > 0 {
            let rel = at - self.sb.first_data;
            let (g, bit) = (rel / self.sb.per_group, rel % self.sb.per_group);
            let n = len.min(self.sb.per_group - bit);
            let mut b = self.block_bitmap(g)?;
            let set = (bit..bit + n).filter(|i| get_bit(&b, *i)).count() as u64;
            set_bits(&mut b, bit, n, false);
            self.put_block_bitmap(g, &b)?;
            self.set_count(g, FREE_BLOCKS, self.count(g, FREE_BLOCKS) + set)?;
            at += n;
            len -= n;
        }
        Ok(())
    }

    /// Takes a free inode, near those of the directory `parent`.
    pub fn alloc_inode(&mut self, parent: u32, dir: bool) -> Result<u32, CofferError> {
        let per = self.sb.inodes_per_group;
        let home = u64::from((parent.max(1) - 1) / per);
        for i in 0..self.sb.groups {
            let g = (home + i) % self.sb.groups;
            let free = self.count(g, FREE_INODES);
            if free == 0 {
                continue;
            }
            let mut b = self.inode_bitmap(g)?;
            let from = if g == 0 {
                u64::from(self.sb.first_ino - 1)
            } else {
                0
            };
            let Some((at, _)) = find_clear(&b, from, u64::from(per), 1, 1) else {
                continue;
            };
            set_bits(&mut b, at, 1, true);
            self.put(self.location(g, INODE_BITMAP), 0, &b)?;
            self.clear_flag(g, INODES_UNSET)?;
            if self.group_flags(g) & BLOCKS_UNSET != 0 {
                let blocks = self.block_bitmap(g)?;
                self.put_block_bitmap(g, &blocks)?;
            }
            self.set_count(g, FREE_INODES, free - 1)?;
            if dir {
                self.set_count(g, DIRECTORIES, self.count(g, DIRECTORIES) + 1)?;
            }
            if self.sb.group_checksums() {
                // How many, at the end of the table, were never used.
                let unused = u64::from(per) - at - 1;
                if unused < self.count(g, UNUSED_INODES) {
                    self.set_count(g, UNUSED_INODES, unused)?;
                }
            }
            return Ok(g as u32 * per + at as u32 + 1);
        }
        Err(CofferError::NoSpace)
    }

    pub fn release_inode(&mut self, num: u32, dir: bool) -> Result<(), CofferError> {
        let per = self.sb.inodes_per_group;
        let (g, bit) = (u64::from((num - 1) / per), u64::from((num - 1) % per));
        let mut b = self.inode_bitmap(g)?;
        if !get_bit(&b, bit) {
            return Ok(());
        }
        set_bits(&mut b, bit, 1, false);
        self.put(self.location(g, INODE_BITMAP), 0, &b)?;
        self.set_count(g, FREE_INODES, self.count(g, FREE_INODES) + 1)?;
        if dir {
            self.set_count(g, DIRECTORIES, self.count(g, DIRECTORIES).saturating_sub(1))?;
        }
        Ok(())
    }
}
