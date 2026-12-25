// SPDX-License-Identifier: GPL-3.0-or-later
//! Directories: lists of names, block by block.
//!
//! Large directories made by Linux also have an index of the names (a tree
//! of their hashes). It is laid out so that whoever ignores it sees a plain
//! list, which is how it is read here. Removing a name keeps the index
//! valid; before adding one the directory is turned into a plain list,
//! which Linux handles too.
use crate::bytes::{corrupted, crc32c, r16, r32, w16, w32};
use crate::core::Core;
use crate::inode::{Inode, INDEXED, INLINE};
use crate::map::Run;
use crate::superblock::FILETYPE;
use coffer_crypto::CofferError;
use std::collections::HashMap;

/// Bytes at the end of a block with its checksum.
const TAIL: usize = 12;
const DIR_CACHE: usize = 8;
pub(crate) const TYPE_FILE: u8 = 1;
pub(crate) const TYPE_DIR: u8 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub ino: u32,
    pub kind: u8,
    pub name: Vec<u8>,
}

/// The names of a directory, kept while it is being used.
pub(crate) struct Names {
    pub map: HashMap<Vec<u8>, u32>,
    /// Some name is not text: it is found by what is shown instead.
    odd: bool,
    /// No room for a name of this length before this block.
    full: (usize, u64),
}

/// Length of an entry with a name of `n` bytes.
fn need(n: usize) -> usize {
    (8 + n).next_multiple_of(4)
}

/// Lengths of 64 KiB do not fit in 16 bits and are stored in another way.
fn rec_len(b: &[u8], at: usize, bs: usize) -> usize {
    match usize::from(r16(b, at + 4)) {
        0 | 0xFFFF if bs == 0x1_0000 => bs,
        n => n,
    }
}
fn set_rec_len(b: &mut [u8], at: usize, n: usize) {
    w16(b, at + 4, n.min(0xFFFF) as u16);
}

pub(crate) fn put_entry(b: &mut [u8], at: usize, len: usize, e: &Entry) {
    w32(b, at, e.ino);
    set_rec_len(b, at, len);
    b[at + 6] = e.name.len() as u8;
    b[at + 7] = e.kind;
    b[at + 8..at + 8 + e.name.len()].copy_from_slice(&e.name);
}

/// Goes through the entries of `b`, unused ones included: place, length,
/// inode, type, name. Stops when `f` returns something.
fn each<T>(
    b: &[u8],
    mut f: impl FnMut(usize, usize, u32, u8, &[u8]) -> Option<T>,
) -> Result<Option<T>, CofferError> {
    let mut at = 0;
    while at < b.len() {
        let len = rec_len(b, at, b.len());
        let name_len = usize::from(*b.get(at + 6).unwrap_or(&0));
        if len < 8 || !len.is_multiple_of(4) || at + len > b.len() || 8 + name_len > len {
            return Err(corrupted("directory"));
        }
        let name = &b[at + 8..at + 8 + name_len];
        if let Some(x) = f(at, len, r32(b, at), b[at + 7], name) {
            return Ok(Some(x));
        }
        at += len;
    }
    Ok(None)
}

pub(crate) fn seal(b: &mut [u8], seed: u32) {
    let at = b.len() - TAIL;
    b[at..].fill(0);
    w16(b, at + 4, TAIL as u16);
    b[at + 7] = 0xDE;
    let c = crc32c(seed, &b[..at]);
    w32(b, at + 8, c);
}

impl Core {
    /// What entries can use of a block.
    fn dir_room(&self) -> usize {
        self.sb.bs as usize - if self.sb.checksums() { TAIL } else { 0 }
    }

    /// A block of names of `dir`, which is its only content.
    pub fn first_block(&self, me: u32, parent: u32) -> Vec<u8> {
        let mut b = vec![0u8; self.sb.bs as usize];
        let room = self.dir_room();
        let dots = |ino, n: usize| Entry {
            ino,
            kind: self.kind(TYPE_DIR),
            name: vec![b'.'; n],
        };
        put_entry(&mut b, 0, 12, &dots(me, 1));
        put_entry(&mut b, 12, room - 12, &dots(parent, 2));
        b
    }

    /// Old volumes do not keep the type in directories.
    pub fn kind(&self, k: u8) -> u8 {
        if self.sb.incompat & FILETYPE != 0 {
            k
        } else {
            0
        }
    }

    fn dir_blocks(&self, dir: &Inode) -> u64 {
        dir.size() / self.sb.bs
    }

    fn dir_block(&self, dir: &Inode, n: u64) -> Result<(u64, Vec<u8>), CofferError> {
        match self.runs(dir, n, 1)?.first() {
            Some(Run {
                disk: Some(d),
                unwritten: false,
                ..
            }) => Ok((*d, self.block(*d)?)),
            _ => Err(corrupted("hole in a directory")),
        }
    }

