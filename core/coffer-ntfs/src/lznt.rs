// SPDX-License-Identifier: GPL-3.0-or-later
//! LZNT1, the compression of NTFS "compressed" files (MS-XCA 2.5).
use crate::bytes::{corrupted, r16, slice};
use coffer_crypto::CofferError;

const CHUNK: usize = 4096;

/// Decompresses one compression unit; what the data does not cover is zero.
pub(crate) fn decompress(src: &[u8], out: &mut [u8]) -> Result<(), CofferError> {
    let bad = || corrupted("bad compressed data");
    out.fill(0);
    let mut pos = 0;
    for chunk in out.chunks_mut(CHUNK) {
        if pos + 2 > src.len() {
            return Ok(());
        }
        let head = r16(src, pos)?;
        if head == 0 {
            return Ok(());
        }
        let len = usize::from(head & 0x0FFF) + 1;
        let data = slice(src, pos + 2, len)?;
        pos += 2 + len;
        if head & 0x8000 == 0 {
            chunk.get_mut(..len).ok_or_else(bad)?.copy_from_slice(data);
            continue;
        }
        let (mut i, mut o) = (0, 0);
        'chunk: while i < data.len() {
            let flags = data[i];
            i += 1;
            for bit in 0..8 {
                if i >= data.len() {
                    break 'chunk;
                }
                if flags & (1 << bit) == 0 {
                    *chunk.get_mut(o).ok_or_else(bad)? = data[i];
                    i += 1;
                    o += 1;
                    continue;
                }
                let t = usize::from(r16(data, i)?);
                i += 2;
                // Bits of the offset grow with the position in the chunk.
                let mut off_bits = 4;
                while (1usize << off_bits) < o {
                    off_bits += 1;
                }
                let len_bits = 16 - off_bits;
                let dist = (t >> len_bits) + 1;
                let n = (t & ((1 << len_bits) - 1)) + 3;
                if dist > o || o + n > chunk.len() {
                    return Err(bad());
                }
                for k in o..o + n {
                    chunk[k] = chunk[k - dist];
                }
                o += n;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn literals_and_matches() {
        // "abcabcabcabc": three literals, then a match of 9 at distance 3.
        let token = ((3u16 - 1) << 12) | (9 - 3);
        let t = token.to_le_bytes();
        let src = [0x05, 0xB0, 0x08, b'a', b'b', b'c', t[0], t[1]];
        let mut out = [9u8; 20];
        decompress(&src, &mut out).unwrap();
        assert_eq!(&out[..13], b"abcabcabcabc\0");
        // A match before the start of the chunk is refused.
        assert!(decompress(&[0x02, 0xB0, 0x01, 0, 0], &mut out).is_err());
        assert!(decompress(&[0xFF, 0xBF, 0x01], &mut out).is_err());
    }
}
