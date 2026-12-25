// SPDX-License-Identifier: GPL-3.0-or-later
//! Security descriptors. Files refer by number to one kept in $Secure; a new
//! file gets what its directory passes on, as Windows does.
use crate::bytes::{corrupted, put, r16, r32, r64, slice};
use crate::core::{Core, SECURE};
use crate::index::{self, Entry, Index};
use crate::inode::Inode;
use crate::record::{Attr, DATA, SECURITY};
use crate::stream;
use coffer_crypto::CofferError;

const SDS: &str = "$SDS";
const SII: &str = "$SII";
const SDH: &str = "$SDH";
/// $SDS is made of blocks of this size, each followed by a copy of itself.
const BLOCK: u64 = 0x40000;
const HEADER: usize = 20;
const FIRST_ID: u32 = 0x100;
const MAX_LEN: u64 = 0x10000;

// ACE flags.
const TO_FILES: u8 = 1;
const TO_DIRS: u8 = 2;
const NO_FURTHER: u8 = 4;
const ONLY_INHERIT: u8 = 8;

/// Full control to Everyone: root directory of a volume made by Windows.
pub(crate) const EVERYONE: &[u8] = &[
    1, 0, 4, 0x80, 0x30, 0, 0, 0, 0x40, 0, 0, 0, 0, 0, 0, 0, 0x14, 0, 0, 0, //
    2, 0, 0x1C, 0, 1, 0, 0, 0, //
    0, 3, 0x14, 0, 0xFF, 1, 0x1F, 0, 1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, //
    1, 2, 0, 0, 0, 0, 0, 5, 0x20, 0, 0, 0, 0x20, 2, 0, 0, //
    1, 2, 0, 0, 0, 0, 0, 5, 0x20, 0, 0, 0, 0x20, 2, 0, 0,
];

/// Descriptor of the filesystem's own files: `rights` to the system and to
/// administrators, who also own them.
pub(crate) fn system_descriptor(rights: u32) -> Vec<u8> {
    let system = [1u8, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];
    let admins = [1u8, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 0x20, 2, 0, 0];
    let aces = [ace(0, 0, rights, &system), ace(0, 0, rights, &admins)];
    build(&admins, &admins, &aces)
}

fn ace(kind: u8, flags: u8, rights: u32, sid: &[u8]) -> Vec<u8> {
    let mut a = vec![kind, flags];
    a.extend(((8 + sid.len()) as u16).to_le_bytes());
    a.extend(rights.to_le_bytes());
    a.extend(sid);
    a
}

fn build(owner: &[u8], group: &[u8], aces: &[Vec<u8>]) -> Vec<u8> {
    let acl: usize = 8 + aces.iter().map(Vec::len).sum::<usize>();
    let mut b = vec![0u8; HEADER];
    put(&mut b, 0, &[1, 0, 4, 0x80]);
    put(&mut b, 4, &((HEADER + acl) as u32).to_le_bytes());
    put(
        &mut b,
        8,
        &((HEADER + acl + owner.len()) as u32).to_le_bytes(),
    );
    put(&mut b, 16, &(HEADER as u32).to_le_bytes());
    b.extend([2, 0]);
    b.extend((acl as u16).to_le_bytes());
    b.extend((aces.len() as u32).to_le_bytes());
    b.extend(aces.iter().flatten());
    b.extend(owner);
    b.extend(group);
    b
}

fn sid(b: &[u8], off: usize) -> Result<&[u8], CofferError> {
    let n = usize::from(*b.get(off + 1).unwrap_or(&0xFF));
    if off == 0 || n > 15 {
        return Err(corrupted("bad security descriptor"));
    }
    slice(b, off, 8 + 4 * n)
}

/// Replaces "all", "read"... with the rights they mean for files.
fn specific(rights: u32) -> u32 {
    [
        (1u32 << 28, 0x001F_01FFu32),
        (1 << 29, 0x0012_00A0),
        (1 << 30, 0x0012_0116),
        (1 << 31, 0x0012_0089),
    ]
    .iter()
    .fold(
        rights,
        |r, (bit, means)| {
            if r & bit != 0 {
                (r & !bit) | means
            } else {
                r
            }
        },
    )
}

