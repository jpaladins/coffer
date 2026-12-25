// SPDX-License-Identifier: GPL-3.0-or-later
//! Changes to files and directories. Each public method runs in a
//! transaction (see [`Core::txn`]).
use crate::bytes::{align8, corrupted, now, put, r32, slice, utf16_bytes};
use crate::core::{ref_num, reference, Core, EXTEND, ROOT};
use crate::fs::check_contents;
use crate::index::{self, empty_root, Entry, Index, BY_NAME};
use crate::inode::Inode;
use crate::record::{
    self, Attr, Body, Header, NonResident, COMPRESSED, DATA, ENCRYPTED, FILE_NAME, INDEX_ROOT,
    IN_USE, IS_DIR, OBJECT_ID, REPARSE, SPARSE,
};
use crate::runs::{self, Run};
use crate::{secure, stream};
use coffer_crypto::CofferError;
use coffer_vfs::{split_parent, split_path, validate_name};
use std::sync::Arc;

const DIRECTORY: &str = "$I30";
const ARCHIVE: u32 = 0x20;
/// In the flags of $FILE_NAME only.
const NAME_IS_DIR: u32 = 0x1000_0000;
/// Attributes that follow from how the contents are stored.
const STORAGE: u32 = 0x200 | 0x800;
const NAMESPACE: usize = 65;
/// Limit of NTFS as Windows implements it.
const MAX_SIZE: u64 = 16 << 40;

/// Value of a $FILE_NAME, without the information copied from the file.
pub(crate) fn file_name(parent: u64, name: &[u16]) -> Vec<u8> {
    let mut v = vec![0u8; 66];
    put(&mut v, 0, &parent.to_le_bytes());
    v[64] = name.len() as u8;
    v.extend(utf16_bytes(name));
    v
}

/// Copies times, sizes and flags of the file into a $FILE_NAME.
pub(crate) fn describe(name: &mut [u8], ino: &Inode) {
    let Some(si) = ino.standard_info().filter(|s| s.len() >= 48) else {
        return;
    };
    put(name, 8, &si[..32]);
    let (alloc, size) = match ino.attr(DATA, "").map(|a| &a.body) {
        _ if ino.is_dir() => (0, 0),
        Some(Body::Resident { value, .. }) => (align8(value.len()) as u64, value.len() as u64),
        Some(Body::NonResident(n)) if n.used != 0 => (n.used, n.size),
        Some(Body::NonResident(n)) => (n.alloc, n.size),
        None => (0, 0),
    };
    put(name, 40, &alloc.to_le_bytes());
    put(name, 48, &size.to_le_bytes());
    let flags = r32(si, 32).unwrap_or(0) | if ino.is_dir() { NAME_IS_DIR } else { 0 };
    put(name, 56, &flags.to_le_bytes());
    put(name, 60, &ino.reparse_tag().unwrap_or(0).to_le_bytes());
}

/// A file or directory with no name yet.
pub(crate) fn new_inode(
    num: u64,
    mut hdr: Header,
    is_dir: bool,
    security: u32,
    block: u32,
    cluster: u32,
) -> Inode {
    hdr.flags = IN_USE | if is_dir { IS_DIR } else { 0 };
    hdr.base = 0;
    let attributes = if is_dir { 0 } else { ARCHIVE };
    let contents = if is_dir {
        let root = empty_root(FILE_NAME, BY_NAME, block, cluster);
        Attr::resident(INDEX_ROOT, DIRECTORY, root)
    } else {
        Attr::resident(DATA, "", Vec::new())
    };
    let si = secure::standard_info(now(), attributes, security);
    Inode::from_record(num, hdr, vec![si, contents])
}

impl Core {
    fn directory_of(&mut self, path: &str) -> Result<(Inode, Vec<u16>, String), CofferError> {
        let (parent, name) = split_parent(path)?;
        validate_name(name)?;
        let dir = self.resolve(&parent)?;
        if !dir.is_dir() {
            return Err(CofferError::NotADirectory(parent));
        }
        if dir.reparse_tag().is_some() {
            return Err(CofferError::Unsupported("link to another directory".into()));
        }
        Ok((
            (*dir).clone(),
            name.encode_utf16().collect(),
            name.to_string(),
        ))
    }

    /// Any entry called `name`, including the filesystem's own.
    fn taken(&self, dir: &Inode, name: &[u16]) -> Result<Option<Entry>, CofferError> {
        self.directory(dir)?.find_name(name)
    }

    /// Adds an entry to a directory and updates its times.
    fn link(&mut self, dir: &mut Inode, file: u64, name: Vec<u8>) -> Result<(), CofferError> {
        Self::touch(dir, true);
        self.writer()?.stale.insert(dir.num);
        index::insert(self, dir, DIRECTORY, Entry::for_file(file, name))
    }

