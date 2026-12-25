// SPDX-License-Identifier: GPL-3.0-or-later
#![allow(clippy::unwrap_used, clippy::panic)]
use crate::bytes::{r16, r32};
use crate::check::check;
use crate::core::*;
use crate::{format, ExtFs};
use coffer_vfs::{CofferError, Filesystem, FsKind};
use coffer_volume::{BlockDevice, MemDevice};
use std::collections::BTreeMap;
use std::sync::Arc;

struct Rng(u64);
impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n.max(1)
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        let mut v: Vec<u8> = Vec::with_capacity(n + 8);
        while v.len() < n {
            self.next(1);
            v.extend(self.0.to_le_bytes());
        }
        v.truncate(n);
        v
    }
}

fn new_volume(mib: usize) -> Arc<MemDevice> {
    let dev = Arc::new(MemDevice::new(vec![0xA5; mib << 20]));
    format(dev.clone(), "Prova", 0x1234_5678).unwrap();
    dev
}

fn ok(dev: &Arc<MemDevice>) {
    let bad = check(dev.clone());
    assert!(bad.is_empty(), "{:#?}", &bad[..bad.len().min(20)]);
}

/// Images made by Linux, if this machine has them (see corpus/README.md),
/// and those listed in EXT_IMAGES (separated by ';').
fn linux_images() -> Vec<(String, Arc<MemDevice>)> {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../corpus/out/ext/img");
    let mut all: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| Some(e.ok()?.path()))
        .collect();
    all.sort();
    let more = std::env::var("EXT_IMAGES").unwrap_or_default();
    all.extend(more.split(';').map(Into::into));
    all.into_iter()
        .filter_map(|p| {
            let name = p.file_name()?.to_string_lossy().into_owned();
            Some((name, Arc::new(MemDevice::new(std::fs::read(p).ok()?))))
        })
        .collect()
}

/// The images above that can be written, emptied, and new ones: every
/// combination of format, block size and features at hand.
fn writable_images() -> Vec<(String, Arc<MemDevice>)> {
    let mut v = linux_images();
    v.retain(|(_, d)| ExtFs::open_rw(d.clone()).unwrap().is_writable());
    v
}

#[test]
fn new_volume_is_consistent() {
    for mib in [2, 3, 8, 16, 100, 129, 131, 300, 700] {
        let dev = new_volume(mib);
        ok(&dev);
        let fs = ExtFs::open_rw(dev).unwrap();
        assert!(fs.is_writable() && !fs.was_dirty(), "{mib} MiB");
        assert_eq!(fs.kind(), FsKind::Ext4);
        assert!(fs.list("/").unwrap().is_empty());
        assert!(fs.stats().unwrap().free_bytes.unwrap() > (mib as u64) << 19);
    }
    assert!(format(Arc::new(MemDevice::new(vec![0; 1 << 20])), "", 1).is_err());
}

#[test]
fn linux_volumes_pass_the_same_check() {
    for (name, dev) in linux_images() {
        let fs = ExtFs::open(dev.clone()).unwrap();
        if fs.was_dirty() {
            continue;
        }
        let bad = check(dev);
        assert!(bad.is_empty(), "{name}: {:#?}", &bad[..bad.len().min(20)]);
    }
}

#[test]
fn owner_and_permissions_follow_the_directory() {
    let dev = new_volume(8);
    let fs = ExtFs::open_rw(dev.clone()).unwrap();
    fs.mkdir("/d").unwrap();
    fs.create_file("/d/f").unwrap();
    fs.sync().unwrap();
    let mut c = Core::open(dev, false).unwrap();
    let d = c.resolve("/d").unwrap();
    let f = c.resolve("/d/f").unwrap();
    assert_eq!((d.mode(), f.mode()), (0o40777, 0o100666));
    assert_eq!((r16(&f.raw, 2), r16(&f.raw, 0x18)), (1000, 1000));
}

