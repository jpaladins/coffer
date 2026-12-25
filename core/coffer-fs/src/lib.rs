// SPDX-License-Identifier: GPL-3.0-or-later
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Mounts the filesystem found inside an opened volume.

pub use coffer_vfs::{CofferError, DirEntry, Filesystem, FsKind, FsStats};
use coffer_volume::BlockDevice;
use std::sync::Arc;

/// Filesystem to create in a new volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsChoice {
    Fat,
    ExFat,
    Ntfs,
    Ext4,
}

/// Formats a new (decrypted) volume. FAT needs at least `MIN_FAT` bytes of
/// container, exFAT `MIN_EXFAT`, NTFS `MIN_NTFS`, ext4 `MIN_EXT4` (checked by the caller against the
/// container size; this checks the volume itself can hold the filesystem).
pub fn format(
    volume: Arc<dyn BlockDevice>,
    fs: FsChoice,
    label: &str,
    serial: u32,
) -> Result<(), CofferError> {
    match fs {
        FsChoice::Fat => coffer_fat::format(volume, label, serial),
        FsChoice::ExFat => coffer_exfat::format(volume.as_ref(), label, serial),
        FsChoice::Ntfs => coffer_ntfs::format(volume, label, serial),
        FsChoice::Ext4 => coffer_ext::format(volume, label, serial),
    }
}

/// Detects the filesystem of `volume` (a decrypted volume) and mounts it
/// read-only.
pub fn mount(volume: Arc<dyn BlockDevice>) -> Result<Box<dyn Filesystem>, CofferError> {
    mount_with(volume, false)
}

/// Mounts for reading and writing (the underlying device must be writable).
pub fn mount_rw(volume: Arc<dyn BlockDevice>) -> Result<Box<dyn Filesystem>, CofferError> {
    mount_with(volume, true)
}

fn has_ext(volume: &dyn BlockDevice) -> Result<bool, CofferError> {
    let mut head = [0u8; 2048];
    if volume.len() < head.len() as u64 {
        return Ok(false);
    }
    volume.read_at(0, &mut head)?;
    Ok(coffer_ext::is_ext(&head))
}

fn mount_with(
    volume: Arc<dyn BlockDevice>,
    writable: bool,
) -> Result<Box<dyn Filesystem>, CofferError> {
    let mut s0 = [0u8; 512];
    volume.read_at(0, &mut s0)?;
    match coffer_vfs::detect(&s0) {
        FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 if writable => {
            Ok(Box::new(coffer_fat::FatFs::open_rw(volume)?))
        }
        FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 => {
            Ok(Box::new(coffer_fat::FatFs::open(volume)?))
        }
        FsKind::ExFat if writable => Ok(Box::new(coffer_exfat::ExFatFs::open_rw(volume)?)),
        FsKind::ExFat => Ok(Box::new(coffer_exfat::ExFatFs::open(volume)?)),
        FsKind::Ntfs if writable => Ok(Box::new(coffer_ntfs::NtfsFs::open_rw(volume)?)),
        FsKind::Ntfs => Ok(Box::new(coffer_ntfs::NtfsFs::open(volume)?)),
        // Not in the first sector: Linux leaves it to whoever starts the PC.
        _ if has_ext(volume.as_ref())? => Ok(if writable {
            Box::new(coffer_ext::ExtFs::open_rw(volume)?)
        } else {
            Box::new(coffer_ext::ExtFs::open(volume)?)
        }),
        _ => Err(CofferError::Corrupted(
            "no FAT, exFAT, NTFS or ext2/3/4 filesystem found in the volume".into(),
        )),
    }
}