    fn unlink(&mut self, dir: &mut Inode, file: u64, name: &[u8]) -> Result<(), CofferError> {
        let found = Index::open(self, dir, DIRECTORY)?.find(name)?;
        if found.is_none_or(|e| ref_num(e.reference()) != ref_num(file)) {
            return Err(corrupted("directory entry of another file"));
        }
        Self::touch(dir, true);
        self.writer()?.stale.insert(dir.num);
        index::remove(self, dir, DIRECTORY, name)
    }

    pub fn create(&mut self, path: &str, is_dir: bool) -> Result<(), CofferError> {
        let (mut dir, name, _) = self.directory_of(path)?;
        if self.taken(&dir, &name)?.is_some() {
            return Err(CofferError::AlreadyExists(path.to_string()));
        }
        let security = secure::id_for_child(self, &dir, is_dir)?;
        let (num, hdr) = self.alloc_record()?;
        let (block, cluster) = (self.boot.index_block, self.boot.cluster);
        let mut ino = new_inode(num, hdr, is_dir, security, block, cluster);
        let mut value = file_name(dir.reference(), &name);
        describe(&mut value, &ino);
        ino.attrs.push(Attr::resident(FILE_NAME, "", value.clone()));
        self.store(&mut ino)?;
        self.link(&mut dir, ino.reference(), value)
    }

    fn file(&mut self, path: &str) -> Result<Inode, CofferError> {
        let ino = self.resolve(path)?;
        if ino.is_dir() {
            return Err(CofferError::IsADirectory(path.to_string()));
        }
        check_contents(&ino)?;
        let mut ino = (*ino).clone();
        match ino.attr(DATA, "") {
            None => ino.set(Attr::resident(DATA, "", Vec::new())),
            Some(a) if a.flags & ENCRYPTED != 0 => {
                return Err(CofferError::Unsupported(
                    "file encrypted by Windows (EFS)".into(),
                ));
            }
            Some(_) => {}
        }
        Ok(ino)
    }

    /// Stores a file whose contents changed.
    fn store_contents(&mut self, ino: &mut Inode) -> Result<(), CofferError> {
        Self::touch(ino, true);
        if let Some(si) = ino.standard_info_mut() {
            let flags = r32(si, 32)? | ARCHIVE;
            put(si, 32, &flags.to_le_bytes());
        }
        self.writer()?.stale.insert(ino.num);
        self.store(ino)
    }

    /// Whether the contents, kept in the record, can be `size` bytes long.
    fn fits_in_record(&self, ino: &Inode, size: u64) -> bool {
        let Some(a) = ino.attr(DATA, "") else {
            return false;
        };
        let room = record::capacity(self.boot.record as usize) as u64;
        let others = (ino.attrs_len() - a.stored_len()) as u64;
        a.value().is_some()
            && ino.ext.is_empty()
            && others + 0x18 + size.next_multiple_of(8) <= room
    }

    /// Contents in clusters of their own, with no holes or compression;
    /// at least `size` bytes allocated.
    fn plain_contents(&mut self, ino: &mut Inode, size: u64) -> Result<NonResident, CofferError> {
        let a = ino
            .attr(DATA, "")
            .cloned()
            .ok_or_else(|| corrupted("no contents"))?;
        let want = stream::clusters_of(size.max(a.size()), self.cs);
        if let Body::NonResident(n) = &a.body {
            if a.flags & (COMPRESSED | SPARSE) == 0 && n.runs.iter().all(|r| r.lcn.is_some()) {
                let mut n = n.clone();
                let have = runs::count(&n.runs);
                if want > have {
                    let hint = n.runs.last().and_then(|r| r.lcn.map(|l| l + r.len));
                    for r in self.alloc(want - have, hint)? {
                        runs::push(&mut n.runs, r);
                    }
                }
                return Ok(n);
            }
        }
        let new = self.alloc(want, None)?;
        let mut buf = vec![0u8; a.size().min(1 << 20) as usize];
        let mut off = 0;
        while off < a.size() {
            let n = stream::read(self, &a, self.cs, off, &mut buf)?;
            if n == 0 {
                return Err(corrupted("short file"));
            }
            self.write_direct(&new, off, &buf[..n])?;
            off += n as u64;
        }
        self.release(a.runs())?;
        if let Some(si) = ino.standard_info_mut() {
            let flags = r32(si, 32)? & !STORAGE;
            put(si, 32, &flags.to_le_bytes());
        }
        Ok(NonResident {
            first_vcn: 0,
            alloc: 0,
            size: a.size(),
            init: a.size(),
            unit: 0,
            used: 0,
            runs: new,
        })
    }

    fn set_plain(&mut self, ino: &mut Inode, mut n: NonResident) {
        n.alloc = runs::count(&n.runs) * self.cs;
        let mut a = Attr::resident(DATA, "", Vec::new());
        a.body = Body::NonResident(n);
        ino.set(a);
    }

