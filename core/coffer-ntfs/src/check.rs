// SPDX-License-Identifier: GPL-3.0-or-later
//! Tests only: checks that everything in a volume agrees, like chkdsk.
#![allow(clippy::unwrap_used)]
use crate::bytes::{r16, r32, r64};
use crate::core::*;
use crate::index::{name_of, Index};
use crate::inode::Inode;
use crate::record::*;
use crate::stream;
use crate::upcase::compare;
use coffer_volume::BlockDevice;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

/// Problems found; empty when the volume is consistent. `copies`: also the
/// sizes and times repeated in directories must be right.
pub(crate) fn check(dev: Arc<dyn BlockDevice>, copies: bool) -> Vec<String> {
    let c = match Core::open(dev, false) {
        Ok(c) => c,
        Err(e) => return vec![format!("does not open: {e}")],
    };
    let mut bad = Vec::new();
    if c.was_dirty {
        bad.push("dirty".into());
    }
    let mut files: BTreeMap<u64, Inode> = BTreeMap::new();
    let mut in_use = HashSet::new();
    let mut extensions = HashSet::new();
    for n in 0..c.records() {
        let mut raw = c.read_record(n).unwrap();
        if raw[..4] != *b"FILE" {
            continue;
        }
        let (h, attrs) = match parse_record(&mut raw, c.boot.clusters) {
            Ok(v) => v,
            Err(e) => {
                bad.push(format!("record {n}: {e}"));
                continue;
            }
        };
        if h.flags & IN_USE == 0 {
            continue;
        }
        in_use.insert(n);
        let ids: HashSet<u16> = attrs.iter().map(|a| a.id).collect();
        if ids.len() != attrs.len() || attrs.iter().any(|a| a.id >= r16(&raw, 40).unwrap()) {
            bad.push(format!("record {n}: attribute ids"));
        }
        if !attrs.windows(2).all(|w| w[0].ty <= w[1].ty) {
            bad.push(format!("record {n}: attribute order"));
        }
        if h.base != 0 {
            extensions.insert(n);
            continue;
        }
        match c.load(n) {
            Ok(i) => {
                files.insert(n, i);
            }
            Err(e) => bad.push(format!("record {n}: {e}")),
        }
    }
    for i in files.values() {
        for (n, _) in &i.ext {
            if !extensions.remove(n) {
                bad.push(format!(
                    "record {n} is an extension of nothing or of two files"
                ));
            }
        }
    }
    if !extensions.is_empty() {
        bad.push(format!("lost extension records {extensions:?}"));
    }
    // Clusters: each used once and marked as such.
    let mut used = vec![false; c.boot.clusters as usize];
    for i in files.values() {
        for r in i.attrs.iter().flat_map(|a| a.runs()).chain(&i.list_runs) {
            for k in r.lcn.into_iter().flat_map(|l| l..l + r.len) {
                if std::mem::replace(&mut used[k as usize], true) {
                    bad.push(format!("cluster {k} used twice, by {}", i.num));
                }
            }
        }
    }
    let bits = |a: &Attr| stream::read_all(&c, a, c.cs, 1 << 30).unwrap();
    let is_set = |b: &[u8], n: u64| b[(n / 8) as usize] & (1 << (n % 8)) != 0;
    let map = bits(files[&VOLUME_BITMAP].attr(DATA, "").unwrap());
    let (mut lost, mut unmarked) = (0, 0);
    for (k, u) in used.iter().enumerate() {
        match (is_set(&map, k as u64), u) {
            (true, false) => lost += 1,
            (false, true) => unmarked += 1,
            _ => {}
        }
    }
    if lost + unmarked > 0 {
        bad.push(format!(
            "cluster bitmap: {lost} lost, {unmarked} not marked"
        ));
    }
    let mft_map = bits(files[&MFT].attr(BITMAP, "").unwrap());
    for n in 0..mft_map.len() as u64 * 8 {
        if is_set(&mft_map, n) != in_use.contains(&n) {
            bad.push(format!("record {n}: in use {}", in_use.contains(&n)));
        }
    }
    for n in 0..4 {
        let mut b = vec![0u8; c.boot.record as usize];
        c.dev
            .read_at(c.boot.mirror_lcn * c.cs + n * b.len() as u64, &mut b)
            .unwrap();
        if b != c.read_record(n).unwrap() {
            bad.push(format!("mirror of record {n}"));
        }
    }
    // Descriptors: each block and its copy are the same, padding included.
    let sds = bits(files[&SECURE].attr(DATA, "$SDS").unwrap());
    let used = sds.len() - 0x40000;
    if used < 0x40000 && sds[..used] != sds[0x40000..] {
        bad.push("security descriptors differ from their copy".into());
    }
    check_names(&c, &files, copies, &mut bad);
    bad
}

fn check_names(c: &Core, files: &BTreeMap<u64, Inode>, copies: bool, bad: &mut Vec<String>) {
    // (file, name value without the copied part) from both sides.
    let brief = |n: &[u8]| (n[..8].to_vec(), n[64..].to_vec());
    let mut entries = HashSet::new();
    for d in files.values().filter(|i| i.is_dir()) {
        let list = match Index::open(c, d, "$I30").and_then(|i| {
            i.check_order(&|a, b| {
                compare(&c.upcase, &name_of(a).unwrap(), &name_of(b).unwrap(), true)
                    == Ordering::Less
            })?;
            i.all()
        }) {
            Ok(l) => l,
            Err(e) => {
                bad.push(format!("directory {}: {e}", d.num));
                continue;
            }
        };
        for e in list {
            let n = ref_num(e.reference());
            let Some(f) = files.get(&n).filter(|f| f.reference() == e.reference()) else {
                bad.push(format!("directory {}: entry of missing {n}", d.num));
                continue;
            };
            if r64(e.key(), 0).unwrap() != d.reference() {
                bad.push(format!("directory {}: wrong parent in {n}", d.num));
            }
            entries.insert((n, brief(e.key())));
            if copies && n >= FIRST_USER && r32(f.standard_info().unwrap(), 32).unwrap() & 6 == 0 {
                let mut v = e.key().to_vec();
                crate::write::describe(&mut v, f);
                if v != e.key() {
                    bad.push(format!("directory {}: old copy of {n}", d.num));
                }
            }
        }
    }
    for f in files.values() {
        if f.num < EXTEND + 1 && f.names().any(|n| n[65] != 3) {
            bad.push(format!("{}: wrong kind of system name", f.num));
        }
        let names: Vec<_> = f.names().map(|n| (f.num, brief(n))).collect();
        if usize::from(f.hdr.links) != names.len() {
            bad.push(format!(
                "{}: {} links, {} names",
                f.num,
                f.hdr.links,
                names.len()
            ));
        }
        for n in names {
            if !entries.remove(&n) {
                bad.push(format!("{}: name not in its directory", f.num));
            }
        }
    }
    if !entries.is_empty() {
        bad.push(format!("{} entries without a name", entries.len()));
    }
}
