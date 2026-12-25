// SPDX-License-Identifier: GPL-3.0-or-later
//! Files: a base MFT record plus, when it is full, extension records listed
//! in $ATTRIBUTE_LIST. In memory all attributes are together and the runs of
//! each one are whole; [`Core::store`] lays them out again.
use crate::bytes::{align8, corrupted, put, r16, r32, r64, slice, utf16_bytes};
use crate::core::{ref_num, ref_seq, reference, Core, MFT};
use crate::record::{
    self, Attr, Body, Header, NonResident, ATTRIBUTE_LIST, DATA, FILE_NAME, INDEX_ROOT, IN_USE,
    IS_DIR, REPARSE, STANDARD_INFO,
};
use crate::runs::{self, Run};
use crate::stream;
use crate::upcase;
use coffer_crypto::CofferError;
use std::sync::Arc;

/// Windows allows 256 KiB.
const MAX_LIST: u64 = 256 * 1024;

#[derive(Clone, Debug, Default)]
pub(crate) struct Inode {
    pub num: u64,
    pub hdr: Header,
    /// Without $ATTRIBUTE_LIST.
    pub attrs: Vec<Attr>,
    /// Extension records.
    pub ext: Vec<(u64, Header)>,
    /// Clusters of the attribute list, if it is not resident.
    pub list_runs: Vec<Run>,
}

impl Inode {
    pub fn from_record(num: u64, hdr: Header, attrs: Vec<Attr>) -> Self {
        Self {
            num,
            hdr,
            attrs,
            ..Self::default()
        }
    }

    pub fn attr(&self, ty: u32, name: &str) -> Option<&Attr> {
        self.attrs.iter().find(|a| a.is(ty, name))
    }

    pub fn attr_mut(&mut self, ty: u32, name: &str) -> Option<&mut Attr> {
        self.attrs.iter_mut().find(|a| a.is(ty, name))
    }

    /// Adds or replaces an attribute of which there is only one.
    pub fn set(&mut self, a: Attr) {
        match self
            .attrs
            .iter_mut()
            .find(|x| x.ty == a.ty && x.name == a.name)
        {
            Some(x) => *x = a,
            None => self.attrs.push(a),
        }
    }

    pub fn is_dir(&self) -> bool {
        self.hdr.flags & IS_DIR != 0
    }

    pub fn reference(&self) -> u64 {
        reference(self.num, self.hdr.seq)
    }

    pub fn standard_info(&self) -> Option<&[u8]> {
        self.attr(STANDARD_INFO, "").and_then(Attr::value)
    }

    pub fn standard_info_mut(&mut self) -> Option<&mut Vec<u8>> {
        self.attr_mut(STANDARD_INFO, "").and_then(Attr::value_mut)
    }

    pub fn size(&self) -> u64 {
        self.attr(DATA, "").map_or(0, Attr::size)
    }

    pub fn names(&self) -> impl Iterator<Item = &[u8]> {
        self.attrs
            .iter()
            .filter(|a| a.ty == FILE_NAME)
            .filter_map(Attr::value)
    }

    /// Reparse tag: links, and files whose contents Windows keeps elsewhere.
    pub fn reparse_tag(&self) -> Option<u32> {
        let a = self.attr(REPARSE, "")?;
        Some(a.value().and_then(|v| r32(v, 0).ok()).unwrap_or(0))
    }

    /// Adds clusters at the end of a stream and sets its size.
    pub fn extend_stream(
        &mut self,
        ty: u32,
        name: &str,
        more: &[Run],
        size: u64,
        cluster: u64,
    ) -> Result<(), CofferError> {
        match self.attr_mut(ty, name).map(|a| &mut a.body) {
            Some(Body::NonResident(n)) => {
                more.iter().for_each(|r| runs::push(&mut n.runs, *r));
                n.alloc = runs::count(&n.runs) * cluster;
                n.size = size;
                n.init = size;
                Ok(())
            }
            _ => Err(corrupted("missing stream")),
        }
    }

    pub fn attrs_len(&self) -> usize {
        self.attrs.iter().map(Attr::stored_len).sum()
    }
}

struct ListEntry {
    ty: u32,
    vcn: u64,
    record: u64,
    id: u16,
    name: Vec<u8>,
}

