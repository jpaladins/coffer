// SPDX-License-Identifier: GPL-3.0-or-later
//! Tests only: checks that everything in a volume agrees, like e2fsck.
#![allow(clippy::unwrap_used)]
use crate::bytes::{crc32c, get_bit, r16, r32};
use crate::core::*;
use crate::inode::{Inode, EXTENTS, INLINE, JOURNAL, ROOT};
use coffer_volume::BlockDevice;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

fn reserved(sb: &crate::superblock::Super, b: u64) -> bool {
    let g = (b - sb.first_data) / sb.per_group;
    b - sb.group_start(g) < u64::from(sb.has_super(g)) + sb.desc_blocks_in(g)
}

/// Problems found; empty when the volume is consistent.
pub(crate) fn check(dev: Arc<dyn BlockDevice>) -> Vec<String> {
    let c = match Core::open(dev, false) {
        Ok(c) => c,
        Err(e) => return vec![format!("does not open: {e}")],
    };
    let mut bad = Vec::new();
    if c.was_dirty {
        bad.push("not clean".into());
    }
    let sb = &c.sb;
    if sb.ro_compat & 0x200 != 0 {
        return bad; // counted in clusters of blocks: only ever read
    }
    let mut used: HashMap<u64, u64> = HashMap::new();
    let mut take = |at: u64, len: u64, who: u64, bad: &mut Vec<String>| {
        for b in at..at + len {
            if let Some(o) = used.insert(b, who) {
                bad.push(format!("block {b} used by {o} and {who}"));
            }
        }
    };
    if sb.first_data == 1 {
        take(0, 1, 0, &mut bad);
    }
    for g in 0..sb.groups {
        let head = u64::from(sb.has_super(g)) + sb.desc_blocks_in(g);
        take(sb.group_start(g), head, 0, &mut bad);
        take(c.location(g, BLOCK_BITMAP), 1, 0, &mut bad);
        take(c.location(g, INODE_BITMAP), 1, 0, &mut bad);
        take(c.location(g, INODE_TABLE), c.table_blocks(), 0, &mut bad);
    }

    // Every inode in use, found from the bitmaps.
    let per = u64::from(sb.inodes_per_group);
    let mut files: BTreeMap<u32, Inode> = BTreeMap::new();
    for g in 0..sb.groups {
        let unset = c.group_flags(g) & INODES_UNSET != 0;
        let b = c.block(c.location(g, INODE_BITMAP)).unwrap();
        let (mut n, mut dirs, mut highest) = (0, 0, 0);
        for i in 0..per {
            if unset || !get_bit(&b, i) {
                continue;
            }
            n += 1;
            highest = i + 1;
            let num = (g * per + i) as u32 + 1;
            match c.load(num) {
                Ok(ino) => {
                    dirs += u64::from(ino.is_dir());
                    files.insert(num, ino);
                }
                Err(_) if num < sb.first_ino => {}
                Err(e) => bad.push(format!("inode {num}: {e}")),
            }
        }
        if !unset {
            for i in per..8 * sb.bs {
                if !get_bit(&b, i) {
                    bad.push(format!("group {g}: end of the inode bitmap"));
                    break;
                }
            }
            if sb.checksums() {
                let s = crc32c(sb.seed, &b[..(per / 8) as usize]);
                if s as u16 != r16(c.desc(g), 0x1A) {
                    bad.push(format!("group {g}: checksum of the inode bitmap"));
                }
            }
        }
        for (what, got, want) in [
            ("free inodes", c.count(g, FREE_INODES), per - n),
            ("directories", c.count(g, DIRECTORIES), dirs),
        ] {
            if got != want {
                bad.push(format!("group {g}: {what} {got}, should be {want}"));
            }
        }
        if sb.group_checksums() && highest > per - c.count(g, UNUSED_INODES) {
            bad.push(format!("group {g}: inode {highest} beyond the used ones"));
        }
    }

    // Their blocks.
    let mut shared: HashMap<u64, u32> = HashMap::new();
    for (num, ino) in &files {
        let who = u64::from(*num);
        let mut count = 0;
        if ino.has_blocks() {
            match c.owned(ino) {
                Ok(list) => {
                    for (at, len) in list {
                        count += len;
                        // Inode 7 owns the room kept for more descriptors,
                        // already seen above; its own tables are not there.
                        for b in at..at + len {
                            if *num != 7 || !reserved(sb, b) {
                                take(b, 1, who, &mut bad);
                            }
                        }
                    }
                }
                Err(e) => bad.push(format!("inode {num}: {e}")),
            }
        }
        if ino.acl() != 0 {
            count += 1;
            *shared.entry(ino.acl()).or_default() += 1;
        }
        let unit = if ino.big_units() { 1 } else { sb.bs / 512 };
        if ino.units() != count * unit {
            bad.push(format!(
                "inode {num}: uses {count} blocks, says {}",
                ino.units() / unit
            ));
        }
    }
    for (at, n) in shared {
        take(at, 1, u64::MAX, &mut bad);
        if r32(&c.block(at).unwrap(), 4) != n {
            bad.push(format!("attributes at {at}: users"));
        }
    }
    for g in 0..sb.groups {
        let b = c.block_bitmap(g).unwrap();
        let len = sb.group_len(g);
        let mut free = 0;
        for i in 0..8 * sb.bs {
            let want = i >= len || used.contains_key(&(sb.group_start(g) + i));
            free += u64::from(!want);
            if get_bit(&b, i) != want && bad.len() < 50 {
                bad.push(format!("group {g}: bit {i} of the blocks should be {want}"));
            }
        }
        if c.count(g, FREE_BLOCKS) != free {
            bad.push(format!("group {g}: free blocks, should be {free}"));
        }
        if sb.checksums() && c.group_flags(g) & BLOCKS_UNSET == 0 {
            let s = crc32c(sb.seed, &b[..(sb.per_group / 8) as usize]);
            let d = c.desc(g);
            let high = d.len() < 64 || (s >> 16) as u16 == r16(d, 0x38);
            if s as u16 != r16(d, 0x18) || !high {
                bad.push(format!("group {g}: checksum of the block bitmap"));
            }
        }
    }
    let inodes: u64 = (0..sb.groups).map(|g| c.count(g, FREE_INODES)).sum();
    if r32(&sb.raw, 0xC) != c.free_blocks() as u32 || u64::from(r32(&sb.raw, 0x10)) != inodes {
        bad.push("totals in the superblock".into());
    }

    // Names, from the root.
    let mut links: HashMap<u32, u32> = HashMap::from([(ROOT, 1)]);
    let mut todo = vec![(ROOT, ROOT)];
    while let Some((num, parent)) = todo.pop() {
        let Some(dir) = files.get(&num) else {
            continue;
        };
        *links.entry(num).or_default() += 1; // "."
        if !dir.has(INLINE) {
            if c.parent_of(dir).ok() != Some(parent) {
                bad.push(format!("directory {num}: parent is not {parent}"));
            }
            if dir.size() % sb.bs != 0 {
                bad.push(format!("directory {num}: size"));
            }
        }
        let list = match c.entries(dir) {
            Ok(l) => l,
            Err(e) => {
                bad.push(format!("directory {num}: {e}"));
                continue;
            }
        };
        let mut names: Vec<_> = list.iter().map(|e| &e.name).collect();
        names.sort();
        if names.windows(2).any(|w| w[0] == w[1]) {
            bad.push(format!("directory {num}: a name twice"));
        }
        for e in list {
            let Some(i) = files.get(&e.ino) else {
                bad.push(format!("{:?}: inode {} is free", e.name, e.ino));
                continue;
            };
            if i.is_dir() {
                *links.entry(num).or_default() += 1; // its ".."
                todo.push((e.ino, num));
            }
            *links.entry(e.ino).or_default() += 1;
            if e.kind != c.kind(e.kind) || (e.kind == 2) != (i.is_dir() && c.kind(2) == 2) {
                bad.push(format!("{:?}: type {}", e.name, e.kind));
            }
        }
    }
    for (num, i) in &files {
        let want = links.get(num).copied().unwrap_or(0);
        let have = u32::from(i.links());
        // Quotas and the "orphan file" have no name either.
        let hidden = [
            JOURNAL,
            7,
            r32(&sb.raw, 0x240),
            r32(&sb.raw, 0x244),
            r32(&sb.raw, 0x280),
        ]
        .contains(num);
        if !hidden && !(i.is_dir() && have == 1) && have != want {
            bad.push(format!("inode {num}: {have} links, should be {want}"));
        }
        if i.has(EXTENTS) && i.is_file() && !i.has(INLINE) {
            // Nothing old after the end.
            let skip = i.size() % sb.bs;
            let r = c.runs(i, i.size() / sb.bs, 1).unwrap();
            if let Some(d) = r[0].disk.filter(|_| skip != 0 && !r[0].unwritten) {
                if c.block(d).unwrap()[skip as usize..].iter().any(|b| *b != 0) {
                    bad.push(format!("inode {num}: not zero after its end"));
                }
            }
        }
    }
    bad
}
