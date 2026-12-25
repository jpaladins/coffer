// SPDX-License-Identifier: GPL-3.0-or-later
#![allow(clippy::unwrap_used, clippy::panic)]
use crate::check::check;
use crate::core::{Core, EXTEND};
use crate::index;
use crate::record::{build_record, parse_record};
use crate::{format, NtfsFs};
use coffer_vfs::{CofferError, Filesystem};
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
    let bad = check(dev.clone(), true);
    assert!(bad.is_empty(), "{:#?}", &bad[..bad.len().min(20)]);
}

/// Images made by Windows, if this machine has them (see corpus/README.md),
/// and those listed in NTFS_IMAGES (separated by ';').
fn windows_images() -> Vec<(String, Arc<MemDevice>)> {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../corpus/out/ntfs/img");
    let more = std::env::var("NTFS_IMAGES").unwrap_or_default();
    ["basic-64m", "hard-128m"]
        .iter()
        .map(|n| format!("{dir}/{n}.img"))
        .chain(more.split(';').map(str::to_string))
        .filter_map(|p| Some((p.clone(), Arc::new(MemDevice::new(std::fs::read(p).ok()?)))))
        .collect()
}

#[test]
fn new_volume_is_consistent() {
    for mib in [8, 16, 100] {
        let dev = new_volume(mib);
        ok(&dev);
        // Windows reports a volume without these as damaged.
        let mut c = Core::open(dev.clone(), false).unwrap();
        let extend = c.inode(EXTEND).unwrap();
        for name in ["$ObjId", "$Quota", "$Reparse"] {
            let units: Vec<u16> = name.encode_utf16().collect();
            let dir = index::Index::open(&c, &extend, "$I30").unwrap();
            assert!(dir.find_name(&units).unwrap().is_some(), "{name}");
        }
        let fs = NtfsFs::open_rw(dev).unwrap();
        assert!(fs.is_writable() && !fs.was_dirty());
        assert!(fs.list("/").unwrap().is_empty());
    }
    assert!(format(Arc::new(MemDevice::new(vec![0; 4 << 20])), "", 1).is_err());
}

#[test]
fn windows_volumes_pass_the_same_check() {
    for (name, dev) in windows_images() {
        let bad = check(dev, false);
        assert!(bad.is_empty(), "{name}: {:#?}", &bad[..bad.len().min(20)]);
    }
}

#[test]
fn windows_records_survive_a_round_trip() {
    for (name, dev) in windows_images() {
        let c = Core::open(dev, false).unwrap();
        let mut n_read = 0;
        for n in 0..c.records() {
            let mut raw = c.read_record(n).unwrap();
            if raw[..4] != *b"FILE" {
                continue;
            }
            let (h, attrs) = parse_record(&mut raw, c.boot.clusters).unwrap();
            let mut again = build_record(n, &h, &attrs, raw.len());
            let (h2, mut attrs2) = parse_record(&mut again, c.boot.clusters).unwrap();
            for (a, b) in attrs2.iter_mut().zip(&attrs) {
                a.id = b.id;
            }
            assert_eq!(attrs2, attrs, "{name}: record {n}");
            assert_eq!(
                (h2.seq, h2.links, h2.flags, h2.base),
                (h.seq, h.links, h.flags, h.base)
            );
            // As many bytes as Windows needs (its ids and order may differ).
            let used = |r: &[u8]| crate::bytes::r32(r, 24).unwrap();
            assert!(used(&again) <= used(&raw), "{name}: record {n}");
            n_read += 1;
        }
        assert!(n_read > 200);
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
    let mut fs = NtfsFs::open_rw(dev.clone()).unwrap();
    assert!(fs.is_writable());
    let mut model = Model::new();
    let base = fs.list("/").unwrap();
    assert!(base.is_empty());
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
        let long = if r.next(6) == 0 { 200 } else { 12 };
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
            fs = NtfsFs::open_rw(dev.clone()).unwrap();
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
    let seeds = std::env::var("NTFS_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8);
    for s in 10..10 + seeds {
        random_changes(new_volume(12), s, 1500, 60_000);
    }
}

#[test]
fn directory_of_many_files() {
    let dev = new_volume(64);
    let fs = NtfsFs::open_rw(dev.clone()).unwrap();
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
    assert_eq!(
        fs.stat("/D/FILE CON NOME 7.JPG").unwrap().name,
        "file con nome 7.jpg"
    );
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
        NtfsFs::open(dev.clone())
            .unwrap()
            .stats()
            .unwrap()
            .free_bytes
            .unwrap()
    };
    let fs = NtfsFs::open_rw(dev.clone()).unwrap();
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
    let again = NtfsFs::open(dev.clone()).unwrap();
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
fn full_volume_keeps_room_for_windows() {
    let dev = new_volume(10);
    let fs = NtfsFs::open_rw(dev.clone()).unwrap();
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
    let mut c = Core::open(dev.clone(), true).unwrap();
    assert!(c.writer().unwrap().free >= 128);
    // Still possible to make room.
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
        let fs = NtfsFs::open_rw(bad).unwrap();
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
            let again = NtfsFs::open(dev.clone()).unwrap();
            assert!(closed.is_err() || again.was_dirty() || check(dev, false).is_empty());
        } else {
            ok(&dev);
        }
    }
}