/// What a file or directory created in a directory with descriptor `parent`
/// receives. None if nothing usable is passed on.
fn inherit(parent: &[u8], is_dir: bool) -> Result<Option<Vec<u8>>, CofferError> {
    let owner = sid(parent, r32(parent, 4)? as usize)?;
    let group = sid(parent, r32(parent, 8)? as usize)?;
    let acl = r32(parent, 16)? as usize;
    if acl == 0 {
        return Ok(None);
    }
    let mut pos = acl + 8;
    let mut out = Vec::new();
    for _ in 0..r16(parent, acl + 4)? {
        let len = usize::from(r16(parent, pos + 2)?);
        let a = slice(parent, pos, len)?;
        pos += len;
        if len < 16 {
            return Err(corrupted("bad security descriptor"));
        }
        let (kind, flags) = (a[0], a[1]);
        if kind > 1 {
            continue; // neither "allow" nor "deny"
        }
        let rights = r32(a, 4)?;
        let who = sid(a, 8)?;
        // S-1-3-0 and S-1-3-1 stand for the owner and group of the new file.
        let real = match who {
            [1, 1, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0] => owner,
            [1, 1, 0, 0, 0, 0, 0, 3, 1, 0, 0, 0] => group,
            _ => who,
        };
        let further = flags & (TO_FILES | TO_DIRS) != 0 && flags & NO_FURTHER == 0 && is_dir;
        let applies = flags & if is_dir { TO_DIRS } else { TO_FILES } != 0;
        let keep = flags & (TO_FILES | TO_DIRS);
        if applies && further && real == who && specific(rights) == rights {
            out.push(ace(kind, keep, rights, who));
            continue;
        }
        if applies {
            out.push(ace(kind, 0, specific(rights), real));
        }
        if further {
            out.push(ace(kind, keep | ONLY_INHERIT, rights, who));
        }
    }
    let usable = out.iter().any(|a| a[0] == 0 && a[1] & ONLY_INHERIT == 0);
    Ok(usable.then(|| build(owner, group, &out)))
}

fn hash(sd: &[u8]) -> u32 {
    sd.chunks(4).fold(0u32, |h, c| {
        let mut w = [0u8; 4];
        w[..c.len()].copy_from_slice(c);
        u32::from_le_bytes(w).wrapping_add(h.rotate_left(3))
    })
}

/// Number of the descriptor for something new inside `dir`.
pub(crate) fn id_for_child(c: &mut Core, dir: &Inode, is_dir: bool) -> Result<u32, CofferError> {
    let id = dir
        .standard_info()
        .filter(|s| s.len() >= 72)
        .map_or(Ok(0), |s| r32(s, 52))?;
    let own = dir.attr(SECURITY, "").cloned();
    let key = match &own {
        Some(a) if id == 0 => stream::read_all(c, a, c.cs, MAX_LEN)?,
        _ => id.to_le_bytes().to_vec(),
    };
    if let Some(known) = c.security.get(&(key.clone(), is_dir)) {
        return Ok(*known);
    }
    let parent = match (&own, id) {
        (Some(_), 0) => key.clone(),
        (None, 0) => EVERYONE.to_vec(),
        _ => get(c, id)?,
    };
    let sd = match inherit(&parent, is_dir)? {
        Some(sd) => sd,
        None => inherit(EVERYONE, is_dir)?.unwrap_or_else(|| EVERYONE.to_vec()),
    };
    let new = add(c, &sd)?;
    c.security.insert((key, is_dir), new);
    Ok(new)
}

fn get(c: &mut Core, id: u32) -> Result<Vec<u8>, CofferError> {
    let ino = c.inode(SECURE)?;
    let e = Index::open(c, &ino, SII)?
        .find(&id.to_le_bytes())?
        .ok_or_else(|| corrupted("unknown security descriptor"))?;
    let d = e.data()?;
    let (off, len) = (r64(d, 8)?, u64::from(r32(d, 16)?));
    read_at(c, &ino, off, len)
}

fn read_at(c: &Core, ino: &Inode, off: u64, len: u64) -> Result<Vec<u8>, CofferError> {
    let a = ino
        .attr(DATA, SDS)
        .ok_or_else(|| corrupted("no security descriptors"))?;
    if !(HEADER as u64..=MAX_LEN).contains(&len) || off > a.size() {
        return Err(corrupted("bad security descriptor"));
    }
    let mut b = vec![0u8; len as usize];
    if stream::read(c, a, c.cs, off, &mut b)? < b.len() {
        return Err(corrupted("bad security descriptor"));
    }
    Ok(b.split_off(HEADER))
}