#[test]
fn capitals_are_different_letters() {
    let dev = new_volume(8);
    let fs = ExtFs::open_rw(dev.clone()).unwrap();
    fs.create_file("/a").unwrap();
    fs.create_file("/A").unwrap();
    assert!(matches!(
        fs.create_file("/a"),
        Err(CofferError::AlreadyExists(_))
    ));
    fs.rename("/a", "/b").unwrap();
    assert!(matches!(
        fs.rename("/b", "/A"),
        Err(CofferError::AlreadyExists(_))
    ));
    assert!(fs
        .create_file(&format!("/{}", "\u{e8}".repeat(128)))
        .is_err());
    fs.create_file(&format!("/{}", "\u{e8}".repeat(127)))
        .unwrap();
    fs.sync().unwrap();
    ok(&dev);
}

#[test]
fn volumes_to_be_checked_are_only_read() {
    let dev = new_volume(64);
    let fs = ExtFs::open_rw(dev.clone()).unwrap();
    fs.create_file("/x").unwrap();
    fs.sync().unwrap();
    let mut sb = vec![0u8; 1024];
    dev.read_at(1024, &mut sb).unwrap();
    // "Replay the journal", as after a crash of Linux.
    let mut c = Core::open(dev.clone(), false).unwrap();
    let v = r32(&sb, 0x60) | 4;
    crate::bytes::w32(&mut c.sb.raw, 0x60, v);
    c.sb.seal();
    dev.write_at(1024, &c.sb.raw).unwrap();
    let fs = ExtFs::open_rw(dev.clone()).unwrap();
    assert!(!fs.is_writable() && fs.was_dirty());
    assert!(matches!(fs.create_file("/y"), Err(CofferError::ReadOnly)));
    assert_eq!(fs.list("/").unwrap().len(), 1);
    // The journal alone says it.
    dev.write_at(1024, &sb).unwrap();
    assert!(ExtFs::open_rw(dev.clone()).unwrap().is_writable());
    let c = Core::open(dev.clone(), false).unwrap();
    let j = c.load(8).unwrap();
    let at = c.runs(&j, 0, 1).unwrap()[0].disk.unwrap();
    dev.write_at(at * 4096 + 0x1F, &[1]).unwrap();
    let fs = ExtFs::open_rw(dev).unwrap();
    assert!(!fs.is_writable() && fs.was_dirty());
}

#[test]
fn holes_take_no_space() {
    let dev = new_volume(8);
    let fs = ExtFs::open_rw(dev.clone()).unwrap();
    fs.create_file("/x").unwrap();
    fs.write("/x", 10, b"abc").unwrap();
    fs.write("/x", 3 << 30, b"end").unwrap();
    assert_eq!(fs.stat("/x").unwrap().size, (3 << 30) + 3);
    let mut b = [9u8; 20];
    fs.read("/x", (3 << 30) - 10, &mut b).unwrap();
    assert_eq!(&b[..13], b"\0\0\0\0\0\0\0\0\0\0end");
    fs.sync().unwrap();
    ok(&dev);
    fs.set_len("/x", 12).unwrap();
    fs.set_len("/x", 4000).unwrap();
    assert_eq!(fs.read("/x", 10, &mut b).unwrap(), 20);
    assert_eq!(&b[..4], b"ab\0\0");
    fs.sync().unwrap();
    ok(&dev);
}

/// Removes everything there is.
fn empty(fs: &dyn Filesystem) {
    let mut dirs = vec![String::new()];
    let mut i = 0;
    while i < dirs.len() {
        let d = dirs[i].clone();
        for e in fs.list(&format!("{d}/")).unwrap() {
            let p = format!("{d}/{}", e.name);
            if e.is_dir {
                dirs.push(p);
            } else {
                fs.remove(&p).unwrap();
            }
        }
        i += 1;
    }
    for d in dirs[1..].iter().rev() {
        fs.remove(d).unwrap();
    }
}

type Model = BTreeMap<String, Option<Vec<u8>>>;

fn compare(fs: &dyn Filesystem, model: &Model) {
    let mut seen = 0;
    let mut dirs = vec!["/".to_string()];
    while let Some(d) = dirs.pop() {
        for e in fs.list(&d).unwrap() {
            let p = format!("{}/{}", d.trim_end_matches('/'), e.name);
            let want = model.get(&p).unwrap_or_else(|| panic!("unexpected {p}"));
            seen += 1;
            match want {
                None => {
                    assert!(e.is_dir, "{p}");
                    dirs.push(p);
                }
                Some(w) => {
                    assert_eq!(e.size, w.len() as u64, "{p}");
                    let mut b = vec![0u8; w.len()];
                    assert_eq!(fs.read(&p, 0, &mut b).unwrap(), w.len());
                    assert!(b == *w, "contents of {p}");
                }
            }
        }
    }
    assert_eq!(seen, model.len());
}

