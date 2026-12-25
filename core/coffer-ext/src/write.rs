// SPDX-License-Identifier: GPL-3.0-or-later
//! Changes to files and directories. Each public method runs in a
//! transaction (see [`Core::txn`]).
use crate::bytes::{corrupted, crc32c, put, r16, r32, w16, w32};
use crate::core::Core;
use crate::dir::{Entry, TYPE_DIR, TYPE_FILE};
use crate::fs::check_contents;
use crate::inode::{Inode, DIRECTORY, EXTENTS, LINKS, LOCKED, MAP, REGULAR, ROOT};
use crate::map::{empty_map, Run};
use crate::superblock::{self, DIR_NLINK, LARGE_FILE};
use coffer_crypto::CofferError;
use coffer_vfs::{split_parent, split_path, validate_name};

const MAX_NAME: usize = 255;
/// More subdirectories than this are not counted.
const MAX_LINKS: u16 = 65000;
const SET_GROUP: u16 = 0o2000;

fn locked(what: &str) -> CofferError {
    CofferError::Unsupported(format!("{what} protected against changes by Linux"))
}

impl Core {
    /// Directory and name of `path`, for something about to be created.
    fn place_for(&mut self, path: &str) -> Result<(Inode, String), CofferError> {
        let (parent, name) = split_parent(path)?;
        validate_name(name)?;
        if name.len() > MAX_NAME {
            return Err(CofferError::InvalidPath(path.to_string()));
        }
        let dir = self.resolve(&parent)?;
        if !dir.is_dir() {
            return Err(CofferError::NotADirectory(parent));
        }
        if dir.has(LOCKED) {
            return Err(locked("directory"));
        }
        if self.lookup(&dir, name)?.is_some() {
            return Err(CofferError::AlreadyExists(path.to_string()));
        }
        Ok(((*dir).clone(), name.to_string()))
    }

    /// Directory of `path`, its name there as stored, and what it is.
    fn existing(&mut self, path: &str) -> Result<(Inode, Vec<u8>, Inode), CofferError> {
        let (parent, name) = split_parent(path)?;
        let dir = self.resolve(&parent)?;
        if !dir.is_dir() {
            return Err(CofferError::NotADirectory(parent));
        }
        let (name, num) = self
            .lookup(&dir, name)?
            .ok_or_else(|| CofferError::NotFound(path.to_string()))?;
        let ino = self.inode(num)?;
        if dir.has(LOCKED) || ino.has(LOCKED) {
            return Err(locked("file"));
        }
        Ok(((*dir).clone(), name, (*ino).clone()))
    }

    /// One subdirectory more or less.
    fn count_subdir(&self, dir: &mut Inode, more: bool) -> Result<(), CofferError> {
        let n = dir.links();
        let n = match (n, more) {
            (1, _) => 1, // too many to count
            (n, true) if n >= MAX_LINKS - 1 => {
                if self.sb.ro_compat & DIR_NLINK == 0 {
                    return Err(CofferError::NoSpace);
                }
                1
            }
            (n, true) => n + 1,
            (n, false) => n.saturating_sub(1).max(2),
        };
        w16(&mut dir.raw, LINKS, n);
        Ok(())
    }

    pub fn create(&mut self, path: &str, is_dir: bool) -> Result<(), CofferError> {
        let (mut dir, name) = self.place_for(path)?;
        let num = self.alloc_inode(dir.num, is_dir)?;
        // Who can read and write the directory can do it with the file.
        let mode = if is_dir {
            DIRECTORY | dir.mode() & (0o777 | SET_GROUP)
        } else {
            REGULAR | dir.mode() & 0o666
        };
        let extra = r16(&self.sb.raw, 0x15E);
        let extra = if (28..=self.sb.inode_size.saturating_sub(128)).contains(&usize::from(extra))
            && extra.is_multiple_of(4)
        {
            extra
        } else {
            32
        };
        let mut ino = Inode::new(num, self.sb.inode_size, mode, Some(&dir), extra);
        let extents = self.sb.incompat & superblock::EXTENTS != 0;
        put(&mut ino.raw, MAP.start, &empty_map(extents));
        if extents {
            ino.set_flags(EXTENTS);
        }
        w16(&mut ino.raw, LINKS, 1 + u16::from(is_dir));
        if is_dir {
            let at = self.alloc_one(dir_near(self, &dir))?;
            let first = Run {
                at: 0,
                len: 1,
                disk: Some(at),
                unwritten: false,
            };
            self.assign(&mut ino, &[first], 1)?;
            ino.set_size(self.sb.bs);
            let b = self.first_block(num, dir.num);
            self.put_dir_block(&ino, at, b)?;
            self.count_subdir(&mut dir, true)?;
        }
        self.store(ino)?;
        let kind = self.kind(if is_dir { TYPE_DIR } else { TYPE_FILE });
        let entry = Entry {
            ino: num,
            kind,
            name: name.into_bytes(),
        };
        self.link(&mut dir, entry)?;
        self.store(dir)
    }

