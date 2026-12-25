// SPDX-License-Identifier: GPL-3.0-or-later
//! The [`Filesystem`] interface: paths, listing, reading.
use crate::core::Core;
use crate::dir::{Entry, TYPE_DIR};
use crate::inode::{Inode, ENCRYPTED, INLINE, MAP, ROOT};
use coffer_vfs::{split_path, CofferError, DirEntry, Filesystem, FsKind, FsStats};
use coffer_volume::BlockDevice;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

const MAX_DEPTH: usize = 255;
/// Where e2fsck puts what it finds: made with every volume, of no interest
/// while it is empty.
const LOST_FOUND: &[u8] = b"lost+found";

pub struct ExtFs {
    core: Mutex<Core>,
    /// Exclusive while writing: file contents are read without the core lock.
    ops: RwLock<()>,
    dev: Arc<dyn BlockDevice>,
    writable: bool,
}

impl ExtFs {
    pub fn open(dev: Arc<dyn BlockDevice>) -> Result<Self, CofferError> {
        Self::open_with(dev, false)
    }

    /// Opens for writing if that is safe; otherwise (journal to replay,
    /// errors found by Linux, features not known here) the result only
    /// reads: see `is_writable`.
    pub fn open_rw(dev: Arc<dyn BlockDevice>) -> Result<Self, CofferError> {
        Self::open_with(dev, true)
    }

    fn open_with(dev: Arc<dyn BlockDevice>, writable: bool) -> Result<Self, CofferError> {
        let core = Core::open(dev.clone(), writable)?;
        Ok(Self {
            writable: core.writer.is_some(),
            core: Mutex::new(core),
            ops: RwLock::new(()),
            dev,
        })
    }

    fn core(&self) -> MutexGuard<'_, Core> {
        self.core.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn change<T>(
        &self,
        f: impl FnOnce(&mut Core) -> Result<T, CofferError>,
    ) -> Result<T, CofferError> {
        let _ops = self.ops.write().unwrap_or_else(|p| p.into_inner());
        self.core().txn(f)
    }
}

/// Fails if this is not a file with contents of its own.
pub(crate) fn check_contents(ino: &Inode) -> Result<(), CofferError> {
    let away = |what: &str| Err(CofferError::Unsupported(what.into()));
    if ino.is_link() {
        return away("link to another file");
    }
    if !ino.is_file() {
        return away("not a file with contents (device or channel)");
    }
    if ino.has(ENCRYPTED) {
        return away("file encrypted by Linux (fscrypt)");
    }
    Ok(())
}

impl Core {
    pub fn resolve(&mut self, path: &str) -> Result<Arc<Inode>, CofferError> {
        if let Some(n) = self.paths.get(path) {
            let n = *n;
            return self.inode(n);
        }
        let parts = split_path(path)?;
        if parts.len() > MAX_DEPTH {
            return Err(CofferError::InvalidPath(format!(
                "{path}: deeper than {MAX_DEPTH}"
            )));
        }
        let mut ino = self.inode(ROOT)?;
        let mut walked = String::new();
        for part in parts {
            if !ino.is_dir() {
                return Err(CofferError::NotADirectory(walked));
            }
            walked = format!("{walked}/{part}");
            let known = self.paths.get(&walked).copied();
            let num = match known {
                Some(n) => n,
                None => {
                    let found = self.lookup(&ino, part)?;
                    found
                        .ok_or_else(|| CofferError::NotFound(walked.clone()))?
                        .1
                }
            };
            ino = self.inode(num)?;
            self.remember_path(&walked, num);
        }
        Ok(ino)
    }

    /// The files of `list`, in the same order; read in the order they are
    /// stored in, several at a time.
    fn load_all(&self, list: &[Entry]) -> Vec<Option<Arc<Inode>>> {
        let mut order: Vec<usize> = (0..list.len()).collect();
        order.sort_by_key(|i| list[*i].ino);
        let mut out = vec![None; list.len()];
        let mut last: Option<(u64, Vec<u8>)> = None;
        for i in order {
            let num = list[i].ino;
            out[i] = self.cached(num).or_else(|| {
                let (n, skip) = self.inode_place(num).ok()?;
                if last.as_ref().is_none_or(|l| l.0 != n) {
                    last = Some((n, self.block(n).ok()?));
                }
                let raw = last.as_ref()?.1.get(skip..skip + self.sb.inode_size)?;
                self.parse_inode(num, raw).ok().map(Arc::new)
            });
        }
        out
    }
}

fn entry(name: &[u8], ino: &Inode) -> DirEntry {
    DirEntry {
        name: String::from_utf8_lossy(name).into_owned(),
        is_dir: ino.is_dir(),
        size: if ino.is_file() { ino.size() } else { 0 },
        modified: Some(ino.modified()),
    }
}

