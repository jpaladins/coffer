// SPDX-License-Identifier: GPL-3.0-or-later
//! Creates an empty NTFS 3.1 volume, laid out like the ones Windows makes.
//!
//! The fixed structures are written first; then the volume is opened with
//! the normal code, which adds the entries of the root directory and the
//! security descriptors.
use crate::bytes::{align8, now, put, utf16_bytes};
use crate::core::{
    mark, reference, Core, EXTEND, FIRST_USER, LOG_FILE, MFT, MFT_MIRROR, ROOT, SECURE, UPCASE,
    VOLUME, VOLUME_BITMAP,
};
use crate::index::{self, empty_root, small_root, Entry, BY_HASH, BY_NAME, BY_U32, BY_U32S};
use crate::inode::Inode;
use crate::record::{
    self, Attr, Body, Header, BITMAP, DATA, FILE_NAME, INDEX_ROOT, IN_USE, IS_DIR, SECURITY,
    STANDARD_INFO, VOLUME_INFO, VOLUME_NAME,
};
use crate::runs::{Run, MAX_LCN};
use crate::write::{at, describe, file_name};
use crate::{secure, upcase};
use coffer_crypto::CofferError;
use coffer_volume::BlockDevice;
use std::sync::Arc;

/// Smallest volume this crate formats.
pub const MIN_VOLUME: u64 = 8 << 20;

const SECTOR: u64 = 512;
const CLUSTER: u64 = 4096;
const RECORD: u64 = 1024;
/// Records the MFT starts with.
const RECORDS: u64 = 256;
const ATTR_DEF: u64 = 4;
const BOOT: u64 = 7;
const BAD_CLUSTERS: u64 = 8;
/// Records 12 to 15 are reserved.
const RESERVED: std::ops::Range<u64> = 12..16;
const HIDDEN_SYSTEM: u32 = 6;
/// $Secure and the like: indexes that are not directories.
const IS_VIEW: u16 = 8;
/// Same, for the ones inside $Extend.
const EXTENSION: u16 = 0xC;
const NAME_IS_VIEW: u32 = 0x2000_0000;
const ONLY_READ: u32 = 0x0012_0089;
const READ_WRITE: u32 = 0x0012_019F;
/// Order of an index by SID.
const BY_SID: u32 = 0x11;
/// BUILTIN\Administrators, owner of the system files.
const ADMINISTRATORS: [u8; 16] = [1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 32, 2, 0, 0];
const LOG_MIN: u64 = 2 << 20;
const LOG_MAX: u64 = 64 << 20;
const MAX_LABEL: usize = 32;

/// (name, type, collation, flags, smallest and largest size)
const DEFINITIONS: &[(&str, u32, u32, u64, u64)] = &[
    ("$STANDARD_INFORMATION", 0x10, 0x40, 48, 72),
    ("$ATTRIBUTE_LIST", 0x20, 0x80, 0, u64::MAX),
    ("$FILE_NAME", 0x30, 0x42, 68, 578),
    ("$OBJECT_ID", 0x40, 0x40, 0, 256),
    ("$SECURITY_DESCRIPTOR", 0x50, 0x80, 0, u64::MAX),
    ("$VOLUME_NAME", 0x60, 0x40, 2, 256),
    ("$VOLUME_INFORMATION", 0x70, 0x40, 12, 12),
    ("$DATA", 0x80, 0, 0, u64::MAX),
    ("$INDEX_ROOT", 0x90, 0x40, 0, u64::MAX),
    ("$INDEX_ALLOCATION", 0xA0, 0x80, 0, u64::MAX),
    ("$BITMAP", 0xB0, 0x80, 0, u64::MAX),
    ("$REPARSE_POINT", 0xC0, 0x80, 0, 16384),
    ("$EA_INFORMATION", 0xD0, 0x40, 8, 8),
    ("$EA", 0xE0, 0, 0, 65536),
    ("$LOGGED_UTILITY_STREAM", 0x100, 0x80, 0, 65536),
];

fn attribute_definitions() -> Vec<u8> {
    let mut b = vec![0u8; 16 * 160];
    for (i, (name, ty, flags, min, max)) in DEFINITIONS.iter().enumerate() {
        let o = i * 160;
        put(
            &mut b,
            o,
            &utf16_bytes(&name.encode_utf16().collect::<Vec<_>>()),
        );
        put(&mut b, o + 128, &ty.to_le_bytes());
        put(&mut b, o + 140, &flags.to_le_bytes());
        put(&mut b, o + 144, &min.to_le_bytes());
        put(&mut b, o + 152, &max.to_le_bytes());
    }
    b
}

