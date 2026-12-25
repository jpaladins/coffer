// SPDX-License-Identifier: GPL-3.0-or-later
//! Little-endian fields with bounds checks, and the "update sequence" that
//! protects multi-sector structures from torn writes.
use coffer_crypto::CofferError;

pub(crate) fn corrupted(what: &str) -> CofferError {
    CofferError::Corrupted(format!("NTFS: {what}"))
}

pub(crate) fn slice(b: &[u8], off: usize, len: usize) -> Result<&[u8], CofferError> {
    off.checked_add(len)
        .and_then(|end| b.get(off..end))
        .ok_or_else(|| corrupted("field outside its structure"))
}

fn array<const N: usize>(b: &[u8], off: usize) -> Result<[u8; N], CofferError> {
    let mut a = [0u8; N];
    a.copy_from_slice(slice(b, off, N)?);
    Ok(a)
}

pub(crate) fn r16(b: &[u8], off: usize) -> Result<u16, CofferError> {
    Ok(u16::from_le_bytes(array(b, off)?))
}
pub(crate) fn r32(b: &[u8], off: usize) -> Result<u32, CofferError> {
    Ok(u32::from_le_bytes(array(b, off)?))
}
pub(crate) fn r64(b: &[u8], off: usize) -> Result<u64, CofferError> {
    Ok(u64::from_le_bytes(array(b, off)?))
}

/// Overwrites a field; ignored if it does not fit (callers size the buffer).
pub(crate) fn put(b: &mut [u8], off: usize, v: &[u8]) {
    if let Some(dst) = b.get_mut(off..off + v.len()) {
        dst.copy_from_slice(v);
    }
}

pub(crate) const fn align8(n: usize) -> usize {
    (n + 7) & !7
}

pub(crate) fn utf16_bytes(name: &[u16]) -> Vec<u8> {
    name.iter().flat_map(|u| u.to_le_bytes()).collect()
}

pub(crate) fn utf16_units(b: &[u8]) -> Vec<u16> {
    b.as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect()
}

/// The update sequence always works on 512-byte strides.
pub(crate) const STRIDE: usize = 512;

/// Checks and undoes the update sequence of a "FILE" or "INDX" block.
/// Returns the sequence number found.
pub(crate) fn unprotect(b: &mut [u8], magic: &[u8; 4]) -> Result<u16, CofferError> {
    if b.get(..4) != Some(magic.as_slice()) {
        return Err(corrupted("bad record signature"));
    }
    let off = usize::from(r16(b, 4)?);
    let count = usize::from(r16(b, 6)?);
    if count != b.len() / STRIDE + 1 || !off.is_multiple_of(2) || off + 2 * count > STRIDE - 2 {
        return Err(corrupted("bad update sequence"));
    }
    let usn = r16(b, off)?;
    for i in 1..count {
        let end = i * STRIDE - 2;
        if r16(b, end)? != usn {
            return Err(corrupted("incomplete record (torn write)"));
        }
        let orig = r16(b, off + 2 * i)?;
        put(b, end, &orig.to_le_bytes());
    }
    Ok(usn)
}

/// Applies the update sequence number that follows `previous`.
pub(crate) fn protect(b: &mut [u8], off: usize, previous: u16) {
    let usn = match previous.wrapping_add(1) {
        0 | 0xFFFF => 1,
        n => n,
    };
    let count = b.len() / STRIDE + 1;
    put(b, 4, &(off as u16).to_le_bytes());
    put(b, 6, &(count as u16).to_le_bytes());
    put(b, off, &usn.to_le_bytes());
    for i in 1..count {
        let end = i * STRIDE - 2;
        let orig = [b[end], b[end + 1]];
        put(b, off + 2 * i, &orig);
        put(b, end, &usn.to_le_bytes());
    }
}

const EPOCH_1601: i64 = 11_644_473_600;

pub(crate) fn now() -> u64 {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    (d.as_secs() + EPOCH_1601 as u64) * 10_000_000 + u64::from(d.subsec_nanos() / 100)
}

pub(crate) fn to_unix(t: u64) -> Option<i64> {
    (t != 0).then(|| (t / 10_000_000) as i64 - EPOCH_1601)
}
