// SPDX-License-Identifier: GPL-3.0-or-later
//! Where the contents of a file are: extents (ext4) or numbers of blocks,
//! direct and through one, two or three levels of other blocks (ext2/3).
use crate::bytes::{corrupted, crc32c, put, r16, r32, w16, w32};
use crate::core::Core;
use crate::inode::{Inode, EXTENTS, MAP};
use coffer_crypto::CofferError;

const MAGIC: u16 = 0xF30A;
const ENTRY: usize = 12;
const IN_INODE: usize = 4;
const MAX_DEPTH: u16 = 5;
/// Longest extent; longer values mean "allocated but never written".
const MAX_LEN: u64 = 0x8000;
const DIRECT: u64 = 12;
/// Blocks of a file are numbered with 32 bits.
const MAX_BLOCKS: u64 = u32::MAX as u64;

/// Consecutive blocks of a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Run {
    pub at: u64,
    pub len: u64,
    /// `None`: a hole.
    pub disk: Option<u64>,
    /// Allocated, but it reads as zeros.
    pub unwritten: bool,
}

fn push(out: &mut Vec<Run>, r: Run) {
    if let Some(l) = out.last_mut() {
        let next = match (l.disk, r.disk) {
            (None, None) => true,
            (Some(a), Some(b)) => a + l.len == b && l.unwritten == r.unwritten,
            _ => false,
        };
        if next && l.at + l.len == r.at {
            l.len += r.len;
            return;
        }
    }
    out.push(r);
}

/// A node of the tree: number of entries and depth.
fn header(b: &[u8]) -> Result<(usize, u16), CofferError> {
    let (n, max, depth) = (usize::from(r16(b, 2)), usize::from(r16(b, 4)), r16(b, 6));
    if r16(b, 0) != MAGIC || n > max || (max + 1) * ENTRY > b.len() || depth > MAX_DEPTH {
        return Err(corrupted("extent tree"));
    }
    Ok((n, depth))
}

fn new_node(len: usize, depth: u16) -> Vec<u8> {
    let mut b = vec![0u8; len];
    w16(&mut b, 0, MAGIC);
    w16(&mut b, 4, (len / ENTRY - 1) as u16);
    w16(&mut b, 6, depth);
    b
}

pub(crate) fn empty_map(extents: bool) -> Vec<u8> {
    if extents {
        new_node(MAP.len(), 0)
    } else {
        vec![0; MAP.len()]
    }
}

impl Core {
    fn per_block(&self) -> u64 {
        self.sb.bs / 4
    }

    pub fn max_size(&self, ino: &Inode) -> u64 {
        let n = self.per_block();
        let blocks = if ino.has(EXTENTS) {
            MAX_BLOCKS
        } else {
            (DIRECT + n + n * n + n * n * n).min(MAX_BLOCKS)
        };
        // Without this feature the space is counted in 32 bits of sectors.
        let counted = if self.sb.ro_compat & crate::superblock::HUGE_FILE != 0 {
            u64::MAX
        } else {
            (u64::from(u32::MAX) - (1 << 24)) * 512
        };
        (blocks * self.sb.bs).min(counted)
    }

    /// The `len` blocks from `at` on, all of them, holes included.
    pub fn runs(&self, ino: &Inode, at: u64, len: u64) -> Result<Vec<Run>, CofferError> {
        let end = at + len;
        let mut found = Vec::new();
        if ino.has(EXTENTS) {
            self.extents(ino, ino.map(), None, (0, u64::MAX), (at, end), &mut found)?;
        } else {
            self.block_map(ino, (at, end), &mut found)?;
        }
        let mut out = Vec::new();
        let mut pos = at;
        for r in found {
            let (from, to) = (r.at.max(at), (r.at + r.len).min(end));
            if from >= to {
                continue;
            }
            let hole = |at, to| Run {
                at,
                len: to - at,
                disk: None,
                unwritten: false,
            };
            if pos < from {
                push(&mut out, hole(pos, from));
            }
            push(
                &mut out,
                Run {
                    at: from,
                    len: to - from,
                    disk: r.disk.map(|d| d + (from - r.at)),
                    unwritten: r.unwritten,
                },
            );
            pos = to;
        }
        if pos < end {
            push(
                &mut out,
                Run {
                    at: pos,
                    len: end - pos,
                    disk: None,
                    unwritten: false,
                },
            );
        }
        Ok(out)
    }