#[test]
fn windows_volumes_can_be_changed() {
    for (name, dev) in windows_images() {
        let fs = NtfsFs::open_rw(dev.clone()).unwrap();
        assert!(fs.is_writable(), "{name}");
        // Both add a security descriptor.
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
                2 => fs.rename(f, &format!("{f} bis")).unwrap(),
                _ => match fs.set_len(f, 10) {
                    Ok(()) | Err(CofferError::Unsupported(_)) => {}
                    Err(e) => panic!("{f}: {e}"),
                },
            }
        }
        fs.sync().unwrap();
        let bad = check(dev.clone(), false);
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
        let bad = check(dev, false);
        assert!(bad.is_empty(), "{name}: {:#?}", &bad[..bad.len().min(20)]);
    }
}

/// Uses everything of a volume that may be damaged. Only panics, endless
/// loops and huge allocations are mistakes here.
fn use_all(dev: Arc<MemDevice>, r: &mut Rng) {
    let Ok(fs) = NtfsFs::open_rw(dev) else { return };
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
    let secs = std::env::var("NTFS_FUZZ_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    let dev = new_volume(8);
    {
        let fs = NtfsFs::open_rw(dev.clone()).unwrap();
        fs.mkdir("/d").unwrap();
        for i in 0..150 {
            let p = format!("/d/a name that is long enough {i}");
            fs.create_file(&p).unwrap();
            fs.write(&p, 0, &vec![i as u8; i * 40]).unwrap();
        }
        fs.sync().unwrap();
    }
    let mut images = vec![read_back(&dev)];
    images.extend(windows_images().iter().map(|(_, d)| read_back(d)));
    let start = std::time::Instant::now();
    let threads: Vec<_> = (0..4u64)
        .map(|t| {
            let images = images.clone();
            std::thread::spawn(move || {
                let mut r = Rng(1 + t * 0x9E37_79B9 + secs);
                let mut n = 0u64;
                // Metadata: where records and index blocks are.
                let hot: Vec<Vec<usize>> = images
                    .iter()
                    .map(|i| {
                        (0..i.len() / 1024)
                            .map(|k| k * 1024)
                            .filter(|k| matches!(&i[*k..*k + 4], b"FILE" | b"INDX" | b"RSTR"))
                            .collect()
                    })
                    .collect();
                while start.elapsed().as_secs() < secs {
                    // The small image most of the time: copies are quick.
                    let k = if r.next(12) == 0 {
                        r.next(images.len() as u64) as usize
                    } else {
                        0
                    };
                    let mut img = images[k].clone();
                    for _ in 0..=r.next(24) {
                        let base = match r.next(10) {
                            0 => 0,
                            1 => r.next(img.len() as u64 - 2048) as usize,
                            // System records come first, and matter most.
                            2..=5 => hot[k][r.next(40.min(hot[k].len() as u64)) as usize],
                            _ => hot[k][r.next(hot[k].len() as u64) as usize],
                        };
                        let at = base + r.next(if base == 0 { 90 } else { 700 }) as usize;
                        img[at] = match r.next(4) {
                            0 => 0,
                            1 => 0xFF,
                            2 => img[at] ^ (1 << r.next(8)),
                            _ => r.next(256) as u8,
                        };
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