fn parse_list(b: &[u8]) -> Result<Vec<ListEntry>, CofferError> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos + 26 <= b.len() {
        let e = slice(b, pos, usize::from(r16(b, pos + 4)?))?;
        if e.len() < 26 {
            return Err(corrupted("bad attribute list"));
        }
        out.push(ListEntry {
            ty: r32(e, 0)?,
            vcn: r64(e, 8)?,
            record: r64(e, 16)?,
            id: r16(e, 24)?,
            name: slice(e, usize::from(e[7]), 2 * usize::from(e[6]))?.to_vec(),
        });
        pos += e.len();
    }
    Ok(out)
}

fn build_list(entries: &[ListEntry]) -> Vec<u8> {
    let mut b = Vec::new();
    for e in entries {
        let at = b.len();
        b.resize(at + align8(26 + e.name.len()), 0);
        let len = (b.len() - at) as u16;
        put(&mut b, at, &e.ty.to_le_bytes());
        put(&mut b, at + 4, &len.to_le_bytes());
        b[at + 6] = (e.name.len() / 2) as u8;
        b[at + 7] = 26;
        put(&mut b, at + 8, &e.vcn.to_le_bytes());
        put(&mut b, at + 16, &e.record.to_le_bytes());
        put(&mut b, at + 24, &e.id.to_le_bytes());
        put(&mut b, at + 26, &e.name);
    }
    b
}

fn first_vcn(a: &Attr) -> u64 {
    match &a.body {
        Body::NonResident(n) => n.first_vcn,
        Body::Resident { .. } => 0,
    }
}

/// Joins the pieces of non-resident attributes.
fn join(mut parts: Vec<Attr>) -> Result<Vec<Attr>, CofferError> {
    parts.sort_by_key(first_vcn);
    let mut out: Vec<Attr> = Vec::new();
    for p in parts {
        let vcn = first_vcn(&p);
        if vcn == 0 {
            out.push(p);
            continue;
        }
        let whole = out
            .iter_mut()
            .find(|a| a.ty == p.ty && a.name == p.name)
            .map(|a| &mut a.body);
        match (whole, p.body) {
            (Some(Body::NonResident(a)), Body::NonResident(b)) if runs::count(&a.runs) == vcn => {
                b.runs.into_iter().for_each(|r| runs::push(&mut a.runs, r));
            }
            _ => return Err(corrupted("missing piece of a fragmented file")),
        }
    }
    Ok(out)
}

impl Core {
    /// Reads a file from the MFT (not from the cache).
    pub fn load(&self, num: u64) -> Result<Inode, CofferError> {
        let mut raw = self.read_record(num)?;
        let (hdr, attrs) = record::parse_record(&mut raw, self.boot.clusters)?;
        if hdr.flags & IN_USE == 0 {
            return Err(corrupted("reference to a deleted file"));
        }
        if hdr.base != 0 {
            return Err(corrupted("reference to an extension record"));
        }
        self.gather(num, hdr, attrs)
    }

    /// Like [`Self::load`] for the MFT itself, whose records become readable
    /// one piece at a time.
    pub fn assemble(
        &mut self,
        num: u64,
        hdr: Header,
        attrs: Vec<Attr>,
        partial: bool,
    ) -> Result<Inode, CofferError> {
        if !partial || !attrs.iter().any(|a| a.ty == ATTRIBUTE_LIST) {
            return self.gather(num, hdr, attrs);
        }
        let list = attrs
            .iter()
            .find(|a| a.ty == ATTRIBUTE_LIST)
            .map(|a| stream::read_all(self, a, self.cs, MAX_LIST))
            .transpose()?
            .unwrap_or_default();
        let mut known: Vec<Attr> = attrs.iter().filter(|a| a.is(DATA, "")).cloned().collect();
        let mut wanted: Vec<ListEntry> = parse_list(&list)?
            .into_iter()
            .filter(|e| e.ty == DATA && e.name.is_empty() && ref_num(e.record) != num)
            .collect();
        wanted.sort_by_key(|e| e.vcn);
        for e in wanted {
            let mut raw = self.read_record(ref_num(e.record))?;
            let (_, more) = record::parse_record(&mut raw, self.boot.clusters)?;
            known.extend(more.into_iter().filter(|a| a.is(DATA, "")));
            let ino = Inode::from_record(num, hdr.clone(), join(known.clone())?);
            self.set_partial_mft(ino);
        }
        self.gather(num, hdr, attrs)
    }