    // ------------------------------------------------------------- extents

    fn tree_block(&self, ino: &Inode, n: u64) -> Result<Vec<u8>, CofferError> {
        self.check_block(n, 1)?;
        let b = self.block(n)?;
        header(&b)?;
        let tail = (usize::from(r16(&b, 4)) + 1) * ENTRY;
        if self.sb.checksums() && crc32c(self.file_seed(ino), &b[..tail]) != r32(&b, tail) {
            return Err(corrupted("checksum of an extent block"));
        }
        Ok(b)
    }

    /// Extents of the node `b` that touch `want`. Every entry must lie in
    /// `bounds`, so a damaged tree cannot make this run for long.
    fn extents(
        &self,
        ino: &Inode,
        b: &[u8],
        depth: Option<u16>,
        bounds: (u64, u64),
        want: (u64, u64),
        out: &mut Vec<Run>,
    ) -> Result<(), CofferError> {
        let (n, d) = header(b)?;
        if depth.is_some_and(|x| x != d) {
            return Err(corrupted("extent tree"));
        }
        let mut min = bounds.0;
        for i in 0..n {
            let e = &b[(i + 1) * ENTRY..][..ENTRY];
            let at = u64::from(r32(e, 0));
            if at < min || at >= bounds.1 {
                return Err(corrupted("order of the extents"));
            }
            if d == 0 {
                let raw = u64::from(r16(e, 4));
                let unwritten = raw > MAX_LEN;
                let len = if unwritten { raw - MAX_LEN } else { raw };
                let disk = u64::from(r32(e, 8)) | u64::from(r16(e, 6)) << 32;
                min = at + len;
                if len == 0 || min > bounds.1 {
                    return Err(corrupted("length of an extent"));
                }
                self.check_block(disk, len)?;
                if at < want.1 && min > want.0 {
                    out.push(Run {
                        at,
                        len,
                        disk: Some(disk),
                        unwritten,
                    });
                }
            } else {
                min = at + 1;
                let next = if i + 1 < n {
                    u64::from(r32(b, (i + 2) * ENTRY))
                } else {
                    bounds.1
                };
                if next <= at {
                    return Err(corrupted("order of the extents"));
                }
                if at < want.1 && next > want.0 {
                    let child = u64::from(r32(e, 4)) | u64::from(r16(e, 8)) << 32;
                    let c = self.tree_block(ino, child)?;
                    self.extents(ino, &c, Some(d - 1), (at, next), want, out)?;
                }
            }
        }
        Ok(())
    }

    /// Blocks of the extent tree itself.
    fn tree_blocks(&self, ino: &Inode, b: &[u8], out: &mut Vec<u64>) -> Result<(), CofferError> {
        let (n, d) = header(b)?;
        for i in 0..if d == 0 { 0 } else { n } {
            let e = &b[(i + 1) * ENTRY..][..ENTRY];
            let child = u64::from(r32(e, 4)) | u64::from(r16(e, 8)) << 32;
            self.check_block(child, 1)?;
            if out.len() as u64 > self.sb.blocks {
                return Err(corrupted("extent tree"));
            }
            out.push(child);
            if d > 1 {
                let c = self.tree_block(ino, child)?;
                if header(&c)?.1 != d - 1 {
                    return Err(corrupted("extent tree"));
                }
                self.tree_blocks(ino, &c, out)?;
            }
        }
        Ok(())
    }

