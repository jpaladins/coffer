// SPDX-License-Identifier: GPL-3.0-or-later
//! Like `mutate`, on a raw volume (no container), changed in place; the
//! manifest is for corpus/ext-linux.py.
//!
//! Usage: raw <volume.img> <manifest.json> [ext4] [blank] [stress]
//! `ext4` formats the volume first, `blank` changes nothing.
use coffer_fs::{format, mount, mount_rw, FsChoice};
use coffer_volume::{BlockDevice, FileDevice};
use std::sync::Arc;

#[path = "common/mod.rs"]
mod common;
use common::{mutate, stress, walk};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().collect();
    let has = |x: &str| a.iter().skip(3).any(|y| y == x);
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open(&a[1], true)?);
    if has("ext4") {
        format(dev.clone(), FsChoice::Ext4, "Coffer", 7)?;
    }
    if !has("blank") {
        let fs = mount_rw(dev.clone())?;
        mutate(fs.as_ref())?;
        if has("stress") {
            stress(fs.as_ref(), dev.len(), 4000)?;
        }
    }
    let fs = mount(dev)?;
    let mut entries = Vec::new();
    walk(fs.as_ref(), "/", &mut entries)?;
    std::fs::write(&a[2], format!("[\n{}\n]\n", entries.join(",\n")))?;
    println!("{}: {}, {} entries", a[1], fs.kind().name(), entries.len());
    Ok(())
}
