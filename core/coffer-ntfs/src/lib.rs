// SPDX-License-Identifier: GPL-3.0-or-later
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! NTFS 3.x: reading, writing and formatting.
//!
//! Written from public documentation of the on-disk format and from volumes
//! made by Windows, which is also the oracle of the tests (chkdsk and a
//! file-by-file comparison); no code comes from other NTFS drivers.
//!
//! Safety of writes: every operation collects its metadata changes in memory
//! ([`core::Core::txn`]) and writes them only when all of it succeeded; file
//! contents go to clusters nothing refers to yet. While the volume is being
//! changed its "dirty" flag is set, so Windows checks it after a crash. A
//! volume whose journal was not closed by Windows is only ever read.

mod boot;
mod bytes;
#[cfg(test)]
mod check;
mod core;
mod format;
mod fs;
mod index;
mod inode;
mod logfile;
mod lznt;
mod record;
mod runs;
mod secure;
mod stream;
#[cfg(test)]
mod tests;
mod upcase;
mod write;

pub use boot::{parse_boot, BootInfo};
pub use format::{format, MIN_VOLUME};
pub use fs::NtfsFs;