    fn gather(&self, num: u64, hdr: Header, attrs: Vec<Attr>) -> Result<Inode, CofferError> {
        let (list, own): (Vec<Attr>, Vec<Attr>) =
            attrs.into_iter().partition(|a| a.ty == ATTRIBUTE_LIST);
        let mut ino = Inode::from_record(num, hdr, own);
        let Some(list) = list.into_iter().next() else {
            if ino.attrs.iter().any(|a| first_vcn(a) != 0) {
                return Err(corrupted("missing piece of a fragmented file"));
            }
            return Ok(ino);
        };
        let entries = parse_list(&stream::read_all(self, &list, self.cs, MAX_LIST)?)?;
        let mut parts = std::mem::take(&mut ino.attrs);
        let mut records: Vec<u64> = entries.iter().map(|e| e.record).collect();
        records.sort_unstable();
        records.dedup();
        for r in records {
            let n = ref_num(r);
            if n == num {
                continue;
            }
            let mut raw = self.read_record(n)?;
            let (h, more) = record::parse_record(&mut raw, self.boot.clusters)?;
            if h.flags & IN_USE == 0 || ref_num(h.base) != num || h.seq != ref_seq(r) {
                return Err(corrupted("extension record of another file"));
            }
            parts.extend(more.into_iter().filter(|a| {
                entries
                    .iter()
                    .any(|e| e.record == r && e.ty == a.ty && e.id == a.id)
            }));
            ino.ext.push((n, h));
        }
        ino.attrs = join(parts)?;
        ino.list_runs = list.runs().to_vec();
        Ok(ino)
    }

    /// Lays out and puts all the records of a file.
    pub fn store(&mut self, ino: &mut Inode) -> Result<(), CofferError> {
        let size = self.boot.record as usize;
        let up = &self.upcase;
        ino.attrs.sort_by(|a, b| {
            a.ty.cmp(&b.ty)
                .then_with(|| upcase::compare(up, &a.name, &b.name, true))
        });
        ino.hdr.links = ino.names().count() as u16;
        let old_list = std::mem::take(&mut ino.list_runs);
        self.release(&old_list)?;
        let base = if ino.attrs_len() <= record::capacity(size) {
            for (n, h) in std::mem::take(&mut ino.ext) {
                self.free_record(n, &h)?;
            }
            ino.attrs.clone()
        } else {
            self.store_extended(ino)?
        };
        let raw = record::build_record(ino.num, &ino.hdr, &base, size);
        ino.hdr.usn = r16(&raw, 0x30)?;
        self.put_record(ino.num, &raw)?;
        self.remember(Arc::new(ino.clone()));
        Ok(())
    }

    /// Puts the extension records; returns the attributes of the base one.
    fn store_extended(&mut self, ino: &mut Inode) -> Result<Vec<Attr>, CofferError> {
        if ino.num == MFT {
            return Err(CofferError::NoSpace);
        }
        let size = self.boot.record as usize;
        let room = record::capacity(size);
        // The list grows with what does not fit, and what does not fit grows
        // with the list: try larger reservations, then a list in clusters.
        let mut reserve = 0x18;
        let mut resident = true;
        let layout = loop {
            let l = layout(&ino.attrs, room, reserve).ok_or(CofferError::NoSpace);
            let need = match &l {
                Ok(l) => 0x18 + list_len(l),
                Err(_) => usize::MAX,
            };
            if !resident || need <= reserve {
                break l?;
            }
            if need > room / 2 {
                resident = false;
                reserve = 0x40 + 64;
            } else {
                reserve = need;
            }
        };
        let extra = layout.len() - 1;
        while ino.ext.len() < extra {
            let (n, h) = self.alloc_record()?;
            ino.ext.push((n, h));
        }
        for (n, h) in ino.ext.split_off(extra) {
            self.free_record(n, &h)?;
        }
        let base_ref = ino.reference();
        let mut entries = Vec::new();
        let mut parts = layout.into_iter();
        let mut base = parts.next().unwrap_or_default();
        base.push(Attr::resident(ATTRIBUTE_LIST, "", Vec::new()));
        base.sort_by_key(|a| a.ty);
        let mut note = |attrs: &[Attr], record: u64| {
            for (i, a) in attrs.iter().enumerate() {
                if a.ty != ATTRIBUTE_LIST {
                    entries.push(ListEntry {
                        ty: a.ty,
                        vcn: first_vcn(a),
                        record,
                        id: i as u16,
                        name: utf16_bytes(&a.name),
                    });
                }
            }
        };
        note(&base, base_ref);
        for (attrs, (n, h)) in parts.zip(ino.ext.iter_mut()) {
            h.flags = IN_USE;
            h.links = 0;
            h.base = base_ref;
            let raw = record::build_record(*n, h, &attrs, size);
            h.usn = r16(&raw, 0x30)?;
            self.put_record(*n, &raw)?;
            note(&attrs, reference(*n, h.seq));
        }
        // Same order as the attributes: they were sorted before the layout.
        let order = |e: &ListEntry| {
            ino.attrs
                .iter()
                .position(|a| a.ty == e.ty && utf16_bytes(&a.name) == e.name)
        };
        entries.sort_by_key(|e| (order(e), e.vcn));
        let list = build_list(&entries);
        if list.len() as u64 > MAX_LIST {
            return Err(CofferError::NoSpace);
        }
        let attr = if resident {
            Attr::resident(ATTRIBUTE_LIST, "", list)
        } else {
            let runs = self.alloc(stream::clusters_of(list.len() as u64, self.cs), None)?;
            let a = Attr::non_resident(ATTRIBUTE_LIST, "", list.len() as u64, self.cs, runs);
            self.put_stream(&a, 0, &list)?;
            ino.list_runs = a.runs().to_vec();
            a
        };
        for a in base.iter_mut().filter(|a| a.ty == ATTRIBUTE_LIST) {
            *a = attr.clone();
        }
        if base.iter().map(Attr::stored_len).sum::<usize>() > room {
            return Err(CofferError::NoSpace);
        }
        Ok(base)
    }
}

