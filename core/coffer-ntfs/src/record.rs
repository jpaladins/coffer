// SPDX-License-Identifier: GPL-3.0-or-later
//! MFT records and their attributes, parsed to owned values and built back.
use crate::bytes::{
    align8, corrupted, protect, put, r16, r32, r64, slice, unprotect, utf16_bytes, utf16_units,
    STRIDE,
};
use crate::runs::{self, Run};
use coffer_crypto::CofferError;

pub(crate) const STANDARD_INFO: u32 = 0x10;
pub(crate) const ATTRIBUTE_LIST: u32 = 0x20;
pub(crate) const FILE_NAME: u32 = 0x30;
pub(crate) const OBJECT_ID: u32 = 0x40;
pub(crate) const SECURITY: u32 = 0x50;
pub(crate) const VOLUME_NAME: u32 = 0x60;
pub(crate) const VOLUME_INFO: u32 = 0x70;
pub(crate) const DATA: u32 = 0x80;
pub(crate) const INDEX_ROOT: u32 = 0x90;
pub(crate) const INDEX_ALLOCATION: u32 = 0xA0;
pub(crate) const BITMAP: u32 = 0xB0;
pub(crate) const REPARSE: u32 = 0xC0;
const END: u32 = 0xFFFF_FFFF;

pub(crate) const IN_USE: u16 = 1;
pub(crate) const IS_DIR: u16 = 2;