    pub fn put_dir_block(
        &mut self,
        dir: &Inode,
        at: u64,
        mut b: Vec<u8>,
    ) -> Result<(), CofferError> {
        if self.sb.checksums() {
            seal(&mut b, self.file_seed(dir));
        }
        self.put(at, 0, &b)
    }

    /// Is it part of the index, or the first block of an indexed directory?
    fn is_index(dir: &Inode, n: u64, b: &[u8]) -> bool {
        dir.has(INDEXED) && (n == 0 || r32(b, 0) == 0 && rec_len(b, 0, b.len()) == b.len())
    }

    fn check_dir_block(&self, dir: &Inode, n: u64, b: &[u8]) -> Result<(), CofferError> {
        if !self.sb.checksums() || Self::is_index(dir, n, b) {
            return Ok(());
        }
        let at = b.len() - TAIL;
        if crc32c(self.file_seed(dir), &b[..at]) != r32(b, at + 8) {
            return Err(corrupted("checksum of a directory"));
        }
        Ok(())
    }

    /// Entries of a directory, without "." and "..".
    pub fn entries(&self, dir: &Inode) -> Result<Vec<Entry>, CofferError> {
        let mut out = Vec::new();
        let mut take = |_: usize, _: usize, ino: u32, kind: u8, name: &[u8]| {
            if ino != 0 && ino <= self.sb.inodes && !matches!(name, b"" | b"." | b"..") {
                out.push(Entry {
                    ino,
                    kind,
                    name: name.to_vec(),
                });
            }
            None::<()>
        };
        if dir.has(INLINE) {
            // The parent, and names; more names in the attribute.
            each(&dir.map()[4..], &mut take)?;
            each(dir.inline_rest(), &mut take)?;
            return Ok(out);
        }
        let bs = self.sb.bs;
        let count = self.dir_blocks(dir);
        for r in self.runs(dir, 0, count)? {
            let Some(d) = r.disk.filter(|_| !r.unwritten) else {
                return Err(corrupted("hole in a directory"));
            };
            for i in 0..r.len {
                let b = self.block(d + i)?;
                self.check_dir_block(dir, r.at + i, &b)?;
                each(&b[..bs as usize], &mut take)?;
            }
        }
        Ok(out)
    }

    fn names(&mut self, dir: &Inode) -> Result<&mut Names, CofferError> {
        if !self.dirs.contains_key(&dir.num) {
            if self.dirs.len() >= DIR_CACHE {
                self.dirs.clear();
            }
            let list = self.entries(dir)?;
            let names = Names {
                odd: list.iter().any(|e| std::str::from_utf8(&e.name).is_err()),
                map: list.into_iter().map(|e| (e.name, e.ino)).collect(),
                full: (usize::MAX, 0),
            };
            self.dirs.insert(dir.num, names);
        }
        self.dirs
            .get_mut(&dir.num)
            .ok_or_else(|| corrupted("directory"))
    }

    /// Entry `name`: the name as stored, and the inode. Linux tells capitals
    /// from small letters, so this does too.
    pub fn lookup(
        &mut self,
        dir: &Inode,
        name: &str,
    ) -> Result<Option<(Vec<u8>, u32)>, CofferError> {
        let names = self.names(dir)?;
        if let Some((n, i)) = names.map.get_key_value(name.as_bytes()) {
            return Ok(Some((n.clone(), *i)));
        }
        if !names.odd {
            return Ok(None);
        }
        Ok(names
            .map
            .iter()
            .find(|(n, _)| String::from_utf8_lossy(n) == name)
            .map(|(n, i)| (n.clone(), *i)))
    }

    /// Turns an indexed directory into a plain one.
    fn drop_index(&mut self, dir: &mut Inode) -> Result<(), CofferError> {
        if !dir.has(INDEXED) {
            return Ok(());
        }
        for n in 0..self.dir_blocks(dir) {
            let (at, mut b) = self.dir_block(dir, n)?;
            if !Self::is_index(dir, n, &b) {
                continue;
            }
            let room = self.dir_room();
            if n == 0 {
                if rec_len(&b, 0, b.len()) != 12 {
                    return Err(corrupted("directory"));
                }
                set_rec_len(&mut b, 12, room - 12);
                b[24..].fill(0);
            } else {
                b.fill(0);
                set_rec_len(&mut b, 0, room);
            }
            self.put_dir_block(dir, at, b)?;
        }
        dir.set_flags(dir.flags() & !INDEXED);
        Ok(())
    }

