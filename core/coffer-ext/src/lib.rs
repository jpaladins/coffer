// SPDX-License-Identifier: GPL-3.0-or-later
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! ext2, ext3 and ext4: reading, writing and formatting (ext4 only).
//!
//! Written from the public documentation of the on-disk format and checked
//! against Linux (e2fsck, and a file-by-file comparison with the kernel);
//! no code comes from Linux or e2fsprogs.
//!
//! Safety of writes: every operation collects its metadata changes in memory
//! ([`core::Core::txn`]) and writes them only when all of it succeeded; file
//! contents go to blocks nothing refers to yet. While the volume is being
//! changed it is not marked "clean", so Linux checks it after a crash. A
//! volume whose journal still has to be replayed is only ever read.

mod alloc;
mod bytes;
#[cfg(test)]
mod check;
mod core;
mod dir;
mod format;
mod fs;
mod inode;
mod map;
mod superblock;
#[cfg(test)]
mod tests;
mod write;

pub use format::{format, MIN_VOLUME};
pub use fs::ExtFs;
pub use superblock::is_ext;