fn boot_sector(sectors: u64, mft: u64, mirror: u64, serial: u64) -> Vec<u8> {
    let mut b = vec![0u8; 512];
    put(&mut b, 0, &[0xEB, 0x52, 0x90]);
    put(&mut b, 3, b"NTFS    ");
    put(&mut b, 11, &(SECTOR as u16).to_le_bytes());
    b[13] = (CLUSTER / SECTOR) as u8;
    b[21] = 0xF8;
    put(&mut b, 24, &63u16.to_le_bytes());
    put(&mut b, 26, &255u16.to_le_bytes());
    put(&mut b, 28, &0x80u32.to_le_bytes());
    put(&mut b, 36, &0x0080_0080u32.to_le_bytes());
    put(&mut b, 40, &sectors.to_le_bytes());
    put(&mut b, 48, &mft.to_le_bytes());
    put(&mut b, 56, &mirror.to_le_bytes());
    b[64] = 0xF6; // 2^10 bytes
    b[68] = 1; // one cluster
    put(&mut b, 72, &serial.to_le_bytes());
    // Not a startup disk: stop here.
    put(&mut b, 0x54, &[0xFA, 0xF4, 0xEB, 0xFD]);
    put(&mut b, 510, &[0x55, 0xAA]);
    b
}

/// The two indexes of $Quota, with quotas off: defaults and first owner.
fn quota(time: u64) -> [Attr; 2] {
    const DEFAULTS: u32 = 1;
    const FIRST_OWNER: u32 = 0x100;
    let record = |id: u32, sid: &[u8]| {
        let mut v = vec![0u8; 48];
        put(&mut v, 0, &2u32.to_le_bytes()); // version
        put(&mut v, 4, &1u32.to_le_bytes()); // default limits
        put(&mut v, 16, &time.to_le_bytes());
        put(&mut v, 24, &[0xFF; 16]); // no limits
        v.extend(sid);
        Entry::for_view(&id.to_le_bytes(), &v, &[])
    };
    let owner = Entry::for_view(&ADMINISTRATORS, &FIRST_OWNER.to_le_bytes(), &[]);
    let limits = vec![record(DEFAULTS, &[]), record(FIRST_OWNER, &ADMINISTRATORS)];
    let size = CLUSTER as u32;
    [
        Attr::resident(INDEX_ROOT, "$O", small_root(0, BY_SID, size, vec![owner])),
        Attr::resident(INDEX_ROOT, "$Q", small_root(0, BY_U32, size, limits)),
    ]
}

fn write_all(dev: &dyn BlockDevice, lcn: u64, len: u64, fill: u8) -> Result<(), CofferError> {
    let buf = vec![fill; (len * CLUSTER).min(1 << 20) as usize];
    let mut done = 0;
    while done < len * CLUSTER {
        let n = (len * CLUSTER - done).min(buf.len() as u64) as usize;
        dev.write_at(lcn * CLUSTER + done, &buf[..n])?;
        done += n as u64;
    }
    Ok(())
}

/// Hands out consecutive clusters.
struct Layout {
    next: u64,
    used: Vec<Run>,
}

impl Layout {
    fn take(&mut self, len: u64) -> Run {
        let r = Run {
            lcn: Some(self.next),
            len,
        };
        self.next += len;
        self.used.push(r);
        r
    }
}

