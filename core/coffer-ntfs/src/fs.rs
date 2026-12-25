// SPDX-License-Identifier: GPL-3.0-or-later
//! The [`Filesystem`] interface: paths, listing, reading.
use crate::bytes::{r32, r64, to_unix};
use crate::core::{ref_num, Core, ROOT};
use crate::index::{name_of, Entry, Index};
use crate::inode::Inode;
use crate::record::{DATA, SPARSE};
use crate::stream;
use coffer_vfs::{split_path, CofferError, DirEntry, Filesystem, FsKind, FsStats};
use coffer_volume::BlockDevice;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

const DIRECTORY: &str = "$I30";
const MAX_DEPTH: usize = 255;
/// Name kept only for old 8.3 programs; the same file has a real one.
const DOS_NAME: u8 = 2;

// Reparse tags. Those with this bit stand for something else (links).
const TAG_IS_LINK: u32 = 0x2000_0000;
const TAG_WOF: u32 = 0x8000_0017;
const TAG_DEDUP: u32 = 0x8000_0013;

pub struct NtfsFs {
    core: Mutex<Core>,
    /// Exclusive while writing: file contents are read without the core lock.
    ops: RwLock<()>,
    dev: Arc<dyn BlockDevice>,
    writable: bool,
}

impl NtfsFs {
    pub fn open(dev: Arc<dyn BlockDevice>) -> Result<Self, CofferError> {
        Self::open_with(dev, false)
    }

    /// Opens for writing if that is safe; otherwise (journal to replay,
    /// damaged MFT, old version) the result only reads: see `is_writable`.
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

/// Fails if the contents of the file are somewhere this crate cannot reach.
pub(crate) fn check_contents(ino: &Inode) -> Result<(), CofferError> {
    let away = |what: &str| Err(CofferError::Unsupported(what.into()));
    match ino.reparse_tag() {
        None => Ok(()),
        Some(TAG_WOF) => away("file compressed by Windows (CompactOS)"),
        Some(TAG_DEDUP) => away("deduplicated file"),
        Some(t) if t & TAG_IS_LINK != 0 => away("link to another file"),
        // Files kept online: here there may be only a placeholder.
        Some(_) if ino.attr(DATA, "").is_some_and(|a| a.flags & SPARSE != 0) => {
            away("file not stored in this volume")
        }
        Some(_) => Ok(()),
    }
}

impl Core {
    pub fn directory<'a>(&'a self, ino: &'a Inode) -> Result<Index<'a>, CofferError> {
        Index::open(self, ino, DIRECTORY)
    }

    /// Entry `name` of a directory, without the filesystem's own files.
    pub fn lookup(&self, dir: &Inode, name: &str) -> Result<Option<Entry>, CofferError> {
        if dir.reparse_tag().is_some() {
            return Ok(None);
        }
        let units: Vec<u16> = name.encode_utf16().collect();
        Ok(self
            .directory(dir)?
            .find_name(&units)?
            .filter(|e| !Self::is_system(ref_num(e.reference()))))
    }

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
            let parent = std::mem::take(&mut walked);
            walked = format!("{parent}/{part}");
            if let Some(n) = self.paths.get(&walked) {
                let n = *n;
                ino = self.inode(n)?;
                continue;
            }
            let e = self
                .lookup(&ino, part)?
                .ok_or_else(|| CofferError::NotFound(walked.clone()))?;
            ino = self.inode_ref(e.reference())?;
            self.remember_path(&walked, ino.num);
        }
        Ok(ino)
    }
}

fn entry(name: String, ino: &Inode) -> DirEntry {
    let modified = ino
        .standard_info()
        .and_then(|s| r64(s, 8).ok())
        .and_then(to_unix);
    DirEntry {
        name,
        is_dir: ino.is_dir(),
        size: if ino.is_dir() { 0 } else { ino.size() },
        modified,
    }
}

impl Filesystem for NtfsFs {
    fn kind(&self) -> FsKind {
        FsKind::Ntfs
    }

    fn stat(&self, path: &str) -> Result<DirEntry, CofferError> {
        let _ops = self.ops.read().unwrap_or_else(|p| p.into_inner());
        let mut c = self.core();
        let ino = c.resolve(path)?;
        let asked = split_path(path)?.last().copied().unwrap_or("").to_string();
        // The name as it is stored, which may differ in case.
        let name = ino
            .names()
            .filter_map(|n| name_of(n).ok())
            .map(|n| String::from_utf16_lossy(&n))
            .find(|n| coffer_vfs::names_equal(n, &asked))
            .unwrap_or(asked);
        Ok(entry(name, &ino))
    }

    fn list(&self, path: &str) -> Result<Vec<DirEntry>, CofferError> {
        let _ops = self.ops.read().unwrap_or_else(|p| p.into_inner());
        let mut c = self.core();
        let dir = c.resolve(path)?;
        if !dir.is_dir() {
            return Err(CofferError::NotADirectory(path.to_string()));
        }
        if dir.reparse_tag().is_some() {
            return Ok(Vec::new()); // a link: its files are elsewhere
        }
        let mut entries = c.directory(&dir)?.all()?;
        entries.retain(|e| {
            !Core::is_system(ref_num(e.reference())) && e.key().get(65) != Some(&DOS_NAME)
        });
        // Sizes come from the files themselves: copies in directories may be
        // old. In MFT order, to read it from start to end.
        entries.sort_by_key(|e| ref_num(e.reference()));
        let mut out = Vec::with_capacity(entries.len());
        for e in &entries {
            let name = String::from_utf16_lossy(&name_of(e.key())?);
            out.push(match c.peek(ref_num(e.reference())) {
                Ok(ino) => entry(name, &ino),
                // Still shown, with what the directory knows about it.
                Err(_) => DirEntry {
                    name,
                    is_dir: r32(e.key(), 56)? & 0x1000_0000 != 0,
                    size: r64(e.key(), 48)?,
                    modified: to_unix(r64(e.key(), 16)?),
                },
            });
        }
        Ok(out)
    }

    fn read(&self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, CofferError> {
        let _ops = self.ops.read().unwrap_or_else(|p| p.into_inner());
        let (ino, cs) = {
            let mut c = self.core();
            (c.resolve(path)?, c.cs)
        };
        if ino.is_dir() {
            return Err(CofferError::IsADirectory(path.to_string()));
        }
        check_contents(&ino)?;
        match ino.attr(DATA, "") {
            Some(a) => stream::read(&self.dev, a, cs, offset, buf),
            None => Ok(0),
        }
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
        self.change(Core::refresh_directories)?;
        let _ops = self.ops.write().unwrap_or_else(|p| p.into_inner());
        self.core().finish()
    }

    fn stats(&self) -> Result<FsStats, CofferError> {
        let _ops = self.ops.read().unwrap_or_else(|p| p.into_inner());
        let c = self.core();
        Ok(FsStats {
            total_bytes: c.boot.clusters * c.cs,
            free_bytes: Some(c.free_clusters()? * c.cs),
            cluster_size: c.boot.cluster,
        })
    }
}