pub(crate) const COMPRESSED: u16 = 0x00FF;
pub(crate) const ENCRYPTED: u16 = 0x4000;
pub(crate) const SPARSE: u16 = 0x8000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NonResident {
    pub first_vcn: u64,
    pub alloc: u64,
    pub size: u64,
    pub init: u64,
    /// log2 of the clusters in a compression unit; 0 when not compressed.
    pub unit: u8,
    /// Bytes really allocated, for compressed and sparse attributes.
    pub used: u64,
    pub runs: Vec<Run>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Body {
    Resident { value: Vec<u8>, indexed: u8 },
    NonResident(NonResident),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Attr {
    pub ty: u32,
    pub name: Vec<u16>,
    pub flags: u16,
    pub id: u16,
    pub body: Body,
}

impl Attr {
    pub fn resident(ty: u32, name: &str, value: Vec<u8>) -> Self {
        Self {
            ty,
            name: name.encode_utf16().collect(),
            flags: 0,
            id: 0,
            body: Body::Resident {
                value,
                indexed: u8::from(ty == FILE_NAME),
            },
        }
    }

    pub fn non_resident(ty: u32, name: &str, size: u64, cluster: u64, runs: Vec<Run>) -> Self {
        Self {
            ty,
            name: name.encode_utf16().collect(),
            flags: 0,
            id: 0,
            body: Body::NonResident(NonResident {
                first_vcn: 0,
                alloc: runs::count(&runs) * cluster,
                size,
                init: size,
                unit: 0,
                used: 0,
                runs,
            }),
        }
    }

    pub fn is(&self, ty: u32, name: &str) -> bool {
        self.ty == ty && name.encode_utf16().eq(self.name.iter().copied())
    }

    pub fn size(&self) -> u64 {
        match &self.body {
            Body::Resident { value, .. } => value.len() as u64,
            Body::NonResident(n) => n.size,
        }
    }

    pub fn value(&self) -> Option<&[u8]> {
        match &self.body {
            Body::Resident { value, .. } => Some(value),
            Body::NonResident(_) => None,
        }
    }

    pub fn value_mut(&mut self) -> Option<&mut Vec<u8>> {
        match &mut self.body {
            Body::Resident { value, .. } => Some(value),
            Body::NonResident(_) => None,
        }
    }

    pub fn runs(&self) -> &[Run] {
        match &self.body {
            Body::Resident { .. } => &[],
            Body::NonResident(n) => &n.runs,
        }
    }

    fn header_len(&self) -> usize {
        let fixed = match &self.body {
            Body::Resident { .. } => 0x18,
            Body::NonResident(_) if self.flags & (COMPRESSED | SPARSE) != 0 => 0x48,
            Body::NonResident(_) => 0x40,
        };
        align8(fixed + 2 * self.name.len())
    }

    /// Bytes this attribute takes in an MFT record.
    pub fn stored_len(&self) -> usize {
        self.header_len()
            + align8(match &self.body {
                Body::Resident { value, .. } => value.len(),
                Body::NonResident(n) => runs::encode(&n.runs).len(),
            })
    }

    fn build(&self, id: u16) -> Vec<u8> {
        let head = self.header_len();
        let mut b = vec![0u8; self.stored_len()];
        let len = b.len() as u32;
        put(&mut b, 0, &self.ty.to_le_bytes());
        put(&mut b, 4, &len.to_le_bytes());
        b[9] = self.name.len() as u8;
        put(&mut b, 12, &self.flags.to_le_bytes());
        put(&mut b, 14, &id.to_le_bytes());
        let name_off = match &self.body {
            Body::Resident { value, indexed } => {
                put(&mut b, 16, &(value.len() as u32).to_le_bytes());
                put(&mut b, 20, &(head as u16).to_le_bytes());
                b[22] = *indexed;
                put(&mut b, head, value);
                0x18
            }
            Body::NonResident(n) => {
                b[8] = 1;
                let last = (n.first_vcn + runs::count(&n.runs)).wrapping_sub(1);
                put(&mut b, 16, &n.first_vcn.to_le_bytes());
                put(&mut b, 24, &last.to_le_bytes());
                put(&mut b, 32, &(head as u16).to_le_bytes());
                b[34] = n.unit;
                if n.first_vcn == 0 {
                    put(&mut b, 40, &n.alloc.to_le_bytes());
                    put(&mut b, 48, &n.size.to_le_bytes());
                    put(&mut b, 56, &n.init.to_le_bytes());
                }
                put(&mut b, head, &runs::encode(&n.runs));
                if self.flags & (COMPRESSED | SPARSE) != 0 {
                    if n.first_vcn == 0 {
                        put(&mut b, 64, &n.used.to_le_bytes());
                    }
                    0x48
                } else {
                    0x40
                }
            }
        };
        put(&mut b, 10, &(name_off as u16).to_le_bytes());
        put(&mut b, name_off, &utf16_bytes(&self.name));
        b
    }

    fn parse(b: &[u8], clusters: u64) -> Result<Self, CofferError> {
        let name = slice(b, usize::from(r16(b, 10)?), 2 * usize::from(b[9]))?;
        let flags = r16(b, 12)?;
        let body = if b[8] == 0 {
            let len = r32(b, 16)? as usize;
            Body::Resident {
                value: slice(b, usize::from(r16(b, 20)?), len)?.to_vec(),
                indexed: *b.get(22).unwrap_or(&0),
            }
        } else {
            let first_vcn = r64(b, 16)?;
            let last = r64(b, 24)?;
            let map = b
                .get(usize::from(r16(b, 32)?)..)
                .ok_or_else(|| corrupted("bad cluster runs"))?;
            let runs = runs::decode(map, clusters)?;
            if first_vcn.checked_add(runs::count(&runs)) != Some(last.wrapping_add(1)) {
                return Err(corrupted("cluster runs do not match their range"));
            }
            let mut n = NonResident {
                first_vcn,
                alloc: r64(b, 40)?,
                size: r64(b, 48)?,
                init: r64(b, 56)?,
                unit: *b.get(34).unwrap_or(&0),
                used: 0,
                runs,
            };
            if flags & (COMPRESSED | SPARSE) != 0 && first_vcn == 0 {
                n.used = r64(b, 64)?;
            }
            if first_vcn == 0 && (n.init > n.size || n.size > n.alloc || n.unit > 8) {
                return Err(corrupted("bad attribute sizes"));
            }
            Body::NonResident(n)
        };
        Ok(Self {
            ty: r32(b, 0)?,
            name: utf16_units(name),
            flags,
            id: r16(b, 14)?,
            body,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) struct Header {
    /// Last update sequence number on disk.
    pub usn: u16,
    pub lsn: u64,
    pub seq: u16,
    pub links: u16,
    pub flags: u16,
    /// For extension records: reference to the base record.
    pub base: u64,
}

pub(crate) fn parse_record(
    raw: &mut [u8],
    clusters: u64,
) -> Result<(Header, Vec<Attr>), CofferError> {
    let usn = unprotect(raw, b"FILE")?;
    let head = Header {
        usn,
        lsn: r64(raw, 8)?,
        seq: r16(raw, 16)?,
        links: r16(raw, 18)?,
        flags: r16(raw, 22)?,
        base: r64(raw, 32)?,
    };
    let used = (r32(raw, 24)? as usize).min(raw.len());
    let mut attrs = Vec::new();
    let mut pos = usize::from(r16(raw, 20)?);
    loop {
        let area = raw
            .get(pos..used)
            .ok_or_else(|| corrupted("attributes outside the record"))?;
        if r32(area, 0)? == END {
            return Ok((head, attrs));
        }
        let len = r32(area, 4)? as usize;
        if len < 0x18 || !len.is_multiple_of(8) {
            return Err(corrupted("bad attribute length"));
        }
        attrs.push(Attr::parse(slice(area, 0, len)?, clusters)?);
        pos += len;
    }
}

/// Offset of the first attribute in the records this crate writes.
fn first_attr(record: usize) -> usize {
    align8(0x30 + 2 * (record / STRIDE + 1))
}

/// Bytes available for attributes in one record.
pub(crate) fn capacity(record: usize) -> usize {
    record - first_attr(record) - 8
}

/// Builds a record; attribute ids are their positions in `attrs`.
pub(crate) fn build_record(num: u64, h: &Header, attrs: &[Attr], size: usize) -> Vec<u8> {
    let mut b = vec![0u8; size];
    put(&mut b, 0, b"FILE");
    put(&mut b, 8, &h.lsn.to_le_bytes());
    put(&mut b, 16, &h.seq.to_le_bytes());
    put(&mut b, 18, &h.links.to_le_bytes());
    let mut pos = first_attr(size);
    put(&mut b, 20, &(pos as u16).to_le_bytes());
    put(&mut b, 22, &h.flags.to_le_bytes());
    for (i, a) in attrs.iter().enumerate() {
        let raw = a.build(i as u16);
        put(&mut b, pos, &raw);
        pos += raw.len();
    }
    put(&mut b, pos, &END.to_le_bytes());
    put(&mut b, 24, &((pos + 8) as u32).to_le_bytes());
    put(&mut b, 28, &(size as u32).to_le_bytes());
    put(&mut b, 32, &h.base.to_le_bytes());
    put(&mut b, 40, &(attrs.len() as u16).to_le_bytes());
    put(&mut b, 44, &(num as u32).to_le_bytes());
    protect(&mut b, 0x30, h.usn);
    b
}