    /// Rewrites the whole tree, in the blocks it already has if they are enough.
    fn store_extents(&mut self, ino: &mut Inode, list: &[Run]) -> Result<(), CofferError> {
        let mut old = Vec::new();
        self.tree_blocks(ino, ino.map(), &mut old)?;
        let before = old.len() as i64;
        old.reverse();
        let mut entries: Vec<(u32, [u8; ENTRY])> = Vec::with_capacity(list.len());
        for r in list {
            let disk = r.disk.ok_or_else(|| corrupted("extent without blocks"))?;
            let max = MAX_LEN - u64::from(r.unwritten);
            let mut done = 0;
            while done < r.len {
                let n = (r.len - done).min(max);
                let mut e = [0u8; ENTRY];
                let len = n + if r.unwritten { MAX_LEN } else { 0 };
                w32(&mut e, 0, (r.at + done) as u32);
                w16(&mut e, 4, len as u16);
                w16(&mut e, 6, ((disk + done) >> 32) as u16);
                w32(&mut e, 8, (disk + done) as u32);
                entries.push(((r.at + done) as u32, e));
                done += n;
            }
        }
        let near = list.first().and_then(|r| r.disk).unwrap_or(0);
        let (mut depth, mut used) = (0, 0i64);
        let bs = self.sb.bs as usize;
        while entries.len() > IN_INODE {
            let mut parents = Vec::new();
            for part in entries.chunks(bs / ENTRY - 1) {
                let n = match old.pop() {
                    Some(n) => n,
                    None => self.alloc_one(near)?,
                };
                used += 1;
                let mut b = new_node(bs, depth);
                Self::fill(&mut b, part);
                let tail = (bs / ENTRY) * ENTRY;
                if self.sb.checksums() {
                    let c = crc32c(self.file_seed(ino), &b[..tail]);
                    w32(&mut b, tail, c);
                }
                self.put(n, 0, &b)?;
                let first = part.first().map_or(0, |p| p.0);
                let mut e = [0u8; ENTRY];
                w32(&mut e, 0, first);
                w32(&mut e, 4, n as u32);
                w16(&mut e, 8, (n >> 32) as u16);
                parents.push((first, e));
            }
            entries = parents;
            depth += 1;
        }
        for n in old {
            self.free(n, 1)?;
        }
        let mut root = new_node(MAP.len(), depth);
        Self::fill(&mut root, &entries);
        put(&mut ino.raw, MAP.start, &root);
        self.count_blocks(ino, used - before)
    }

    fn fill(node: &mut [u8], entries: &[(u32, [u8; ENTRY])]) {
        w16(node, 2, entries.len() as u16);
        for (i, (_, e)) in entries.iter().enumerate() {
            put(node, (i + 1) * ENTRY, e);
        }
    }

    fn all_extents(&self, ino: &Inode) -> Result<Vec<Run>, CofferError> {
        let mut v = Vec::new();
        let all = (0, u64::MAX);
        self.extents(ino, ino.map(), None, all, all, &mut v)?;
        Ok(v)
    }

    // ------------------------------------------------------ block numbers

    /// First block, number of levels, and place in the inode, of each tree.
    fn trees(&self) -> [(u64, u32, usize); 3] {
        let n = self.per_block();
        [
            (DIRECT, 1, 12),
            (DIRECT + n, 2, 13),
            (DIRECT + n + n * n, 3, 14),
        ]
    }

    fn block_map(
        &self,
        ino: &Inode,
        want: (u64, u64),
        out: &mut Vec<Run>,
    ) -> Result<(), CofferError> {
        for i in want.0..want.1.min(DIRECT) {
            self.found(i, r32(ino.map(), i as usize * 4), out)?;
        }
        for (first, levels, slot) in self.trees() {
            let end = first + self.per_block().pow(levels);
            if want.0 < end && want.1 > first {
                let root = r32(ino.map(), slot * 4);
                self.block_tree(root, levels, first, want, out)?;
            }
        }
        Ok(())
    }

    fn found(&self, at: u64, disk: u32, out: &mut Vec<Run>) -> Result<(), CofferError> {
        if disk != 0 {
            self.check_block(u64::from(disk), 1)?;
            push(
                out,
                Run {
                    at,
                    len: 1,
                    disk: Some(u64::from(disk)),
                    unwritten: false,
                },
            );
        }
        Ok(())
    }