fn list_len(l: &[Vec<Attr>]) -> usize {
    l.iter()
        .flatten()
        .map(|a| align8(26 + 2 * a.name.len()))
        .sum()
}

/// Distributes attributes: the first group goes in the base record, with
/// `reserve` bytes left for the attribute list. None if something is too big.
fn layout(attrs: &[Attr], room: usize, reserve: usize) -> Option<Vec<Vec<Attr>>> {
    let in_base = |a: &Attr| a.ty == STANDARD_INFO || a.ty == INDEX_ROOT;
    let mut base: Vec<Attr> = attrs.iter().filter(|a| in_base(a)).cloned().collect();
    let used: usize = base.iter().map(Attr::stored_len).sum();
    let mut left = room.checked_sub(reserve + used)?;
    let mut out: Vec<(usize, Vec<Attr>)> = Vec::new();
    for a in attrs.iter().filter(|a| !in_base(a)) {
        let len = a.stored_len();
        if len <= left {
            left -= len;
            base.push(a.clone());
            continue;
        }
        if let Some((free, v)) = out.last_mut().filter(|(free, _)| len <= *free) {
            *free -= len;
            v.push(a.clone());
            continue;
        }
        if len <= room {
            out.push((room - len, vec![a.clone()]));
            continue;
        }
        let Body::NonResident(n) = &a.body else {
            return None;
        };
        for piece in split(a, n, room) {
            out.push((room.checked_sub(piece.stored_len())?, vec![piece]));
        }
    }
    let mut all = vec![base];
    all.extend(out.into_iter().map(|(_, v)| v));
    all.iter_mut().for_each(|v| v.sort_by_key(|a| a.ty));
    Some(all)
}

/// Cuts a list of runs into attributes that fit in a record each.
fn split(a: &Attr, n: &NonResident, room: usize) -> Vec<Attr> {
    let piece = |first_vcn: u64, runs: Vec<Run>| Attr {
        body: Body::NonResident(NonResident {
            first_vcn,
            runs,
            ..n.clone()
        }),
        ..a.clone()
    };
    let budget = room.saturating_sub(piece(0, Vec::new()).stored_len());
    // Bytes of a piece, which starts again from cluster 0.
    let len = |runs: &[Run]| runs::encode(runs).len() - 1;
    let mut out = Vec::new();
    let mut cur: Vec<Run> = Vec::new();
    let (mut start, mut vcn, mut used) = (0u64, 0u64, 0);
    // Compression units are never cut in two: last place where one ends.
    let unit = 1u64 << n.unit;
    let (mut safe, mut safe_vcn) = (0, 0);
    for r in &n.runs {
        if (vcn - start).is_multiple_of(unit) {
            (safe, safe_vcn) = (cur.len(), vcn);
        }
        let from = cur.iter().rev().find_map(|r| r.lcn).unwrap_or(0);
        let more = runs::encoded_len(from, r);
        if used + more > budget && safe > 0 {
            let rest = cur.split_off(safe);
            out.push(piece(start, std::mem::replace(&mut cur, rest)));
            start = safe_vcn;
            safe = 0;
            cur.push(*r);
            used = len(&cur);
        } else {
            used += more;
            cur.push(*r);
        }
        vcn += r.len;
    }
    out.push(piece(start, cur));
    out
}