/// Formats `dev` (a decrypted volume). `label` is cut to 32 UTF-16 units.
pub fn format(dev: Arc<dyn BlockDevice>, label: &str, serial: u32) -> Result<(), CofferError> {
    let len = dev.len();
    if len < MIN_VOLUME {
        return Err(CofferError::InvalidSize("volume too small for NTFS".into()));
    }
    // The last sector holds a copy of the first one.
    let sectors = len / SECTOR - 1;
    let clusters = sectors * SECTOR / CLUSTER;
    if clusters > MAX_LCN {
        return Err(CofferError::InvalidSize("volume too large for NTFS".into()));
    }
    let time = now();
    let up = utf16_bytes(&upcase::table());
    let defs = attribute_definitions();
    let bitmap_len = align8(clusters.div_ceil(8) as usize) as u64;
    let log_len = (len / 400)
        .clamp(LOG_MIN, LOG_MAX)
        .next_multiple_of(CLUSTER);

    let mut l = Layout {
        next: 0,
        used: Vec::new(),
    };
    let boot = l.take(2);
    let mirror = l.take(1);
    let upcase = l.take(up.len() as u64 / CLUSTER);
    let def = l.take(1);
    let mft_bitmap = l.take(1);
    // The rest is around the MFT, a third into the volume.
    let mft_len = RECORDS * RECORD / CLUSTER;
    let near = log_len / CLUSTER + bitmap_len.div_ceil(CLUSTER);
    l.next = l.next.max((clusters / 3).saturating_sub(near));
    let log = l.take(log_len / CLUSTER);
    let bitmap = l.take(bitmap_len.div_ceil(CLUSTER));
    let mft = l.take(mft_len);

    let data = |r: Run, size: u64| Attr::non_resident(DATA, "", size, CLUSTER, vec![r]);
    let empty = |name: &str| Attr::resident(DATA, name, Vec::new());
    let root = |ty: u32, name: &str, order: u32| {
        Attr::resident(
            INDEX_ROOT,
            name,
            empty_root(ty, order, CLUSTER as u32, CLUSTER as u32),
        )
    };
    let mut bad = Attr::non_resident(
        DATA,
        "$Bad",
        clusters * CLUSTER,
        CLUSTER,
        vec![Run {
            lcn: None,
            len: clusters,
        }],
    );
    if let Body::NonResident(n) = &mut bad.body {
        n.init = 0;
    }
    let mut sds = Attr::non_resident(DATA, "$SDS", 0, CLUSTER, Vec::new());
    sds.id = 0;
    let label: Vec<u16> = label.encode_utf16().take(MAX_LABEL).collect();
    let files: Vec<(u64, &str, u16, Vec<Attr>)> = vec![
        (
            MFT,
            "$MFT",
            0,
            vec![
                data(mft, RECORDS * RECORD),
                Attr::non_resident(
                    BITMAP,
                    "",
                    align8((RECORDS / 8) as usize) as u64,
                    CLUSTER,
                    vec![mft_bitmap],
                ),
            ],
        ),
        (MFT_MIRROR, "$MFTMirr", 0, vec![data(mirror, 4 * RECORD)]),
        (LOG_FILE, "$LogFile", 0, vec![data(log, log_len)]),
        (
            VOLUME,
            "$Volume",
            0,
            vec![
                Attr::resident(VOLUME_NAME, "", utf16_bytes(&label)),
                Attr::resident(VOLUME_INFO, "", vec![0, 0, 0, 0, 0, 0, 0, 0, 3, 1, 0, 0]),
                empty(""),
            ],
        ),
        (ATTR_DEF, "$AttrDef", 0, vec![data(def, defs.len() as u64)]),
        (ROOT, ".", IS_DIR, vec![root(FILE_NAME, "$I30", BY_NAME)]),
        (VOLUME_BITMAP, "$Bitmap", 0, vec![data(bitmap, bitmap_len)]),
        (BOOT, "$Boot", 0, vec![data(boot, 2 * CLUSTER)]),
        (BAD_CLUSTERS, "$BadClus", 0, vec![empty(""), bad]),
        (
            SECURE,
            "$Secure",
            IS_VIEW,
            vec![sds, root(0, "$SDH", BY_HASH), root(0, "$SII", BY_U32)],
        ),
        (UPCASE, "$UpCase", 0, vec![data(upcase, up.len() as u64)]),
        (
            EXTEND,
            "$Extend",
            IS_DIR,
            vec![root(FILE_NAME, "$I30", BY_NAME)],
        ),
    ];
    // Without these Windows reports the volume as damaged when it mounts it.
    let [owners, limits] = quota(time);
    let extensions: Vec<(u64, &str, Vec<Attr>)> = vec![
        (FIRST_USER, "$Quota", vec![owners, limits]),
        (FIRST_USER + 1, "$ObjId", vec![root(0, "$O", BY_U32S)]),
        (FIRST_USER + 2, "$Reparse", vec![root(0, "$R", BY_U32S)]),
    ];
    let first_free = FIRST_USER + extensions.len() as u64;

    // $MFT itself: every record exists from the start.
    let header = |num: u64, flags: u16, links: u16| Header {
        seq: (num as u16).max(1),
        links,
        flags,
        ..Header::default()
    };
    let read = secure::system_descriptor(ONLY_READ);
    let write = secure::system_descriptor(READ_WRITE);
    let mut table = vec![0u8; (RECORDS * RECORD) as usize];
    let mut put_record = |num: u64, h: &Header, attrs: &[Attr]| {
        let raw = record::build_record(num, h, attrs, RECORD as usize);
        put(&mut table, (num * RECORD) as usize, &raw);
    };
    let mut names = Vec::new();
    for (num, name, flags, attrs) in files {
        // The first descriptors added to $Secure below are 0x100 and 0x101.
        let writable = matches!(num, VOLUME | SECURE | EXTEND);
        let own = match num {
            ROOT => Some(secure::EVERYONE),
            BOOT => Some(read.as_slice()),
            _ => None,
        };
        let view = if flags & IS_VIEW != 0 {
            NAME_IS_VIEW
        } else {
            0
        };
        let mut si = secure::standard_info(time, HIDDEN_SYSTEM | view, 0x100 + u32::from(writable));
        if own.is_some() {
            // Its descriptor is inside the record: short form of the attribute.
            si.value_mut().into_iter().for_each(|v| v.truncate(48));
        }
        let mut ino = Inode::from_record(num, header(num, IN_USE | flags, 1), vec![si]);
        ino.attrs.extend(attrs);
        let units: Vec<u16> = name.encode_utf16().collect();
        let mut value = file_name(reference(ROOT, ROOT as u16), &units);
        value[65] = 3; // a long and an 8.3 name at once: chkdsk requires it
        describe(&mut value, &ino);
        ino.attrs.push(Attr::resident(FILE_NAME, "", value.clone()));
        if let Some(sd) = own {
            ino.attrs.push(Attr::resident(SECURITY, "", sd.to_vec()));
        }
        ino.attrs.sort_by_key(|a| a.ty);
        put_record(num, &ino.hdr, &ino.attrs);
        names.push(Entry::for_file(ino.reference(), value));
    }
    for num in RESERVED {
        let mut si = secure::standard_info(time, HIDDEN_SYSTEM, 0);
        si.value_mut().into_iter().for_each(|v| v.truncate(48));
        debug_assert_eq!(si.ty, STANDARD_INFO);
        let sd = Attr::resident(SECURITY, "", write.clone());
        put_record(num, &header(num, IN_USE, 0), &[si, sd, empty("")]);
    }
    let mut extension_names = Vec::new();
    for (num, name, attrs) in extensions {
        let hdr = Header {
            seq: 1,
            links: 1,
            flags: IN_USE | EXTENSION,
            ..Header::default()
        };
        let si = secure::standard_info(time, HIDDEN_SYSTEM | NAME_IS_VIEW, 0x101);
        let mut ino = Inode::from_record(num, hdr, vec![si]);
        ino.attrs.extend(attrs);
        let units: Vec<u16> = name.encode_utf16().collect();
        let mut value = file_name(reference(EXTEND, EXTEND as u16), &units);
        describe(&mut value, &ino);
        ino.attrs.push(Attr::resident(FILE_NAME, "", value.clone()));
        ino.attrs.sort_by_key(|a| a.ty);
        put_record(num, &ino.hdr, &ino.attrs);
        extension_names.push(Entry::for_file(ino.reference(), value));
    }
    for num in first_free..RECORDS {
        put_record(num, &header(1, 0, 0), &[]);
    }

    let sector = boot_sector(sectors, mft.lcn.unwrap_or(0), mirror.lcn.unwrap_or(0), {
        u64::from(serial) << 32 | (time ^ time >> 32) & 0xFFFF_FFFF
    });
    let write_run = |r: Run, d: &[u8]| -> Result<(), CofferError> {
        let lcn = r.lcn.unwrap_or(0);
        write_all(dev.as_ref(), lcn, r.len, 0)?;
        dev.write_at(lcn * CLUSTER, d)
    };
    write_run(upcase, &up)?;
    write_run(def, &defs)?;
    let mut bits = vec![0u8; align8((RECORDS / 8) as usize)];
    mark(&mut bits, at(0, 16)[0], true);
    mark(&mut bits, at(FIRST_USER, first_free - FIRST_USER)[0], true);
    write_run(mft_bitmap, &bits)?;
    write_all(dev.as_ref(), log.lcn.unwrap_or(0), log.len, 0xFF)?;
    let mut bits = vec![0u8; bitmap_len as usize];
    l.used.iter().for_each(|r| mark(&mut bits, *r, true));
    mark(&mut bits, at(clusters, bitmap_len * 8 - clusters)[0], true);
    write_run(bitmap, &bits)?;
    write_run(mirror, &table[..(4 * RECORD) as usize])?;
    write_run(mft, &table)?;
    write_run(boot, &sector)?;
    dev.write_at(sectors * SECTOR, &sector)?;

    let mut c = Core::open(dev, true)?;
    c.txn(|c| {
        for sd in [&read, &write] {
            secure::add(c, sd)?;
        }
        for (dir, names) in [(ROOT, names), (EXTEND, extension_names)] {
            for e in names {
                let mut dir = (*c.inode(dir)?).clone();
                index::insert(c, &mut dir, "$I30", e)?;
            }
        }
        Ok(())
    })?;
    c.finish()
}