/// Random changes, compared with a model kept in memory.
fn random_changes(dev: Arc<MemDevice>, seed: u64, steps: usize, max: u64) {
    let mut r = Rng(seed);
    let mut fs = ExtFs::open_rw(dev.clone()).unwrap();
    assert!(fs.is_writable());
    let mut model = Model::new();
    empty(&fs);
    let pick = |r: &mut Rng, m: &Model, dir: bool| -> Option<String> {
        let v: Vec<&String> = m
            .iter()
            .filter(|(_, c)| c.is_none() == dir)
            .map(|(k, _)| k)
            .collect();
        (!v.is_empty()).then(|| v[r.next(v.len() as u64) as usize].clone())
    };
    for step in 0..steps {
        let dir = match r.next(3) {
            0 => String::new(),
            _ => pick(&mut r, &model, true).unwrap_or_default(),
        };
        let long = if r.next(6) == 0 { 110 } else { 12 };
        let name = format!(
            "{dir}/{}{}",
            "àé€x".repeat(r.next(long) as usize / 4),
            r.next(5000)
        );
        let depth = dir.matches('/').count();
        match r.next(12) {
            0 if depth < 6 => {
                let got = fs.mkdir(&name);
                match model.contains_key(&name) {
                    true => assert!(matches!(got, Err(CofferError::AlreadyExists(_)))),
                    false => match got {
                        Ok(()) => {
                            model.insert(name, None);
                        }
                        Err(CofferError::NoSpace) => {}
                        Err(e) => panic!("step {step}: {e}"),
                    },
                }
            }
            1..=4 => {
                if model.contains_key(&name) {
                    continue;
                }
                match fs.create_file(&name) {
                    Ok(()) => model.insert(name, Some(Vec::new())),
                    Err(CofferError::NoSpace) => None,
                    Err(e) => panic!("step {step}: {e}"),
                };
            }
            5..=7 => {
                let Some(p) = pick(&mut r, &model, false) else {
                    continue;
                };
                let n = if r.next(2) == 0 {
                    r.next(900)
                } else {
                    r.next(max)
                } as usize;
                let limit = if r.next(2) == 0 { 1000 } else { max };
                let off = r.next(limit) as usize;
                let data = r.bytes(n);
                match fs.write(&p, off as u64, &data) {
                    Ok(()) => {
                        let v = model.get_mut(&p).unwrap().as_mut().unwrap();
                        if n > 0 {
                            v.resize(v.len().max(off + n), 0);
                            v[off..off + n].copy_from_slice(&data);
                        }
                    }
                    Err(CofferError::NoSpace) => {}
                    Err(e) => panic!("step {step}: {e}"),
                }
            }
            8 => {
                let Some(p) = pick(&mut r, &model, false) else {
                    continue;
                };
                let limit = if r.next(2) == 0 { 2000 } else { max };
                let n = r.next(limit);
                match fs.set_len(&p, n) {
                    Ok(()) => model
                        .get_mut(&p)
                        .unwrap()
                        .as_mut()
                        .unwrap()
                        .resize(n as usize, 0),
                    Err(CofferError::NoSpace) => {}
                    Err(e) => panic!("step {step}: {e}"),
                }
            }
            9 => {
                let from_dir = r.next(3) == 0;
                let Some(p) = pick(&mut r, &model, from_dir) else {
                    continue;
                };
                if model.contains_key(&name) {
                    continue;
                }
                let got = fs.rename(&p, &name);
                if name.starts_with(&format!("{p}/")) {
                    assert!(matches!(got, Err(CofferError::InvalidPath(_))));
                    continue;
                }
                match got {
                    Ok(()) => {}
                    Err(CofferError::NoSpace) => continue,
                    Err(e) => panic!("step {step}: {e}"),
                }
                let moved: Vec<String> = model
                    .keys()
                    .filter(|k| **k == p || k.starts_with(&format!("{p}/")))
                    .cloned()
                    .collect();
                for k in moved {
                    let v = model.remove(&k).unwrap();
                    model.insert(format!("{name}{}", &k[p.len()..]), v);
                }
            }
            10 | 11 => {
                let is_dir = r.next(4) == 0;
                let Some(p) = pick(&mut r, &model, is_dir) else {
                    continue;
                };
                let full = model.keys().any(|k| k.starts_with(&format!("{p}/")));
                match fs.remove(&p) {
                    Ok(()) => {
                        assert!(!full);
                        model.remove(&p);
                    }
                    Err(CofferError::NotEmpty(_)) => assert!(full),
                    Err(e) => panic!("step {step}: {e}"),
                }
            }
            _ => {}
        }
        if step % (steps / 6) == steps / 6 - 1 {
            fs.sync().unwrap();
            ok(&dev);
            compare(&fs, &model);
            fs = ExtFs::open_rw(dev.clone()).unwrap();
            assert!(!fs.was_dirty());
        }
    }
    fs.sync().unwrap();
    ok(&dev);
    compare(&fs, &model);
    // Everything removed: all the space comes back.
    let mut all: Vec<&String> = model.keys().collect();
    all.sort_by_key(|k| std::cmp::Reverse(k.matches('/').count()));
    for k in all {
        fs.remove(k).unwrap();
    }
    fs.sync().unwrap();
    ok(&dev);
    assert!(fs.list("/").unwrap().is_empty());
}

