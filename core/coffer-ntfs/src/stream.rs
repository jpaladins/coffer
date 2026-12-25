// SPDX-License-Identifier: GPL-3.0-or-later
//! Reading the contents of an attribute, whatever way it is stored.
use crate::bytes::corrupted;
use crate::lznt;
use crate::record::{Attr, Body, NonResident, COMPRESSED, ENCRYPTED};
use crate::runs::{self, Run};
use coffer_crypto::CofferError;
use coffer_volume::BlockDevice;
use std::sync::Arc;

/// Where bytes come from: the device, or the device with pending changes.
pub(crate) trait Source {
    fn get(&self, off: u64, buf: &mut [u8]) -> Result<(), CofferError>;
}

impl Source for Arc<dyn BlockDevice> {
    fn get(&self, off: u64, buf: &mut [u8]) -> Result<(), CofferError> {
        self.read_at(off, buf)
    }
}

/// Pieces of `[off, off + len)`: (device offset or hole, position, length).
pub(crate) fn extents(
    runs: &[Run],
    cluster: u64,
    off: u64,
    len: usize,
) -> Result<Vec<(Option<u64>, usize, usize)>, CofferError> {
    let mut out = Vec::new();
    let (mut start, mut done) = (0u64, 0usize);
    for r in runs {
        if done == len {
            break;
        }
        let bytes = r.len * cluster;
        let pos = off + done as u64;
        if pos < start + bytes {
            let skip = pos - start;
            let n = ((len - done) as u64).min(bytes - skip) as usize;
            out.push((r.lcn.map(|l| l * cluster + skip), done, n));
            done += n;
        }
        start += bytes;
    }
    if done < len {
        return Err(corrupted("read beyond the allocated clusters"));
    }
    Ok(out)
}

fn read_raw(
    src: &dyn Source,
    runs: &[Run],
    cluster: u64,
    off: u64,
    buf: &mut [u8],
) -> Result<(), CofferError> {
    for (at, pos, n) in extents(runs, cluster, off, buf.len())? {
        match at {
            Some(d) => src.get(d, &mut buf[pos..pos + n])?,
            None => buf[pos..pos + n].fill(0),
        }
    }
    Ok(())
}

fn read_compressed(
    src: &dyn Source,
    n: &NonResident,
    cluster: u64,
    off: u64,
    buf: &mut [u8],
) -> Result<(), CofferError> {
    let unit = cluster << n.unit;
    if unit > 16 << 20 {
        return Err(corrupted("bad compression unit"));
    }
    let mut plain = vec![0u8; unit as usize];
    let mut done = 0;
    while done < buf.len() {
        let pos = off + done as u64;
        let first = pos / unit * unit;
        // Clusters really stored for this unit; holes only at its end.
        let mut stored = 0u64;
        let mut hole = false;
        for (at, _, len) in extents(&n.runs, cluster, first, plain.len())? {
            match at {
                Some(_) if hole => return Err(corrupted("bad compression unit")),
                Some(_) => stored += len as u64,
                None => hole = true,
            }
        }
        if stored == 0 {
            plain.fill(0);
        } else if stored == unit {
            read_raw(src, &n.runs, cluster, first, &mut plain)?;
        } else {
            let mut packed = vec![0u8; stored as usize];
            read_raw(src, &n.runs, cluster, first, &mut packed)?;
            lznt::decompress(&packed, &mut plain)?;
        }
        let skip = (pos - first) as usize;
        let take = (plain.len() - skip).min(buf.len() - done);
        buf[done..done + take].copy_from_slice(&plain[skip..skip + take]);
        done += take;
    }
    Ok(())
}

/// Reads up to `buf.len()` bytes at `off`; fewer only at the end.
pub(crate) fn read(
    src: &dyn Source,
    a: &Attr,
    cluster: u64,
    off: u64,
    buf: &mut [u8],
) -> Result<usize, CofferError> {
    let size = a.size();
    if off >= size || buf.is_empty() {
        return Ok(0);
    }
    // Clamp in u64 before narrowing: usize is 32-bit on armeabi-v7a.
    let want = (buf.len() as u64).min(size - off) as usize;
    let buf = &mut buf[..want];
    match &a.body {
        Body::Resident { value, .. } => {
            buf.copy_from_slice(&value[off as usize..off as usize + want]);
        }
        Body::NonResident(n) => {
            if a.flags & ENCRYPTED != 0 {
                return Err(CofferError::Unsupported(
                    "file encrypted by Windows (EFS)".into(),
                ));
            }
            // Bytes beyond the initialized size read as zero.
            let valid = n.init.saturating_sub(off).min(want as u64) as usize;
            if a.flags & COMPRESSED != 0 && n.unit > 0 {
                read_compressed(src, n, cluster, off, &mut buf[..valid])?;
            } else {
                read_raw(src, &n.runs, cluster, off, &mut buf[..valid])?;
            }
            buf[valid..].fill(0);
        }
    }
    Ok(want)
}

/// Whole contents of a small attribute.
pub(crate) fn read_all(
    src: &dyn Source,
    a: &Attr,
    cluster: u64,
    max: u64,
) -> Result<Vec<u8>, CofferError> {
    if a.size() > max {
        return Err(corrupted("attribute larger than expected"));
    }
    let mut v = vec![0u8; a.size() as usize];
    read(src, a, cluster, 0, &mut v)?;
    Ok(v)
}

pub(crate) fn clusters_of(bytes: u64, cluster: u64) -> u64 {
    bytes.div_ceil(cluster)
}

pub(crate) fn allocated(a: &Attr) -> u64 {
    runs::count(a.runs())
}