/// Finds or adds a descriptor; returns its number.
pub(crate) fn add(c: &mut Core, sd: &[u8]) -> Result<u32, CofferError> {
    let h = hash(sd);
    let ino = c.inode(SECURE)?;
    let (mut last, mut end) = (FIRST_ID - 1, 0u64);
    for e in Index::open(c, &ino, SII)?.all()? {
        let d = e.data()?;
        let (id, off, len) = (r32(d, 4)?, r64(d, 8)?, u64::from(r32(d, 16)?));
        if r32(d, 0)? == h && read_at(c, &ino, off, len)? == sd {
            return Ok(id);
        }
        last = last.max(id);
        end = end.max(off.saturating_add(len));
    }
    let id = last.checked_add(1).ok_or(CofferError::NoSpace)?;
    let len = (HEADER + sd.len()) as u64;
    let mut off = end.next_multiple_of(16);
    if off % (2 * BLOCK) + len > BLOCK {
        off = off.next_multiple_of(2 * BLOCK);
    }
    let mut ino = (*ino).clone();
    grow(c, &mut ino, off + BLOCK + len)?;
    let mut head = Vec::with_capacity(HEADER);
    head.extend(h.to_le_bytes());
    head.extend(id.to_le_bytes());
    head.extend(off.to_le_bytes());
    head.extend((len as u32).to_le_bytes());
    let entry = [head.as_slice(), sd].concat();
    let sds = ino
        .attr(DATA, SDS)
        .cloned()
        .ok_or_else(|| corrupted("no security descriptors"))?;
    // The space up to the next entry must be zero in both copies: chkdsk
    // compares it. In the first one it may hold anything (the second one
    // was just extended with zeros).
    let mut first = entry.clone();
    first.resize(entry.len().next_multiple_of(16), 0);
    c.put_stream(&sds, off, &first)?;
    c.put_stream(&sds, off + BLOCK, &entry)?;
    if end < off && off - end < 16 {
        let gap = vec![0u8; (off - end) as usize];
        c.put_stream(&sds, end, &gap)?;
        c.put_stream(&sds, end + BLOCK, &gap)?;
    }
    let by_id = Entry::for_view(&id.to_le_bytes(), &head, &[]);
    index::insert(c, &mut ino, SII, by_id)?;
    let key = [h.to_le_bytes(), id.to_le_bytes()].concat();
    // The last word is padding: Windows fills it with "II".
    let by_hash = Entry::for_view(&key, &head, b"I\0I\0");
    index::insert(c, &mut ino, SDH, by_hash)?;
    Ok(id)
}

/// Extends $SDS with zeros up to `size`.
fn grow(c: &mut Core, ino: &mut Inode, size: u64) -> Result<(), CofferError> {
    let old = ino
        .attr(DATA, SDS)
        .cloned()
        .ok_or_else(|| corrupted("no security descriptors"))?;
    let have = old.size();
    if size <= have {
        return Ok(());
    }
    let room = stream::allocated(&old) * c.cs;
    let need = stream::clusters_of(size.saturating_sub(room), c.cs);
    let hint = old.runs().last().and_then(|r| r.lcn.map(|l| l + r.len));
    let new = c.alloc(need, hint)?;
    c.zero_direct(&new, 0, need * c.cs)?;
    let tail = room.min(size).saturating_sub(have) as usize;
    c.put_stream(&old, have, &vec![0u8; tail])?;
    ino.extend_stream(DATA, SDS, &new, size, c.cs)
}

/// $STANDARD_INFORMATION of a new file.
pub(crate) fn standard_info(time: u64, attributes: u32, security: u32) -> Attr {
    let mut v = vec![0u8; 72];
    for i in 0..4 {
        put(&mut v, 8 * i, &time.to_le_bytes());
    }
    put(&mut v, 32, &attributes.to_le_bytes());
    put(&mut v, 52, &security.to_le_bytes());
    Attr::resident(crate::record::STANDARD_INFO, "", v)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn what_children_receive() {
        let f = inherit(EVERYONE, false).unwrap().unwrap();
        // Same ACL as Windows: one entry, no flags, full rights.
        assert_eq!(
            &f[20..48],
            &[
                2, 0, 28, 0, 1, 0, 0, 0, 0, 0, 20, 0, 0xFF, 1, 0x1F, 0, 1, 1, 0, 0, 0, 0, 0, 1, 0,
                0, 0, 0
            ]
        );
        // Directories pass the same thing on.
        assert_eq!(inherit(EVERYONE, true).unwrap().unwrap(), EVERYONE);
        // Nothing to pass on.
        assert_eq!(inherit(&f, false).unwrap(), None);
        assert!(inherit(&f[..40], false).is_err());
    }

    #[test]
    fn owner_placeholder() {
        let owner = [1u8, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];
        let creator = [1u8, 1, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0];
        let p = build(&owner, &owner, &[ace(0, 11, 1 << 28, &creator)]);
        let d = inherit(&p, true).unwrap().unwrap();
        assert_eq!(
            d,
            build(
                &owner,
                &owner,
                &[ace(0, 0, 0x1F01FF, &owner), ace(0, 11, 1 << 28, &creator)]
            )
        );
    }

    #[test]
    fn hash_as_windows() {
        // Descriptor 0x100 of every volume made by Windows.
        assert_eq!(hash(&system_descriptor(0x120089)), 0xF803_12F0);
        assert_eq!(hash(&system_descriptor(0x12019F)), 0x00B3_2451);
    }
}
