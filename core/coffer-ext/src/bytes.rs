// SPDX-License-Identifier: GPL-3.0-or-later
//! Little-endian fields and checksums. Reading outside the buffer gives 0
//! and writing there does nothing: callers check sizes where it matters.
use coffer_crypto::CofferError;

pub(crate) fn corrupted(what: &str) -> CofferError {
    CofferError::Corrupted(format!("ext: {what}"))
}

pub(crate) fn r16(b: &[u8], o: usize) -> u16 {
    match b.get(o..o + 2) {
        Some(&[x, y]) => u16::from_le_bytes([x, y]),
        _ => 0,
    }
}
pub(crate) fn r32(b: &[u8], o: usize) -> u32 {
    u32::from(r16(b, o)) | u32::from(r16(b, o + 2)) << 16
}
pub(crate) fn put(b: &mut [u8], o: usize, d: &[u8]) {
    debug_assert!(o + d.len() <= b.len());
    if let Some(t) = b.get_mut(o..o + d.len()) {
        t.copy_from_slice(d);
    }
}
pub(crate) fn w16(b: &mut [u8], o: usize, v: u16) {
    put(b, o, &v.to_le_bytes());
}
pub(crate) fn w32(b: &mut [u8], o: usize, v: u32) {
    put(b, o, &v.to_le_bytes());
}

const fn table(poly: u32) -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { c >> 1 ^ poly } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}
static CASTAGNOLI: [u32; 256] = table(0x82F6_3B78);
static ANSI: [u32; 256] = table(0xA001);

/// CRC-32C without the final inversion, as ext4 uses it.
pub(crate) fn crc32c(seed: u32, b: &[u8]) -> u32 {
    b.iter().fold(seed, |c, x| {
        c >> 8 ^ CASTAGNOLI[((c ^ u32::from(*x)) & 0xFF) as usize]
    })
}

pub(crate) fn crc16(seed: u16, b: &[u8]) -> u16 {
    b.iter().fold(u32::from(seed), |c, x| {
        c >> 8 ^ ANSI[((c ^ u32::from(*x)) & 0xFF) as usize]
    }) as u16
}

pub(crate) fn get_bit(b: &[u8], n: u64) -> bool {
    b.get((n / 8) as usize)
        .is_none_or(|x| x >> (n % 8) & 1 != 0)
}

pub(crate) fn set_bits(b: &mut [u8], from: u64, len: u64, on: bool) {
    let mut n = from;
    let end = from + len;
    while n < end {
        let Some(x) = b.get_mut((n / 8) as usize) else {
            return;
        };
        if n.is_multiple_of(8) && end - n >= 8 {
            *x = if on { 0xFF } else { 0 };
            n += 8;
            continue;
        }
        let m = 1u8 << (n % 8);
        *x = if on { *x | m } else { *x & !m };
        n += 1;
    }
}

/// First run of at least `min` clear bits in `from..limit`, cut to `max`.
pub(crate) fn find_clear(
    b: &[u8],
    from: u64,
    limit: u64,
    min: u64,
    max: u64,
) -> Option<(u64, u64)> {
    let mut n = from;
    while n < limit {
        if n.is_multiple_of(8) && b.get((n / 8) as usize) == Some(&0xFF) {
            n += 8;
            continue;
        }
        if get_bit(b, n) {
            n += 1;
            continue;
        }
        let mut len = 1;
        while len < max && n + len < limit && !get_bit(b, n + len) {
            len += 1;
        }
        if len >= min {
            return Some((n, len));
        }
        n += len;
    }
    None
}

pub(crate) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums() {
        // Published check values for "123456789".
        assert_eq!(!crc32c(!0, b"123456789"), 0xE306_9283);
        assert_eq!(crc16(0xFFFF, b"123456789"), 0x4B37);
    }

    #[test]
    fn bits() {
        let mut b = vec![0u8; 8];
        set_bits(&mut b, 3, 20, true);
        assert_eq!(b, [0xF8, 0xFF, 0x7F, 0, 0, 0, 0, 0]);
        assert_eq!(find_clear(&b, 0, 64, 4, 100), Some((23, 41)));
        assert_eq!(find_clear(&b, 0, 64, 1, 2), Some((0, 2)));
        assert_eq!(find_clear(&b, 0, 30, 8, 9), None);
        set_bits(&mut b, 3, 20, false);
        assert_eq!(b, [0; 8]);
    }
}
