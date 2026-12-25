// SPDX-License-Identifier: GPL-3.0-or-later
//! Reads the ext2/3/4 volumes made by Linux (corpus/ext-linux.py) and
//! compares every file with what Linux itself read. Skipped where the
//! volumes have not been generated.
use coffer_fs::{CofferError, Filesystem};
use coffer_volume::MemDevice;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

fn compare(name: &str, fs: &dyn Filesystem, manifest: &Path) {
    let json = std::fs::read_to_string(manifest).unwrap();
    let want: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
    let mut paths = HashSet::new();
    for w in &want {
        let p = w["path"].as_str().unwrap();
        paths.insert(p.to_string());
        let e = fs.stat(p).unwrap_or_else(|e| panic!("{name} {p}: {e}"));
        assert_eq!(e.is_dir, w["dir"].as_bool().unwrap(), "{name} {p}");
        assert_eq!(e.modified, w["mtime"].as_i64(), "{name} {p}");
        if e.is_dir {
            continue;
        }
        let mut data = vec![0u8; e.size as usize];
        let hash = w["sha256"].as_str().unwrap();
        let got = fs.read(p, 0, &mut data);
        if hash == "unsupported" {
            assert!(matches!(got, Err(CofferError::Unsupported(_))), "{p}");
            continue;
        }
        assert_eq!(got.unwrap(), data.len(), "{name} {p}");
        assert_eq!(e.size, w["size"].as_u64().unwrap(), "{name} {p}");
        let h: String = Sha256::digest(&data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(h, hash, "{name} {p}");
        // The same in odd pieces.
        let mut buf = vec![0u8; 77_777];
        for at in (0..data.len()).step_by(777_777) {
            let n = fs.read(p, at as u64, &mut buf).unwrap();
            assert!(n > 0 && data[at..at + n] == buf[..n], "{name} {p} at {at}");
        }
    }
    let mut dirs = vec![String::new()];
    let mut seen = 0;
    while let Some(d) = dirs.pop() {
        for e in fs.list(&format!("{d}/")).unwrap() {
            let p = format!("{d}/{}", e.name);
            assert!(paths.contains(&p), "{name}: {p} is not there for Linux");
            seen += 1;
            if e.is_dir {
                dirs.push(p);
            }
        }
    }
    assert_eq!(seen, want.len(), "{name}");
    eprintln!("{name}: {seen} entries");
}

#[test]
fn same_contents_as_linux() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/out/ext");
    let names: Vec<String> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter_map(|n| Some(n.strip_suffix(".content.json")?.to_string()))
        .collect();
    if names.is_empty() {
        eprintln!("not generated, skipped");
    }
    std::thread::scope(|s| {
        for name in &names {
            let dir = &dir;
            s.spawn(move || {
                let img = std::fs::read(dir.join(format!("img/{name}.img"))).unwrap();
                let fs = coffer_fs::mount(Arc::new(MemDevice::new(img))).unwrap();
                compare(name, fs.as_ref(), &dir.join(format!("{name}.content.json")));
            });
        }
    });
}

/// Volumes written by Coffer and then changed by Linux: `EXT_BACK` lists
/// images with their `.linux.json` beside them (separated by ';').
#[test]
fn reads_back_what_linux_changed() {
    let list = std::env::var("EXT_BACK").unwrap_or_default();
    for p in list.split(';').filter(|p| !p.is_empty()) {
        let fs = coffer_fs::mount_rw(Arc::new(MemDevice::new(std::fs::read(p).unwrap()))).unwrap();
        assert!(fs.is_writable() && !fs.was_dirty(), "{p}");
        compare(p, fs.as_ref(), Path::new(&format!("{p}.linux.json")));
    }
}

/// Copied while Linux was using it: only read, and the user is told.
#[test]
fn unclean_volume_is_only_read() {
    let img = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../corpus/out/ext/img/ext4-unclean.img"
    );
    let Ok(img) = std::fs::read(img) else { return };
    let fs = coffer_fs::mount_rw(Arc::new(MemDevice::new(img))).unwrap();
    assert!(!fs.is_writable() && fs.was_dirty());
    assert!(!fs.list("/").unwrap().is_empty());
}