    /// Adds a name; `dir` is changed but not stored.
    pub fn link(&mut self, dir: &mut Inode, e: Entry) -> Result<(), CofferError> {
        self.drop_index(dir)?;
        let want = need(e.name.len());
        let count = self.dir_blocks(dir);
        let (size, block) = self.names(dir)?.full;
        let start = if want >= size { block } else { 0 };
        let room = self.dir_room();
        let mut place = None;
        for n in start..count {
            let (at, b) = self.dir_block(dir, n)?;
            self.check_dir_block(dir, n, &b)?;
            let slot = each(&b[..room], |at, len, ino, _, name| {
                let used = if ino == 0 { 0 } else { need(name.len()) };
                (len >= used + want).then_some((at, len, used))
            })?;
            if let Some((o, len, used)) = slot {
                place = Some((n, at, b, o, len, used));
                break;
            }
        }
        let (n, at, mut b, o, len, used) = match place {
            Some(p) => p,
            None => {
                let near = match count.checked_sub(1) {
                    Some(n) => self.dir_block(dir, n)?.0 + 1,
                    None => 0,
                };
                let at = self.alloc_one(near)?;
                let new = Run {
                    at: count,
                    len: 1,
                    disk: Some(at),
                    unwritten: false,
                };
                self.assign(dir, &[new], 1)?;
                dir.set_size(dir.size() + self.sb.bs);
                (count, at, vec![0; self.sb.bs as usize], 0, room, 0)
            }
        };
        if used > 0 {
            set_rec_len(&mut b, o, used);
        }
        b[o + used..o + len].fill(0);
        put_entry(&mut b, o + used, len - used, &e);
        self.put_dir_block(dir, at, b)?;
        let names = self.names(dir)?;
        names.full = (want, n);
        names.map.insert(e.name, e.ino);
        dir.touch(true);
        Ok(())
    }

    /// Changes the entry `name` with `f`: block, place of the entry before
    /// it (or its own), place of the entry, length.
    fn change_entry(
        &mut self,
        dir: &Inode,
        name: &[u8],
        f: impl FnOnce(&mut [u8], usize, usize, usize),
    ) -> Result<(), CofferError> {
        for n in 0..self.dir_blocks(dir) {
            let (at, mut b) = self.dir_block(dir, n)?;
            self.check_dir_block(dir, n, &b)?;
            let mut before = 0;
            let found = each(&b, |at, len, ino, _, nm| {
                if ino != 0 && nm == name {
                    return Some((before, at, len));
                }
                before = at;
                None
            })?;
            if let Some((before, o, len)) = found {
                f(&mut b, before, o, len);
                if Self::is_index(dir, n, &b) {
                    return self.put_index_root(dir, at, b);
                }
                return self.put_dir_block(dir, at, b);
            }
        }
        Err(corrupted("name not in its directory"))
    }

    /// First block of an indexed directory, after a change to "..".
    fn put_index_root(&mut self, dir: &Inode, at: u64, mut b: Vec<u8>) -> Result<(), CofferError> {
        if self.sb.checksums() {
            let start = 24 + usize::from(b[0x1D]);
            let (limit, count) = (usize::from(r16(&b, start)), usize::from(r16(&b, start + 2)));
            let tail = start + limit * 8;
            if count > limit || tail + 8 > b.len() {
                return Err(corrupted("index of a directory"));
            }
            let c = crc32c(self.file_seed(dir), &b[..start + count * 8]);
            let c = crc32c(crc32c(c, &b[tail..tail + 4]), &[0; 4]);
            w32(&mut b, tail + 4, c);
        }
        self.put(at, 0, &b)
    }

    /// Removes a name; `dir` is changed but not stored.
    pub fn unlink(&mut self, dir: &mut Inode, name: &[u8]) -> Result<(), CofferError> {
        self.names(dir)?;
        self.change_entry(dir, name, |b, before, at, len| {
            let whole = b.len();
            if before < at {
                let sum = rec_len(b, before, whole) + len;
                set_rec_len(b, before, sum);
                b[at..at + len].fill(0);
            } else {
                w32(b, at, 0);
                b[at + 6..at + len].fill(0);
            }
        })?;
        let names = self.names(dir)?;
        names.map.remove(name);
        names.full = (usize::MAX, 0);
        dir.touch(true);
        Ok(())
    }

    pub fn parent_of(&self, dir: &Inode) -> Result<u32, CofferError> {
        let (_, b) = self.dir_block(dir, 0)?;
        each(&b, |_, _, ino, _, name| (name == b"..").then_some(ino))?
            .ok_or_else(|| corrupted("directory without a parent"))
    }

    pub fn set_parent(&mut self, dir: &Inode, parent: u32) -> Result<(), CofferError> {
        self.change_entry(dir, b"..", |b, _, at, _| w32(b, at, parent))
    }
}