    pub fn write(&mut self, path: &str, off: u64, data: &[u8]) -> Result<(), CofferError> {
        let mut ino = self.file(path)?;
        if data.is_empty() {
            return Ok(());
        }
        let end = off
            .checked_add(data.len() as u64)
            .filter(|e| *e <= MAX_SIZE)
            .ok_or_else(|| CofferError::InvalidPath(path.to_string()))?;
        let size = ino.size().max(end);
        if self.fits_in_record(&ino, size) {
            if let Some(v) = ino.attr_mut(DATA, "").and_then(Attr::value_mut) {
                v.resize(size as usize, 0);
                put(v, off as usize, data);
            }
            return self.store_contents(&mut ino);
        }
        let mut n = self.plain_contents(&mut ino, size)?;
        self.zero_direct(&n.runs, n.init, off)?;
        self.write_direct(&n.runs, off, data)?;
        n.init = n.init.max(end);
        n.size = size;
        self.set_plain(&mut ino, n);
        self.store_contents(&mut ino)
    }

    pub fn set_len(&mut self, path: &str, len: u64) -> Result<(), CofferError> {
        let mut ino = self.file(path)?;
        if len > MAX_SIZE {
            return Err(CofferError::InvalidPath(path.to_string()));
        }
        if len == ino.size() {
            return Ok(());
        }
        if len == 0 {
            if let Some(a) = ino.attr(DATA, "").cloned() {
                self.release(a.runs())?;
            }
            ino.set(Attr::resident(DATA, "", Vec::new()));
            if let Some(si) = ino.standard_info_mut() {
                let flags = r32(si, 32)? & !STORAGE;
                put(si, 32, &flags.to_le_bytes());
            }
            return self.store_contents(&mut ino);
        }
        if self.fits_in_record(&ino, len) {
            if let Some(v) = ino.attr_mut(DATA, "").and_then(Attr::value_mut) {
                v.resize(len as usize, 0);
            }
            return self.store_contents(&mut ino);
        }
        let mut n = self.plain_contents(&mut ino, len)?;
        let tail = runs::truncate(&mut n.runs, stream::clusters_of(len, self.cs));
        self.release(&tail)?;
        n.init = n.init.min(len);
        n.size = len;
        self.set_plain(&mut ino, n);
        self.store_contents(&mut ino)
    }

    /// The $FILE_NAMEs that make up the directory entry `value`: a long name
    /// goes together with the 8.3 one made for it.
    fn names_for(ino: &Inode, value: &[u8]) -> Result<Vec<Vec<u8>>, CofferError> {
        let same = |n: &&[u8]| n.get(..8) == value.get(..8);
        let own = ino
            .names()
            .filter(same)
            .find(|n| n.get(64..) == value.get(64..))
            .ok_or_else(|| corrupted("the file does not have this name"))?;
        let mut out = vec![own.to_vec()];
        let pair = match own.get(NAMESPACE) {
            Some(1) => Some(2),
            Some(2) => Some(1),
            _ => None,
        };
        out.extend(
            ino.names()
                .filter(same)
                .find(|n| pair.is_some() && n.get(NAMESPACE).copied() == pair)
                .map(<[u8]>::to_vec),
        );
        Ok(out)
    }

    /// Entry of an existing path in its directory, and the file.
    fn existing(&mut self, path: &str) -> Result<(Inode, Entry, Inode), CofferError> {
        let missing = || CofferError::NotFound(path.to_string());
        let (parent, name) = split_parent(path)?;
        let dir = self.resolve(&parent)?;
        if !dir.is_dir() {
            return Err(CofferError::NotADirectory(parent));
        }
        let e = self.lookup(&dir, name)?.ok_or_else(missing)?;
        let ino = self.inode_ref(e.reference())?;
        Ok(((*dir).clone(), e, (*ino).clone()))
    }

    pub fn remove(&mut self, path: &str) -> Result<(), CofferError> {
        let (mut dir, e, mut ino) = self.existing(path)?;
        if ino.is_dir() && ino.reparse_tag().is_none() && !self.directory(&ino)?.is_empty()? {
            return Err(CofferError::NotEmpty(path.to_string()));
        }
        for n in Self::names_for(&ino, e.key())? {
            self.unlink(&mut dir, ino.reference(), &n)?;
            ino.attrs
                .retain(|a| a.ty != FILE_NAME || a.value() != Some(&n));
        }
        self.paths.clear();
        if ino.names().next().is_some() {
            // Other hard links remain.
            Self::touch(&mut ino, false);
            self.writer()?.stale.insert(ino.num);
            return self.store(&mut ino);
        }
        self.forget_ids(&ino)?;
        for a in &ino.attrs {
            self.release(a.runs())?;
        }
        self.release(&ino.list_runs)?;
        for (n, h) in &ino.ext {
            self.free_record(*n, h)?;
        }
        self.free_record(ino.num, &ino.hdr)
    }

