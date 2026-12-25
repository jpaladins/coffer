// SPDX-License-Identifier: GPL-3.0-or-later
//! Reads the NTFS volumes made by Windows (corpus/ntfs-reference.ps1) and
//! compares every file with what Windows itself read. Skipped where the
//! volumes have not been generated.
use coffer_volume::MemDevice;
use sha2::{Digest, Sha256};
use std::sync::Arc;

#[test]
fn same_contents_as_windows() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../corpus/out/ntfs");
    for name in ["basic-64m", "hard-128m"] {
        let Ok(img) = std::fs::read(format!("{dir}/img/{name}.img")) else {
            eprintln!("{name}: not generated, skipped");
            continue;
        };
        let json = std::fs::read_to_string(format!("{dir}/{name}.content.json")).unwrap();
        let want: Vec<serde_json::Value> =
            serde_json::from_str(json.trim_start_matches('\u{feff}')).unwrap();
        let fs = coffer_fs::mount(Arc::new(MemDevice::new(img))).unwrap();
        let mut unsupported = Vec::new();
        let mut paths = std::collections::HashSet::new();
        for w in &want {
            let p = w["path"].as_str().unwrap();
            paths.insert(p.to_string());
            let e = fs.stat(p).unwrap_or_else(|e| panic!("{name} {p}: {e}"));
            assert_eq!(e.is_dir, w["dir"].as_bool().unwrap(), "{p}");
            if e.is_dir {
                continue;
            }
            let mut data = vec![0u8; e.size as usize];
            match fs.read(p, 0, &mut data) {
                Ok(n) => assert_eq!(n, data.len(), "{p}"),
                Err(coffer_fs::CofferError::Unsupported(why)) => {
                    unsupported.push(format!("{p}: {why}"));
                    continue;
                }
                Err(e) => panic!("{name} {p}: {e}"),
            }
            let h: String = Sha256::digest(&data)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            assert_eq!(e.size, w["size"].as_u64().unwrap(), "{p}");
            assert_eq!(h, w["sha256"].as_str().unwrap(), "{p}");
            // The same in odd pieces.
            let mut again: Vec<u8> = Vec::new();
            let mut buf = vec![0u8; 77_777];
            while again.len() < data.len() {
                let n = fs.read(p, again.len() as u64, &mut buf).unwrap();
                again.extend(&buf[..n]);
            }
            assert!(again == data, "{p} in pieces");
        }
        let mut dirs = vec![String::new()];
        while let Some(d) = dirs.pop() {
            let at = if d.is_empty() { "/" } else { &d };
            for e in fs.list(at).unwrap() {
                let p = format!("{d}/{}", e.name);
                assert!(
                    paths.contains(&p) || p.starts_with("/System Volume"),
                    "{name}: {p} is not there for Windows"
                );
                if e.is_dir {
                    dirs.push(p);
                }
            }
        }
        eprintln!(
            "{name}: {} entries, unsupported: {unsupported:#?}",
            want.len()
        );
        assert!(unsupported.len() <= 3, "{unsupported:#?}");
    }
}