    fn block_tree(
        &self,
        node: u32,
        levels: u32,
        first: u64,
        want: (u64, u64),
        out: &mut Vec<Run>,
    ) -> Result<(), CofferError> {
        if node == 0 {
            return Ok(());
        }
        self.check_block(u64::from(node), 1)?;
        let n = self.per_block();
        let span = n.pow(levels - 1);
        let from = want.0.saturating_sub(first) / span;
        let to = (want.1 - first).div_ceil(span).min(n);
        let len = (to - from) as usize * 4;
        let b = self.get(u64::from(node), from as usize * 4, len)?;
        for i in from..to {
            let p = r32(&b, (i - from) as usize * 4);
            let at = first + i * span;
            if levels == 1 {
                self.found(at, p, out)?;
            } else {
                self.block_tree(p, levels - 1, at, want, out)?;
            }
        }
        Ok(())
    }

    fn set_block(&mut self, ino: &mut Inode, at: u64, disk: u64) -> Result<(), CofferError> {
        let disk = u32::try_from(disk).map_err(|_| corrupted("block number"))?;
        if at < DIRECT {
            w32(&mut ino.raw, MAP.start + at as usize * 4, disk);
            return Ok(());
        }
        let n = self.per_block();
        let (first, mut levels, slot) = self
            .trees()
            .into_iter()
            .find(|(first, levels, _)| at < first + n.pow(*levels))
            .ok_or_else(|| corrupted("block of a file"))?;
        let mut rel = at - first;
        let mut node = r32(ino.map(), slot * 4);
        if node == 0 {
            node = self.new_table(ino, disk)?;
            w32(&mut ino.raw, MAP.start + slot * 4, node);
        }
        loop {
            self.check_block(u64::from(node), 1)?;
            levels -= 1;
            let span = n.pow(levels);
            let skip = (rel / span) as usize * 4;
            rel %= span;
            if levels == 0 {
                return self.put(u64::from(node), skip, &disk.to_le_bytes());
            }
            let mut next = r32(&self.get(u64::from(node), skip, 4)?, 0);
            if next == 0 {
                next = self.new_table(ino, disk)?;
                self.put(u64::from(node), skip, &next.to_le_bytes())?;
            }
            node = next;
        }
    }

    fn new_table(&mut self, ino: &mut Inode, near: u32) -> Result<u32, CofferError> {
        let n = self.alloc_one(u64::from(near))?;
        self.put(n, 0, &vec![0; self.sb.bs as usize])?;
        self.count_blocks(ino, 1)?;
        u32::try_from(n).map_err(|_| corrupted("block number"))
    }

    /// Frees the blocks from `keep` on (counted from the start of this
    /// tree); returns how many, and whether nothing is left of it.
    fn cut_tree(&mut self, node: u32, levels: u32, keep: u64) -> Result<(u64, bool), CofferError> {
        self.check_block(u64::from(node), 1)?;
        let span = self.per_block().pow(levels - 1);
        let b = self.block(u64::from(node))?;
        let mut freed = 0;
        for i in keep / span..self.per_block() {
            let p = r32(&b, i as usize * 4);
            if p == 0 {
                continue;
            }
            let gone = if levels == 1 {
                self.free(u64::from(p), 1)?;
                freed += 1;
                true
            } else {
                let (n, gone) = self.cut_tree(p, levels - 1, keep.saturating_sub(i * span))?;
                freed += n;
                gone
            };
            if gone && keep > 0 {
                self.put(u64::from(node), i as usize * 4, &[0; 4])?;
            }
        }
        if keep == 0 {
            self.free(u64::from(node), 1)?;
            freed += 1;
        }
        Ok((freed, keep == 0))
    }

    // ------------------------------------------------------------- changes

    /// Updates the space the inode says it uses.
    fn count_blocks(&self, ino: &mut Inode, change: i64) -> Result<(), CofferError> {
        let unit = if ino.big_units() {
            1
        } else {
            self.sb.bs as i64 / 512
        };
        let n = ino.units().checked_add_signed(change * unit);
        ino.set_units(n.ok_or_else(|| corrupted("space used by a file"))?);
        Ok(())
    }