    fn file(&mut self, path: &str) -> Result<Inode, CofferError> {
        let ino = self.resolve(path)?;
        if ino.is_dir() {
            return Err(CofferError::IsADirectory(path.to_string()));
        }
        check_contents(&ino)?;
        if ino.has(LOCKED) {
            return Err(locked("file"));
        }
        Ok((*ino).clone())
    }

    fn write_direct(&self, at: u64, skip: u64, data: &[u8]) -> Result<(), CofferError> {
        self.dev.write_at(at * self.sb.bs + skip, data)
    }

    /// Zeros from the end of the contents to the end of their last block,
    /// so that nothing old appears if the file grows.
    fn zero_tail(&self, ino: &Inode, size: u64) -> Result<(), CofferError> {
        let skip = size % self.sb.bs;
        if skip == 0 {
            return Ok(());
        }
        match self.runs(ino, size / self.sb.bs, 1)?.first() {
            Some(Run {
                disk: Some(d),
                unwritten: false,
                ..
            }) => self.write_direct(*d, skip, &vec![0; (self.sb.bs - skip) as usize]),
            _ => Ok(()),
        }
    }

    fn set_size(&mut self, ino: &mut Inode, size: u64) {
        ino.set_size(size);
        if size > i32::MAX as u64 && self.sb.ro_compat & LARGE_FILE == 0 {
            self.sb.add_ro_feature(LARGE_FILE);
        }
    }

    pub fn write(&mut self, path: &str, off: u64, data: &[u8]) -> Result<(), CofferError> {
        let mut ino = self.file(path)?;
        if data.is_empty() {
            return Ok(());
        }
        let bs = self.sb.bs;
        let end = off
            .checked_add(data.len() as u64)
            .filter(|e| *e <= self.max_size(&ino))
            .ok_or_else(|| CofferError::InvalidPath(path.to_string()))?;
        let size = ino.size();
        if off > size {
            self.zero_tail(&ino, size)?;
        }
        let first = off / bs;
        let runs = self.runs(&ino, first, end.div_ceil(bs) - first)?;
        // Everything is allocated before anything is written.
        let mut near = match first.checked_sub(1).map(|b| self.runs(&ino, b, 1)) {
            Some(r) => r?.first().and_then(|r| r.disk).map(|d| d + 1),
            None => None,
        };
        let missing: u64 = runs
            .iter()
            .filter(|r| r.disk.is_none())
            .map(|r| r.len)
            .sum();
        let (mut todo, mut new) = (Vec::with_capacity(runs.len()), Vec::new());
        for r in runs {
            if let Some(d) = r.disk {
                near = Some(d + r.len);
                todo.push((r, r.unwritten));
                if r.unwritten {
                    new.push(Run {
                        unwritten: false,
                        ..r
                    });
                }
                continue;
            }
            let hint = near.unwrap_or_else(|| dir_near(self, &ino));
            let mut at = r.at;
            for (d, len) in self.alloc(r.len, hint)? {
                let part = Run {
                    at,
                    len,
                    disk: Some(d),
                    unwritten: false,
                };
                todo.push((part, true));
                new.push(part);
                at += len;
                near = Some(d + len);
            }
        }
        for (r, fresh) in todo {
            let disk = r.disk.ok_or_else(|| corrupted("no block"))?;
            let (start, stop) = (r.at * bs, (r.at + r.len) * bs);
            let (from, to) = (off.max(start), end.min(stop));
            let part = &data[(from - off) as usize..(to - off) as usize];
            if !fresh || (from == start && to == stop) {
                self.write_direct(disk, from - start, part)?;
                continue;
            }
            // The rest of blocks used for the first time is zero.
            let mut buf = vec![0u8; (stop - start) as usize];
            buf[(from - start) as usize..(to - start) as usize].copy_from_slice(part);
            self.write_direct(disk, 0, &buf)?;
        }
        self.assign(&mut ino, &new, missing)?;
        if end > size {
            self.set_size(&mut ino, end);
        }
        ino.touch(true);
        self.store(ino)
    }