impl Filesystem for ExtFs {
    fn kind(&self) -> FsKind {
        self.core().sb.kind()
    }

    fn stat(&self, path: &str) -> Result<DirEntry, CofferError> {
        let _ops = self.ops.read().unwrap_or_else(|p| p.into_inner());
        let ino = self.core().resolve(path)?;
        let name = split_path(path)?.last().copied().unwrap_or("");
        Ok(entry(name.as_bytes(), &ino))
    }

    fn list(&self, path: &str) -> Result<Vec<DirEntry>, CofferError> {
        let _ops = self.ops.read().unwrap_or_else(|p| p.into_inner());
        let mut c = self.core();
        let dir = c.resolve(path)?;
        if !dir.is_dir() {
            return Err(CofferError::NotADirectory(path.to_string()));
        }
        let mut list = c.entries(&dir)?;
        if dir.num == ROOT {
            if let Some(i) = list.iter().position(|e| e.name == LOST_FOUND) {
                let d = c.load(list[i].ino);
                if d.is_ok_and(|d| d.is_dir() && c.entries(&d).is_ok_and(|e| e.is_empty())) {
                    list.remove(i);
                }
            }
        }
        let files = c.load_all(&list);
        Ok(list
            .iter()
            .zip(files)
            .map(|(e, ino)| match ino {
                Some(ino) => entry(&e.name, &ino),
                // Still shown, with what the directory knows about it.
                None => DirEntry {
                    name: String::from_utf8_lossy(&e.name).into_owned(),
                    is_dir: e.kind == TYPE_DIR,
                    size: 0,
                    modified: None,
                },
            })
            .collect())
    }

    fn read(&self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, CofferError> {
        let _ops = self.ops.read().unwrap_or_else(|p| p.into_inner());
        let (runs, bs, len) = {
            let mut c = self.core();
            let ino = c.resolve(path)?;
            if ino.is_dir() {
                return Err(CofferError::IsADirectory(path.to_string()));
            }
            check_contents(&ino)?;
            let len = ino.size().saturating_sub(offset).min(buf.len() as u64) as usize;
            if len == 0 {
                return Ok(0);
            }
            if ino.has(INLINE) {
                buf[..len].fill(0);
                let mut all = ino.map()[..(ino.size() as usize).min(MAP.len())].to_vec();
                all.extend(ino.inline_rest());
                if let Some(d) = all.get(offset as usize..) {
                    let n = d.len().min(len);
                    buf[..n].copy_from_slice(&d[..n]);
                }
                return Ok(len);
            }
            let bs = c.sb.bs;
            let first = offset / bs;
            let last = (offset + len as u64).div_ceil(bs);
            (c.runs(&ino, first, last - first)?, bs, len)
        };
        let end = offset + len as u64;
        for r in runs {
            let start = r.at * bs;
            let (from, to) = (offset.max(start), end.min((r.at + r.len) * bs));
            let part = &mut buf[(from - offset) as usize..(to - offset) as usize];
            match r.disk.filter(|_| !r.unwritten) {
                Some(d) => self.dev.read_at(d * bs + (from - start), part)?,
                None => part.fill(0),
            }
        }
        Ok(len)
    }

    fn is_writable(&self) -> bool {
        self.writable
    }

    fn was_dirty(&self) -> bool {
        self.core().was_dirty
    }

    fn create_file(&self, path: &str) -> Result<(), CofferError> {
        self.change(|c| c.create(path, false))
    }

    fn mkdir(&self, path: &str) -> Result<(), CofferError> {
        self.change(|c| c.create(path, true))
    }

    fn write(&self, path: &str, offset: u64, data: &[u8]) -> Result<(), CofferError> {
        self.change(|c| c.write(path, offset, data))
    }

    fn set_len(&self, path: &str, len: u64) -> Result<(), CofferError> {
        self.change(|c| c.set_len(path, len))
    }

    fn remove(&self, path: &str) -> Result<(), CofferError> {
        self.change(|c| c.remove(path))
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), CofferError> {
        self.change(|c| c.rename(from, to))
    }

    fn sync(&self) -> Result<(), CofferError> {
        if !self.writable {
            return Ok(());
        }
        let _ops = self.ops.write().unwrap_or_else(|p| p.into_inner());
        self.core().finish()
    }

    fn stats(&self) -> Result<FsStats, CofferError> {
        let _ops = self.ops.read().unwrap_or_else(|p| p.into_inner());
        let c = self.core();
        let free = c.free_blocks().saturating_sub(c.sb.reserved());
        Ok(FsStats {
            total_bytes: c.sb.blocks * c.sb.bs,
            free_bytes: Some(free * c.sb.bs),
            cluster_size: c.sb.bs as u32,
        })
    }
}