    /// Gives blocks, already written, to parts of the file that were holes
    /// or unwritten. `added`: how many of them were not of this file.
    pub fn assign(&mut self, ino: &mut Inode, new: &[Run], added: u64) -> Result<(), CofferError> {
        if new.is_empty() {
            return Ok(());
        }
        self.count_blocks(ino, added as i64)?;
        if !ino.has(EXTENTS) {
            for r in new {
                let disk = r.disk.ok_or_else(|| corrupted("no block"))?;
                for i in 0..r.len {
                    self.set_block(ino, r.at + i, disk + i)?;
                }
            }
            return Ok(());
        }
        let mut list = self.all_extents(ino)?;
        for n in new {
            // What was there (never written) stays on both sides.
            let (from, to) = (n.at, n.at + n.len);
            let first = list.partition_point(|e| e.at + e.len <= from);
            let last = list.partition_point(|e| e.at < to);
            let mut parts = Vec::with_capacity(3);
            if let Some(e) = list.get(first).filter(|e| first < last && e.at < from) {
                parts.push(Run {
                    len: from - e.at,
                    ..*e
                });
            }
            parts.push(*n);
            if let Some(e) = list[..last]
                .last()
                .filter(|e| first < last && e.at + e.len > to)
            {
                parts.push(Run {
                    at: to,
                    len: e.at + e.len - to,
                    disk: e.disk.map(|d| d + (to - e.at)),
                    ..*e
                });
            }
            list.splice(first..last.max(first), parts);
        }
        let mut merged = Vec::with_capacity(list.len());
        for r in list {
            push(&mut merged, r);
        }
        self.store_extents(ino, &merged)
    }

    /// Frees everything from block `keep` of the file on.
    pub fn cut(&mut self, ino: &mut Inode, keep: u64) -> Result<(), CofferError> {
        if ino.has(EXTENTS) {
            let list = self.all_extents(ino)?;
            if list.last().is_none_or(|e| e.at + e.len <= keep) {
                return Ok(());
            }
            let mut left = Vec::new();
            let mut freed = 0;
            for e in list {
                let n = keep.saturating_sub(e.at).min(e.len);
                if n > 0 {
                    left.push(Run { len: n, ..e });
                }
                if let Some(d) = e.disk.filter(|_| n < e.len) {
                    self.free(d + n, e.len - n)?;
                    freed += e.len - n;
                }
            }
            self.store_extents(ino, &left)?;
            return self.count_blocks(ino, -(freed as i64));
        }
        let mut freed = 0;
        for i in keep.min(DIRECT)..DIRECT {
            let p = r32(ino.map(), i as usize * 4);
            if p != 0 {
                self.free(u64::from(p), 1)?;
                w32(&mut ino.raw, MAP.start + i as usize * 4, 0);
                freed += 1;
            }
        }
        for (first, levels, slot) in self.trees() {
            let root = r32(ino.map(), slot * 4);
            let keep = keep.saturating_sub(first);
            if root != 0 && keep < self.per_block().pow(levels) {
                let (n, gone) = self.cut_tree(root, levels, keep)?;
                freed += n;
                if gone {
                    w32(&mut ino.raw, MAP.start + slot * 4, 0);
                }
            }
        }
        self.count_blocks(ino, -(freed as i64))
    }
}

#[cfg(test)]
impl Core {
    /// Every block a file uses, those with the map included.
    pub fn owned(&self, ino: &Inode) -> Result<Vec<(u64, u64)>, CofferError> {
        let list = if ino.has(EXTENTS) {
            self.all_extents(ino)?
        } else {
            let mut v = Vec::new();
            self.block_map(ino, (0, MAX_BLOCKS), &mut v)?;
            v
        };
        let mut out: Vec<(u64, u64)> = list
            .iter()
            .filter_map(|r| r.disk.map(|d| (d, r.len)))
            .collect();
        let mut tree = Vec::new();
        if ino.has(EXTENTS) {
            self.tree_blocks(ino, ino.map(), &mut tree)?;
        } else {
            for (_, levels, slot) in self.trees() {
                self.tables(r32(ino.map(), slot * 4), levels, &mut tree)?;
            }
        }
        out.extend(tree.into_iter().map(|b| (b, 1)));
        Ok(out)
    }

    fn tables(&self, node: u32, levels: u32, out: &mut Vec<u64>) -> Result<(), CofferError> {
        if node == 0 || levels == 0 {
            return Ok(());
        }
        out.push(u64::from(node));
        let b = self.block(u64::from(node))?;
        for i in 0..self.per_block() as usize {
            self.tables(r32(&b, i * 4), levels - 1, out)?;
        }
        Ok(())
    }
}
