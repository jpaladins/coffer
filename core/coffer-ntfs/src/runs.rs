// SPDX-License-Identifier: GPL-3.0-or-later
//! Cluster runs ("mapping pairs") of non-resident attributes.
use crate::bytes::corrupted;
use coffer_crypto::CofferError;

/// Windows numbers clusters with 32 bits.
pub(crate) const MAX_LCN: u64 = 0xFFFF_FFFE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Run {
    /// None: a hole, which reads as zeros.
    pub lcn: Option<u64>,
    pub len: u64,
}

fn signed(b: &[u8]) -> i64 {
    let mut a = [if b.last().is_some_and(|x| x & 0x80 != 0) {
        0xFF
    } else {
        0
    }; 8];
    a[..b.len()].copy_from_slice(b);
    i64::from_le_bytes(a)
}

pub(crate) fn decode(b: &[u8], clusters: u64) -> Result<Vec<Run>, CofferError> {
    let bad = || corrupted("bad cluster runs");
    let mut out = Vec::new();
    let mut pos = 0;
    let mut lcn = 0i64;
    let mut total = 0u64;
    loop {
        let h = *b.get(pos).ok_or_else(bad)?;
        pos += 1;
        if h == 0 {
            return Ok(out);
        }
        let (n, o) = (usize::from(h & 15), usize::from(h >> 4));
        if n == 0 || n > 8 || o > 8 {
            return Err(bad());
        }
        let len = signed(b.get(pos..pos + n).ok_or_else(bad)?);
        pos += n;
        if len <= 0 {
            return Err(bad());
        }
        let len = len as u64;
        total = total
            .checked_add(len)
            .filter(|t| *t <= i64::MAX as u64 / (2 << 20))
            .ok_or_else(bad)?;
        let at = if o == 0 {
            None
        } else {
            lcn = lcn
                .checked_add(signed(b.get(pos..pos + o).ok_or_else(bad)?))
                .ok_or_else(bad)?;
            let l = u64::try_from(lcn).map_err(|_| bad())?;
            if l.checked_add(len).is_none_or(|e| e > clusters) {
                return Err(bad());
            }
            Some(l)
        };
        pos += o;
        out.push(Run { lcn: at, len });
    }
}

/// Fewest bytes that keep the sign of `v`.
fn signed_bytes(v: i64) -> usize {
    (1..8)
        .find(|n| {
            let shift = 64 - 8 * n;
            (v << shift) >> shift == v
        })
        .unwrap_or(8)
}

/// Bytes `r` takes after a run at cluster `prev`.
pub(crate) fn encoded_len(prev: u64, r: &Run) -> usize {
    let at = r.lcn.map_or(0, |l| signed_bytes(l as i64 - prev as i64));
    1 + signed_bytes(r.len as i64) + at
}

pub(crate) fn encode(runs: &[Run]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut prev = 0i64;
    for r in runs {
        let len = r.len as i64;
        let n = signed_bytes(len);
        match r.lcn {
            None => {
                out.push(n as u8);
                out.extend(&len.to_le_bytes()[..n]);
            }
            Some(l) => {
                let d = l as i64 - prev;
                let o = signed_bytes(d);
                out.push(((o << 4) | n) as u8);
                out.extend(&len.to_le_bytes()[..n]);
                out.extend(&d.to_le_bytes()[..o]);
                prev = l as i64;
            }
        }
    }
    out.push(0);
    out
}

pub(crate) fn count(runs: &[Run]) -> u64 {
    runs.iter().map(|r| r.len).sum()
}

/// Appends a run, joining it to the last one when contiguous.
pub(crate) fn push(runs: &mut Vec<Run>, r: Run) {
    if let Some(last) = runs.last_mut() {
        let joins = match (last.lcn, r.lcn) {
            (Some(a), Some(b)) => a + last.len == b,
            (None, None) => true,
            _ => false,
        };
        if joins {
            last.len += r.len;
            return;
        }
    }
    runs.push(r);
}

/// Keeps the first `keep` clusters and returns the rest.
pub(crate) fn truncate(runs: &mut Vec<Run>, keep: u64) -> Vec<Run> {
    let mut left = keep;
    let mut tail = Vec::new();
    let mut head = Vec::new();
    for r in runs.drain(..) {
        let k = r.len.min(left);
        left -= k;
        if k > 0 {
            head.push(Run { lcn: r.lcn, len: k });
        }
        if k < r.len {
            tail.push(Run {
                lcn: r.lcn.map(|l| l + k),
                len: r.len - k,
            });
        }
    }
    *runs = head;
    tail
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_limits() {
        let runs = vec![
            Run {
                lcn: Some(1344),
                len: 64,
            },
            Run {
                lcn: Some(3),
                len: 127,
            },
            Run {
                lcn: None,
                len: 128,
            },
            Run {
                lcn: Some(1 << 30),
                len: 40000,
            },
            Run {
                lcn: Some(5),
                len: 1,
            },
        ];
        let e = encode(&runs);
        assert_eq!(decode(&e, 1 << 31).unwrap(), runs);
        assert!(decode(&e, 1 << 30).is_err()); // beyond the volume
        assert!(decode(&e[..e.len() - 1], 1 << 31).is_err()); // no terminator
        assert!(decode(&[0x11, 0x00, 0x05, 0], 100).is_err()); // empty run
        assert!(decode(&[0x11, 0x01, 0xFF, 0], 100).is_err()); // negative cluster
        assert_eq!(decode(&[0], 1).unwrap(), vec![]);
    }

    #[test]
    fn truncate_splits_a_run() {
        let mut r = vec![
            Run {
                lcn: Some(10),
                len: 5,
            },
            Run {
                lcn: Some(100),
                len: 5,
            },
        ];
        assert_eq!(
            truncate(&mut r, 7),
            vec![Run {
                lcn: Some(102),
                len: 3
            }]
        );
        assert_eq!(count(&r), 7);
        push(
            &mut r,
            Run {
                lcn: Some(102),
                len: 3,
            },
        );
        assert_eq!(r.len(), 2);
    }
}