    pub fn set_len(&mut self, path: &str, len: u64) -> Result<(), CofferError> {
        let mut ino = self.file(path)?;
        if len > self.max_size(&ino) {
            return Err(CofferError::InvalidPath(path.to_string()));
        }
        let size = ino.size();
        if len == size {
            return Ok(());
        }
        if len < size {
            self.cut(&mut ino, len.div_ceil(self.sb.bs))?;
        }
        self.zero_tail(&ino, len.min(size))?;
        self.set_size(&mut ino, len);
        ino.touch(true);
        self.store(ino)
    }

    /// The block with the extended attributes may be shared.
    fn free_attributes(&mut self, ino: &Inode) -> Result<(), CofferError> {
        let at = ino.acl();
        if at == 0 {
            return Ok(());
        }
        self.check_block(at, 1)?;
        let mut b = self.block(at)?;
        if r32(&b, 0) != 0xEA02_0000 {
            return Err(corrupted("extended attributes"));
        }
        let users = r32(&b, 4);
        if users <= 1 {
            return self.free(at, 1);
        }
        w32(&mut b, 4, users - 1);
        if self.sb.checksums() {
            w32(&mut b, 0x10, 0);
            let c = crc32c(crc32c(self.sb.seed, &at.to_le_bytes()), &b);
            w32(&mut b, 0x10, c);
        }
        self.put(at, 0, &b)
    }

    pub fn remove(&mut self, path: &str) -> Result<(), CofferError> {
        let (mut dir, name, mut ino) = self.existing(path)?;
        let is_dir = ino.is_dir();
        if is_dir && !self.entries(&ino)?.is_empty() {
            return Err(CofferError::NotEmpty(path.to_string()));
        }
        self.unlink(&mut dir, &name)?;
        self.paths.clear();
        if is_dir {
            self.count_subdir(&mut dir, false)?;
        }
        self.store(dir)?;
        if !is_dir && ino.links() > 1 {
            let links = ino.links() - 1;
            w16(&mut ino.raw, LINKS, links);
            ino.touch(false);
            return self.store(ino);
        }
        if ino.has_blocks() {
            self.cut(&mut ino, 0)?;
        }
        self.free_attributes(&ino)?;
        let (n, skip) = self.inode_place(ino.num)?;
        self.put(n, skip, &vec![0; self.sb.inode_size])?;
        self.forget(ino.num);
        self.writer()?.freed_inodes.push((ino.num, is_dir));
        Ok(())
    }

    /// Is the directory `num` the same as `dir`, or above it?
    fn is_inside(&mut self, dir: &Inode, num: u32) -> Result<bool, CofferError> {
        let mut at = dir.num;
        for _ in 0..self.sb.inodes {
            if at == num {
                return Ok(true);
            }
            if at == ROOT {
                return Ok(false);
            }
            let d = self.inode(at)?;
            at = self.parent_of(&d)?;
        }
        Err(corrupted("directories in a circle"))
    }

    pub fn rename(&mut self, from: &str, to: &str) -> Result<(), CofferError> {
        if split_path(from)? == split_path(to)? {
            return self.resolve(from).map(|_| ());
        }
        let (mut old_dir, old_name, mut ino) = self.existing(from)?;
        let (mut new_dir, name) = self.place_for(to)?;
        if ino.is_dir() && self.is_inside(&new_dir, ino.num)? {
            return Err(CofferError::InvalidPath(to.to_string()));
        }
        let kind = match ino.mode() >> 12 {
            8 => TYPE_FILE,
            4 => TYPE_DIR,
            2 => 3,
            6 => 4,
            1 => 5,
            0xC => 6,
            0xA => 7,
            _ => 0,
        };
        let entry = Entry {
            ino: ino.num,
            kind: self.kind(kind),
            name: name.into_bytes(),
        };
        self.unlink(&mut old_dir, &old_name)?;
        if new_dir.num == old_dir.num {
            self.link(&mut old_dir, entry)?;
        } else {
            self.link(&mut new_dir, entry)?;
            if ino.is_dir() {
                self.count_subdir(&mut old_dir, false)?;
                self.count_subdir(&mut new_dir, true)?;
                self.set_parent(&ino, new_dir.num)?;
            }
            self.store(new_dir)?;
        }
        self.store(old_dir)?;
        ino.touch(false);
        self.store(ino)?;
        self.paths.clear();
        Ok(())
    }
}

/// Where to look for the first block of a file: the group of its inode.
fn dir_near(c: &Core, ino: &Inode) -> u64 {
    c.sb.group_start(u64::from((ino.num - 1) / c.sb.inodes_per_group))
}