    /// Removes a file from the volume-wide lists of object ids and links.
    fn forget_ids(&mut self, ino: &Inode) -> Result<(), CofferError> {
        if let Some(id) = ino.attr(OBJECT_ID, "").and_then(Attr::value) {
            let key = slice(id, 0, 16)?.to_vec();
            self.forget_id("$ObjId", "$O", &key)?;
        }
        if ino.attr(REPARSE, "").is_some() {
            let tag = ino.reparse_tag().unwrap_or(0).to_le_bytes();
            let key = [tag.as_slice(), &ino.reference().to_le_bytes()].concat();
            self.forget_id("$Reparse", "$R", &key)?;
        }
        Ok(())
    }

    fn forget_id(&mut self, file: &str, name: &str, key: &[u8]) -> Result<(), CofferError> {
        let extend = self.inode(EXTEND)?;
        let units: Vec<u16> = file.encode_utf16().collect();
        let Some(e) = self.taken(&extend, &units)? else {
            return Ok(());
        };
        let mut list = (*self.inode_ref(e.reference())?).clone();
        if Index::open(self, &list, name)?.find(key)?.is_none() {
            return Ok(());
        }
        index::remove(self, &mut list, name, key)
    }

    /// Whether `dir` is `num` or is inside it.
    fn is_inside(&mut self, dir: &Inode, num: u64) -> Result<bool, CofferError> {
        let mut at = Arc::new(dir.clone());
        for _ in 0..1024 {
            if at.num == num {
                return Ok(true);
            }
            if at.num == ROOT {
                return Ok(false);
            }
            let up = at
                .names()
                .next()
                .and_then(|n| crate::bytes::r64(n, 0).ok())
                .ok_or_else(|| corrupted("directory without a name"))?;
            at = self.inode_ref(up)?;
        }
        Err(corrupted("directories contain each other"))
    }

    pub fn rename(&mut self, from: &str, to: &str) -> Result<(), CofferError> {
        if split_path(from)? == split_path(to)? {
            return self.resolve(from).map(|_| ());
        }
        let (mut old_dir, e, mut ino) = self.existing(from)?;
        let (new_dir, name, _) = self.directory_of(to)?;
        if let Some(there) = self.taken(&new_dir, &name)? {
            // The same entry with other capitals is fine.
            if new_dir.num != old_dir.num || there.key().get(64..) != e.key().get(64..) {
                return Err(CofferError::AlreadyExists(to.to_string()));
            }
        }
        if ino.is_dir() && self.is_inside(&new_dir, ino.num)? {
            return Err(CofferError::InvalidPath(to.to_string()));
        }
        for n in Self::names_for(&ino, e.key())? {
            self.unlink(&mut old_dir, ino.reference(), &n)?;
            ino.attrs
                .retain(|a| a.ty != FILE_NAME || a.value() != Some(&n));
        }
        Self::touch(&mut ino, false);
        let mut value = file_name(new_dir.reference(), &name);
        describe(&mut value, &ino);
        ino.attrs.push(Attr::resident(FILE_NAME, "", value.clone()));
        self.store(&mut ino)?;
        self.paths.clear();
        let mut new_dir = if new_dir.num == old_dir.num {
            old_dir
        } else {
            new_dir
        };
        self.link(&mut new_dir, reference(ino.num, ino.hdr.seq), value)
    }

    /// Brings the sizes and times copied in directories up to date.
    pub fn refresh_directories(&mut self) -> Result<(), CofferError> {
        let mut todo: Vec<u64> = self.writer()?.stale.iter().copied().collect();
        todo.sort_unstable();
        // By directory, so that each one is changed once.
        let mut by_dir: std::collections::BTreeMap<u64, Vec<Vec<u8>>> = Default::default();
        for num in todo {
            if num == ROOT {
                continue; // its own entry (".") is updated by Windows alone
            }
            let ino = self.peek(num)?;
            for n in ino.names() {
                let mut value = n.to_vec();
                describe(&mut value, &ino);
                by_dir
                    .entry(crate::bytes::r64(n, 0)?)
                    .or_default()
                    .push(value);
            }
        }
        for (dir, names) in by_dir {
            let mut dir = (*self.inode_ref(dir)?).clone();
            index::update(self, &mut dir, DIRECTORY, &names)?;
        }
        self.writer()?.stale.clear();
        Ok(())
    }
}

/// Runs of a file made of these clusters.
pub(crate) fn at(lcn: u64, len: u64) -> Vec<Run> {
    vec![Run {
        lcn: Some(lcn),
        len,
    }]
}
