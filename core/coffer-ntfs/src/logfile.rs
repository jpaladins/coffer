// SPDX-License-Identifier: GPL-3.0-or-later
//! Only one question is asked to the NTFS journal: was it closed? If not,
//! Windows still has changes to replay, and writing would conflict with them.
use crate::bytes::{r16, r32, r64};
use crate::record::Attr;
use crate::stream::{self, Source};
use coffer_crypto::CofferError;

const CLEAN: u16 = 2;
const NO_CLIENT: u16 = 0xFFFF;

/// (LSN, closed) of a restart page, None if there is none.
fn restart(p: &[u8]) -> Option<(u64, bool)> {
    if p.get(..4)? != b"RSTR" {
        return None;
    }
    let area = usize::from(r16(p, 24).ok()?);
    let lsn = r64(p, area).ok()?;
    let in_use = r16(p, area + 12).ok()?;
    let flags = r16(p, area + 14).ok()?;
    Some((lsn, in_use == NO_CLIENT || flags & CLEAN != 0))
}

pub(crate) fn is_closed(src: &dyn Source, log: &Attr, cluster: u64) -> Result<bool, CofferError> {
    let mut a = vec![0u8; 512];
    if stream::read(src, log, cluster, 0, &mut a)? < a.len() {
        return Ok(false);
    }
    // Emptied (all 0xFF): Windows starts a new journal at the next mount.
    if a.iter().all(|b| *b == 0xFF) {
        return Ok(true);
    }
    let page = u64::from(r32(&a, 16)?);
    let mut b = vec![0u8; 512];
    let second =
        (512..=65536).contains(&page) && stream::read(src, log, cluster, page, &mut b)? == b.len();
    let pages = [restart(&a), if second { restart(&b) } else { None }];
    Ok(pages
        .iter()
        .flatten()
        .max_by_key(|(lsn, _)| *lsn)
        .is_some_and(|(_, closed)| *closed))
}