#[test]
fn random_small_files() {
    random_changes(new_volume(16), 1, 6000, 5000);
}
#[test]
fn random_large_files() {
    random_changes(new_volume(32), 2, 3000, 400_000);
}
#[test]
fn random_nearly_full() {
    random_changes(new_volume(8), 3, 3000, 900_000);
}
#[test]
fn random_more_seeds() {
    let seeds = std::env::var("EXT_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8);
    for s in 10..10 + seeds {
        random_changes(new_volume(12), s, 1500, 60_000);
    }
}
#[test]
fn random_on_linux_volumes() {
    std::thread::scope(|s| {
        for (i, (name, dev)) in writable_images().into_iter().enumerate() {
            let run = move || {
                random_changes(dev.clone(), 100 + i as u64, 1500, 60_000);
                random_changes(dev, 200 + i as u64, 600, 3_000_000);
            };
            std::thread::Builder::new()
                .name(name)
                .spawn_scoped(s, run)
                .unwrap();
        }
    });
}

#[test]
fn directory_of_many_files() {
    let dev = new_volume(64);
    let fs = ExtFs::open_rw(dev.clone()).unwrap();
    fs.mkdir("/d").unwrap();
    let mut r = Rng(77);
    let mut names: Vec<String> = (0..4000)
        .map(|i| format!("/d/file con nome {i}.jpg"))
        .collect();
    for i in (1..names.len()).rev() {
        names.swap(i, r.next(i as u64 + 1) as usize);
    }
    for n in &names {
        fs.create_file(n).unwrap();
    }
    fs.sync().unwrap();
    ok(&dev);
    assert_eq!(fs.list("/d").unwrap().len(), 4000);
    assert!(fs.stat("/d/file con nome 7.jpg").is_ok());
    for (i, n) in names.iter().rev().enumerate() {
        fs.remove(n).unwrap();
        if i % 1000 == 500 {
            fs.sync().unwrap();
            ok(&dev);
        }
    }
    fs.remove("/d").unwrap();
    fs.sync().unwrap();
    ok(&dev);
}

#[test]
fn very_fragmented_file() {
    let dev = new_volume(24);
    let free = || {
        ExtFs::open(dev.clone())
            .unwrap()
            .stats()
            .unwrap()
            .free_bytes
            .unwrap()
    };
    let fs = ExtFs::open_rw(dev.clone()).unwrap();
    // Fill with one-cluster files, remove every other one.
    fs.mkdir("/x").unwrap();
    let block = vec![7u8; 4096];
    let mut n = 0;
    while fs.create_file(&format!("/x/{n}")).is_ok()
        && fs.write(&format!("/x/{n}"), 0, &block).is_ok()
    {
        n += 1;
    }
    assert!(n > 3000, "{n}");
    for i in (0..n).step_by(2) {
        fs.remove(&format!("/x/{i}")).unwrap();
    }
    fs.sync().unwrap();
    let left = free();
    let data = Rng(5).bytes(left as usize - (1 << 20));
    fs.create_file("/big").unwrap();
    for (i, c) in data.chunks(1 << 20).enumerate() {
        fs.write("/big", (i << 20) as u64, c).unwrap();
    }
    fs.sync().unwrap();
    ok(&dev);
    let mut back = vec![0u8; data.len()];
    let again = ExtFs::open(dev.clone()).unwrap();
    assert_eq!(again.read("/big", 0, &mut back).unwrap(), data.len());
    assert!(back == data);
    fs.rename("/big", "/x/grande").unwrap();
    fs.set_len("/x/grande", 3 << 20).unwrap();
    fs.write("/x/grande", 5000, b"ciao").unwrap();
    fs.sync().unwrap();
    ok(&dev);
    fs.remove("/x/grande").unwrap();
    fs.sync().unwrap();
    ok(&dev);
    assert!(free() >= left, "{} {left}", free());
}

#[test]
fn full_volume() {
    let dev = new_volume(10);
    let fs = ExtFs::open_rw(dev.clone()).unwrap();
    fs.create_file("/x").unwrap();
    let mut n = 0u64;
    while fs.write("/x", n * 4096, &[7; 4096]).is_ok() {
        n += 1;
    }
    let mut i = 0;
    while fs.create_file(&format!("/{i}")).is_ok() {
        i += 1;
    }
    assert_eq!(fs.stats().unwrap().free_bytes, Some(0));
    fs.sync().unwrap();
    ok(&dev);
    fs.remove("/x").unwrap();
    fs.sync().unwrap();
    ok(&dev);
    assert!(fs.stats().unwrap().free_bytes.unwrap() >= n * 4096);
}

/// Fails from the n-th write on.
struct Failing(Arc<MemDevice>, std::sync::atomic::AtomicI64);
impl BlockDevice for Failing {
    fn len(&self) -> u64 {
        self.0.len()
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<(), CofferError> {
        self.0.read_at(off, buf)
    }
    fn write_at(&self, off: u64, d: &[u8]) -> Result<(), CofferError> {
        if self.1.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) <= 0 {
            return Err(CofferError::Io("broken".into()));
        }
        self.0.write_at(off, d)
    }
    fn flush(&self) -> Result<(), CofferError> {
        Ok(())
    }
}

#[test]
fn a_failed_write_is_never_hidden() {
    for n in 0..60 {
        let dev = new_volume(8);
        let bad = Arc::new(Failing(dev.clone(), (n as i64).into()));
        let fs = ExtFs::open_rw(bad).unwrap();
        let mut failed = false;
        for i in 0..8 {
            let p = format!("/f{i}");
            let r = fs
                .create_file(&p)
                .and_then(|()| fs.write(&p, 0, &[1; 9000]));
            assert!(!failed || r.is_err());
            failed |= r.is_err();
        }
        let closed = fs.sync();
        if failed || closed.is_err() {
            // Nothing written, or marked as to be checked.
            let again = ExtFs::open(dev.clone()).unwrap();
            assert!(closed.is_err() || again.was_dirty() || check(dev).is_empty());
        } else {
            ok(&dev);
        }
    }
}

#[test]
fn linux_volumes_can_be_changed() {
    for (name, dev) in writable_images() {
        let fs = ExtFs::open_rw(dev.clone()).unwrap();
        assert!(fs.is_writable(), "{name}");
        fs.mkdir("/new dir").unwrap();
        fs.create_file("/new file").unwrap();
        let mut dirs = vec!["/".to_string()];
        let mut files = Vec::new();
        let mut order = Vec::new();
        while let Some(d) = dirs.pop() {
            for e in fs.list(&d).unwrap() {
                let p = format!("{}/{}", d.trim_end_matches('/'), e.name);
                if e.is_dir {
                    dirs.push(p.clone());
                    order.push(p);
                } else {
                    files.push(p);
                }
            }
        }
        for (i, f) in files.iter().enumerate() {
            match i % 4 {
                0 => fs.remove(f).unwrap(),
                1 => match fs.write(f, 3000, &[9; 3000]) {
                    Ok(()) | Err(CofferError::Unsupported(_)) => {}
                    Err(e) => panic!("{f}: {e}"),
                },
                2 => fs.rename(f, &format!("/new dir/{i} bis")).unwrap(),
                _ => match fs.set_len(f, 10) {
                    Ok(()) | Err(CofferError::Unsupported(_)) => {}
                    Err(e) => panic!("{f}: {e}"),
                },
            }
        }
        fs.sync().unwrap();
        let bad = check(dev.clone());
        assert!(bad.is_empty(), "{name}: {:#?}", &bad[..bad.len().min(20)]);
        // And emptied.
        for d in std::iter::once("/".to_string()).chain(order.clone()) {
            for e in fs.list(&d).unwrap().iter().filter(|e| !e.is_dir) {
                fs.remove(&format!("{}/{}", d.trim_end_matches('/'), e.name))
                    .unwrap();
            }
        }
        order.sort_by_key(|k| std::cmp::Reverse(k.matches('/').count()));
        for d in order {
            fs.remove(&d).unwrap();
        }
        fs.sync().unwrap();
        let bad = check(dev);
        assert!(bad.is_empty(), "{name}: {:#?}", &bad[..bad.len().min(20)]);
    }
}

/// Uses everything of a volume that may be damaged. Only panics, endless
/// loops and huge allocations are mistakes here.
fn use_all(dev: Arc<MemDevice>, r: &mut Rng) {
    let Ok(fs) = ExtFs::open_rw(dev) else { return };
    let mut dirs = vec!["/".to_string()];
    let mut all = Vec::new();
    let mut buf = vec![0u8; 70_000];
    while let Some(d) = dirs.pop() {
        for e in fs.list(&d).unwrap_or_default().iter().take(60) {
            let p = format!("{}/{}", d.trim_end_matches('/'), e.name);
            let _ = fs.stat(&p);
            let _ = fs.read(&p, r.next(e.size.max(1)), &mut buf);
            if e.is_dir && all.len() < 300 {
                dirs.push(p.clone());
            }
            all.push((p, e.is_dir));
        }
    }
    let _ = fs.stats();
    for i in 0..12 {
        let _ = fs.create_file(&format!("/new file {i}"));
        let _ = fs.write(&format!("/new file {i}"), 0, &buf[..i * 5000]);
    }
    for (p, is_dir) in all.iter().take(120) {
        let _ = match r.next(5) {
            0 => fs.remove(p),
            1 => fs.rename(p, &format!("{p}2")),
            2 if *is_dir => fs.mkdir(&format!("{p}/x")),
            3 => fs.set_len(p, r.next(200_000)),
            _ => fs.write(p, r.next(100_000), &buf[..3000]),
        };
    }
    let _ = fs.sync();
}

#[test]
fn damaged_volumes_never_crash() {
    let secs = std::env::var("EXT_FUZZ_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    let dev = new_volume(8);
    {
        let fs = ExtFs::open_rw(dev.clone()).unwrap();
        fs.mkdir("/d").unwrap();
        for i in 0..150 {
            let p = format!("/d/a name that is long enough {i}");
            fs.create_file(&p).unwrap();
            fs.write(&p, 0, &vec![i as u8; i * 40]).unwrap();
        }
        fs.sync().unwrap();
    }
    let mut images = vec![read_back(&dev)];
    images.extend(
        linux_images()
            .iter()
            .filter(|(_, d)| d.len() <= 64 << 20)
            .map(|(_, d)| read_back(d)),
    );
    let start = std::time::Instant::now();
    let threads: Vec<_> = (0..4u64)
        .map(|t| {
            let images = images.clone();
            std::thread::spawn(move || {
                let mut r = Rng(1 + t * 0x9E37_79B9 + secs);
                let mut n = 0u64;
                // Where the metadata is: tables, directories, extent blocks.
                let hot: Vec<Vec<usize>> = images.iter().map(|i| metadata(i)).collect();
                while start.elapsed().as_secs() < secs {
                    // The small image most of the time: copies are quick.
                    let k = if r.next(12) == 0 {
                        r.next(images.len() as u64) as usize
                    } else {
                        0
                    };
                    let mut img = images[k].clone();
                    for _ in 0..=r.next(24) {
                        let (base, len) = match r.next(10) {
                            0 => (1024, 0x180),
                            1 => (r.next(img.len() as u64 - 2048) as usize, 700),
                            _ => (hot[k][r.next(hot[k].len() as u64) as usize], 256),
                        };
                        let at = base + r.next(len) as usize;
                        img[at] = match r.next(4) {
                            0 => 0,
                            1 => 0xFF,
                            2 => img[at] ^ (1 << r.next(8)),
                            _ => r.next(256) as u8,
                        };
                    }
                    if r.next(4) != 0 {
                        repair_checksums(&mut img);
                    }
                    let begin = std::time::Instant::now();
                    use_all(Arc::new(MemDevice::new(img)), &mut r);
                    assert!(begin.elapsed().as_secs() < 20, "too slow");
                    n += 1;
                }
                n
            })
        })
        .collect();
    let n: u64 = threads.into_iter().map(|t| t.join().unwrap()).sum();
    eprintln!("{n} damaged volumes");
    assert!(n > 20);
}

fn read_back(dev: &Arc<MemDevice>) -> Vec<u8> {
    let mut v = vec![0u8; dev.len() as usize];
    dev.read_at(0, &mut v).unwrap();
    v
}

/// Places worth damaging: used inodes, descriptors, blocks of directories
/// and extents (their first 256 bytes).
fn metadata(img: &[u8]) -> Vec<usize> {
    let Ok(c) = Core::open(Arc::new(MemDevice::new(img.to_vec())), false) else {
        return vec![1024];
    };
    let bs = c.sb.bs as usize;
    let mut v = vec![c.sb.desc_block(0) as usize * bs; 20];
    for num in 1..=c.sb.inodes.min(400) {
        let Ok(ino) = c.load(num) else { continue };
        let (n, skip) = c.inode_place(num).unwrap();
        v.push(n as usize * bs + skip);
        if ino.is_dir() && ino.has_blocks() {
            for (at, len) in c.owned(&ino).unwrap() {
                v.extend((0..len.min(8)).map(|i| (at + i) as usize * bs));
            }
        }
    }
    v.retain(|a| a + 256 <= img.len());
    v
}

/// Makes the checksums right again, or damage would stop at them: a volume
/// made on purpose has good ones.
fn repair_checksums(img: &mut [u8]) {
    let mut raw = img[1024..2048].to_vec();
    let c = crate::bytes::crc32c(!0, &raw[..0x3FC]);
    crate::bytes::w32(&mut raw, 0x3FC, c);
    img[1024..2048].copy_from_slice(&raw);
    let dev = Arc::new(MemDevice::new(img.to_vec()));
    let Ok(s) = crate::superblock::Super::parse(raw, img.len() as u64) else {
        return;
    };
    if !s.checksums() {
        return;
    }
    let bs = s.bs as usize;
    for g in 0..s.groups {
        let at = s.desc_block(g / s.descs_per_block()) as usize * bs
            + (g % s.descs_per_block()) as usize * s.desc_size;
        if at + s.desc_size > img.len() {
            return;
        }
        let sum = desc_sum(&s, g, &img[at..at + s.desc_size]);
        img[at + 0x1E..at + 0x20].copy_from_slice(&sum.to_le_bytes());
    }
    let Ok(c) = Core::open(dev, false) else {
        return;
    };
    for num in 1..=c.sb.inodes.min(400) {
        let Ok((n, skip)) = c.inode_place(num) else {
            return;
        };
        let at = n as usize * bs + skip;
        let Some(raw) = img.get(at..at + c.sb.inode_size) else {
            return;
        };
        let mut ino = crate::inode::Inode {
            num,
            raw: raw.to_vec(),
        };
        let (sum, wide) = c.inode_sum(&ino);
        crate::bytes::w16(&mut ino.raw, 0x7C, sum as u16);
        if wide {
            crate::bytes::w16(&mut ino.raw, 0x82, (sum >> 16) as u16);
        }
        img[at..at + ino.raw.len()].copy_from_slice(&ino.raw);
        if ino.is_dir() && ino.has(crate::inode::EXTENTS) {
            for r in c.runs(&ino, 0, 8).unwrap_or_default() {
                for i in 0..r.disk.map_or(0, |_| r.len) {
                    let at = (r.disk.unwrap() + i) as usize * bs;
                    let b = &mut img[at..at + bs];
                    if r16(b, bs - 8) == 12 && b[bs - 5] == 0xDE {
                        crate::dir::seal(b, c.file_seed(&ino));
                    }
                }
            }
        }
    }
}
