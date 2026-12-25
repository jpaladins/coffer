// SPDX-License-Identifier: GPL-3.0-or-later
//! NTFS indexes: B-trees whose root is in the MFT record and whose other
//! nodes are blocks of $INDEX_ALLOCATION. Used for directories and for the
//! indexes of security descriptors, object ids and reparse points.
use crate::bytes::{align8, corrupted, protect, put, r16, r32, r64, slice, unprotect, utf16_units};
use crate::core::Core;
use crate::inode::Inode;
use crate::record::{self, Attr, BITMAP, INDEX_ALLOCATION, INDEX_ROOT};
use crate::stream;
use crate::upcase;
use coffer_crypto::CofferError;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

const HAS_CHILD: u16 = 1;
const LAST: u16 = 2;
const MAX_DEPTH: usize = 32;
const MAX_BITMAP: u64 = 16 << 20;

pub(crate) const BY_NAME: u32 = 0x01;
pub(crate) const BY_U32: u32 = 0x10;
pub(crate) const BY_HASH: u32 = 0x12;
pub(crate) const BY_U32S: u32 = 0x13;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    /// File reference (directories) or position of the data (other indexes).
    pub head: [u8; 8],
    /// The key and, in other indexes, its data.
    pub body: Vec<u8>,
    pub key_len: usize,
    /// Block with the entries that come before this one.
    child: Option<u64>,
}

impl Entry {
    pub fn new(head: [u8; 8], body: Vec<u8>, key_len: usize) -> Self {
        Self {
            head,
            body,
            key_len,
            child: None,
        }
    }

    pub fn for_file(reference: u64, file_name: Vec<u8>) -> Self {
        let n = file_name.len();
        Self::new(reference.to_le_bytes(), file_name, n)
    }

    /// Entry of an index of [`BY_U32`], [`BY_HASH`] or [`BY_U32S`] keys.
    pub fn for_view(key: &[u8], data: &[u8], tail: &[u8]) -> Self {
        let mut head = [0u8; 8];
        put(&mut head, 0, &((16 + key.len()) as u16).to_le_bytes());
        put(&mut head, 2, &(data.len() as u16).to_le_bytes());
        Self::new(head, [key, data, tail].concat(), key.len())
    }

    pub fn reference(&self) -> u64 {
        u64::from_le_bytes(self.head)
    }

    pub fn key(&self) -> &[u8] {
        &self.body[..self.key_len]
    }

    /// Data of an entry made by [`Self::for_view`].
    pub fn data(&self) -> Result<&[u8], CofferError> {
        let at = usize::from(r16(&self.head, 0)?)
            .checked_sub(16)
            .ok_or_else(|| corrupted("bad index entry"))?;
        slice(&self.body, at, usize::from(r16(&self.head, 2)?))
    }

    fn len(&self) -> usize {
        align8(16 + self.body.len()) + if self.child.is_some() { 8 } else { 0 }
    }
}

/// Name inside a $FILE_NAME value.
pub(crate) fn name_of(file_name: &[u8]) -> Result<Vec<u16>, CofferError> {
    let n = usize::from(*file_name.get(64).unwrap_or(&0));
    Ok(utf16_units(slice(file_name, 66, 2 * n)?))
}

#[derive(Clone, Debug, Default)]
struct Node {
    entries: Vec<Entry>,
    /// Block with the entries that come after all of these.
    last: Option<u64>,
    usn: u16,
}

impl Node {
    fn child(&self, pos: usize) -> Option<u64> {
        match self.entries.get(pos) {
            Some(e) => e.child,
            None => self.last,
        }
    }

    fn set_child(&mut self, pos: usize, c: Option<u64>) {
        match self.entries.get_mut(pos) {
            Some(e) => e.child = c,
            None => self.last = c,
        }
    }

    fn len(&self) -> usize {
        self.entries.iter().map(Entry::len).sum::<usize>()
            + 16
            + if self.last.is_some() { 8 } else { 0 }
    }

    /// Entries starting at the index header `h` of `b`.
    fn parse(b: &[u8], h: usize) -> Result<Self, CofferError> {
        let end = h
            .checked_add(r32(b, h + 4)? as usize)
            .filter(|e| *e <= b.len())
            .ok_or_else(|| corrupted("bad index block"))?;
        let mut pos = h
            .checked_add(r32(b, h)? as usize)
            .ok_or_else(|| corrupted("bad index block"))?;
        let mut node = Self::default();
        loop {
            let area = b
                .get(pos..end)
                .ok_or_else(|| corrupted("bad index block"))?;
            let len = usize::from(r16(area, 8)?);
            let flags = r16(area, 12)?;
            let raw = slice(area, 0, len)?;
            if len < 16 || !len.is_multiple_of(8) {
                return Err(corrupted("bad index entry"));
            }
            let (body_end, child) = if flags & HAS_CHILD != 0 {
                (len - 8, Some(r64(raw, len - 8)?))
            } else {
                (len, None)
            };
            if flags & LAST != 0 {
                node.last = child;
                break;
            }
            let key_len = usize::from(r16(raw, 10)?);
            let body = raw
                .get(16..body_end)
                .filter(|b| key_len > 0 && key_len <= b.len())
                .ok_or_else(|| corrupted("bad index entry"))?;
            let mut head = [0u8; 8];
            head.copy_from_slice(slice(raw, 0, 8)?);
            node.entries.push(Entry {
                head,
                body: body.to_vec(),
                key_len,
                child,
            });
            pos += len;
        }
        let inner = node.last.is_some();
        if node.entries.iter().any(|e| e.child.is_some() != inner) {
            return Err(corrupted("bad index block"));
        }
        Ok(node)
    }

    /// Index header plus entries; `first` is where entries start after it.
    fn build(&self, first: usize, allocated: usize) -> Vec<u8> {
        let mut b = vec![0u8; first];
        for e in &self.entries {
            let at = b.len();
            b.resize(at + e.len(), 0);
            put(&mut b, at, &e.head);
            put(&mut b, at + 8, &(e.len() as u16).to_le_bytes());
            put(&mut b, at + 10, &(e.key_len as u16).to_le_bytes());
            put(&mut b, at + 16, &e.body);
            if let Some(c) = e.child {
                put(&mut b, at + 12, &HAS_CHILD.to_le_bytes());
                let end = b.len();
                put(&mut b, end - 8, &c.to_le_bytes());
            }
        }
        let at = b.len();
        let (len, flags) = match self.last {
            Some(_) => (24, LAST | HAS_CHILD),
            None => (16, LAST),
        };
        b.resize(at + len, 0);
        put(&mut b, at + 8, &(len as u16).to_le_bytes());
        put(&mut b, at + 12, &flags.to_le_bytes());
        if let Some(c) = self.last {
            put(&mut b, at + 16, &c.to_le_bytes());
        }
        let used = b.len() as u32;
        put(&mut b, 0, &(first as u32).to_le_bytes());
        put(&mut b, 4, &used.to_le_bytes());
        put(
            &mut b,
            8,
            &(allocated.max(used as usize) as u32).to_le_bytes(),
        );
        b[12] = u8::from(self.last.is_some());
        b
    }
}

/// $INDEX_ROOT of an empty index.
pub(crate) fn empty_root(of: u32, collation: u32, block: u32, cluster: u32) -> Vec<u8> {
    root_value(of, collation, block, cluster, &Node::default())
}

/// $INDEX_ROOT holding `entries`, already in order.
pub(crate) fn small_root(of: u32, collation: u32, size: u32, entries: Vec<Entry>) -> Vec<u8> {
    let n = Node {
        entries,
        ..Node::default()
    };
    root_value(of, collation, size, size, &n)
}

fn root_value(of: u32, collation: u32, block: u32, cluster: u32, n: &Node) -> Vec<u8> {
    let mut v = vec![0u8; 16];
    put(&mut v, 0, &of.to_le_bytes());
    put(&mut v, 4, &collation.to_le_bytes());
    put(&mut v, 8, &block.to_le_bytes());
    v[12] = (block / vcn_unit(block, cluster)) as u8;
    v.extend(n.build(16, 0));
    v
}

/// Blocks are numbered in clusters, or in sectors if smaller than a cluster.
fn vcn_unit(block: u32, cluster: u32) -> u32 {
    if cluster <= block {
        cluster
    } else {
        512
    }
}

/// An index opened for reading.
pub(crate) struct Index<'a> {
    c: &'a Core,
    blocks: Option<&'a Attr>,
    #[cfg(test)]
    map: Option<&'a Attr>,
    root: Node,
    geo: Geometry,
}

#[derive(Clone, Copy)]
struct Geometry {
    of: u32,
    collation: u32,
    block: u32,
    unit: u64,
}

impl Geometry {
    fn parse(c: &Core, root: &[u8]) -> Result<Self, CofferError> {
        let block = r32(root, 8)?;
        if !(512..=65536).contains(&block) || !block.is_power_of_two() {
            return Err(corrupted("bad index block size"));
        }
        Ok(Self {
            of: r32(root, 0)?,
            collation: r32(root, 4)?,
            block,
            unit: u64::from(vcn_unit(block, c.boot.cluster)),
        })
    }

    fn offset(&self, vcn: u64) -> Result<u64, CofferError> {
        vcn.checked_mul(self.unit)
            .filter(|o| o.is_multiple_of(u64::from(self.block)))
            .ok_or_else(|| corrupted("bad index block number"))
    }

    /// Where entries start, from the index header.
    fn first(&self) -> usize {
        align8(0x28 + 2 * (self.block as usize / 512 + 1)) - 0x18
    }

    fn capacity(&self) -> usize {
        self.block as usize - 0x18 - self.first()
    }

    fn compare(&self, up: &[u16], a: &[u8], b: &[u8]) -> Result<Ordering, CofferError> {
        let words = |k: &[u8]| -> Vec<u32> {
            k.as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect()
        };
        match self.collation {
            BY_NAME => Ok(upcase::compare(up, &name_of(a)?, &name_of(b)?, true)),
            BY_U32 | BY_HASH | BY_U32S => Ok(words(a).cmp(&words(b))),
            _ => Err(CofferError::Unsupported("NTFS index order".into())),
        }
    }
}

fn read_block(
    c: &Core,
    blocks: Option<&Attr>,
    geo: &Geometry,
    vcn: u64,
) -> Result<Node, CofferError> {
    let a = blocks.ok_or_else(|| corrupted("missing index blocks"))?;
    let mut raw = vec![0u8; geo.block as usize];
    if stream::read(c, a, c.cs, geo.offset(vcn)?, &mut raw)? < raw.len() {
        return Err(corrupted("index block outside the index"));
    }
    let usn = unprotect(&mut raw, b"INDX")?;
    if r64(&raw, 16)? != vcn {
        return Err(corrupted("wrong index block"));
    }
    let mut n = Node::parse(&raw, 0x18)?;
    n.usn = usn;
    Ok(n)
}

impl<'a> Index<'a> {
    pub fn open(c: &'a Core, ino: &'a Inode, name: &str) -> Result<Self, CofferError> {
        let root = ino
            .attr(INDEX_ROOT, name)
            .and_then(Attr::value)
            .ok_or_else(|| corrupted("missing index"))?;
        Ok(Self {
            geo: Geometry::parse(c, root)?,
            root: Node::parse(root, 16)?,
            blocks: ino.attr(INDEX_ALLOCATION, name),
            #[cfg(test)]
            map: ino.attr(BITMAP, name),
            c,
        })
    }

    /// Looks for a file name: the exact one first, then ignoring case.
    pub fn find_name(&self, name: &[u16]) -> Result<Option<Entry>, CofferError> {
        let hit = self.search(|e| {
            Ok(upcase::compare(
                &self.c.upcase,
                name,
                &name_of(e.key())?,
                true,
            ))
        })?;
        match hit {
            Some(e) => Ok(Some(e)),
            None => self.search(|e| {
                Ok(upcase::compare(
                    &self.c.upcase,
                    name,
                    &name_of(e.key())?,
                    false,
                ))
            }),
        }
    }

    pub fn find(&self, key: &[u8]) -> Result<Option<Entry>, CofferError> {
        self.search(|e| self.geo.compare(&self.c.upcase, key, e.key()))
    }

    /// `cmp` tells how what is wanted compares to an entry.
    fn search(
        &self,
        cmp: impl Fn(&Entry) -> Result<Ordering, CofferError>,
    ) -> Result<Option<Entry>, CofferError> {
        let mut node = self.root.clone();
        for _ in 0..MAX_DEPTH {
            let mut child = node.last;
            for e in &node.entries {
                match cmp(e)? {
                    Ordering::Equal => return Ok(Some(e.clone())),
                    Ordering::Less => {
                        child = e.child;
                        break;
                    }
                    Ordering::Greater => {}
                }
            }
            match child {
                Some(v) => node = read_block(self.c, self.blocks, &self.geo, v)?,
                None => return Ok(None),
            }
        }
        Err(corrupted("index too deep"))
    }

    /// All entries, in no particular order.
    pub fn all(&self) -> Result<Vec<Entry>, CofferError> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut todo = vec![self.root.clone()];
        while let Some(n) = todo.pop() {
            for v in n.entries.iter().filter_map(|e| e.child).chain(n.last) {
                if !seen.insert(v) {
                    return Err(corrupted("index block used twice"));
                }
                todo.push(read_block(self.c, self.blocks, &self.geo, v)?);
            }
            out.extend(n.entries);
        }
        Ok(out)
    }

    /// Tests: order of the entries, and blocks marked as used.
    #[cfg(test)]
    pub fn check_order(&self, less: &dyn Fn(&[u8], &[u8]) -> bool) -> Result<(), CofferError> {
        fn walk(
            i: &Index,
            n: &Node,
            keys: &mut Vec<Vec<u8>>,
            used: &mut u64,
        ) -> Result<(), CofferError> {
            for p in 0..=n.entries.len() {
                if let Some(v) = n.child(p) {
                    *used += 1;
                    walk(i, &read_block(i.c, i.blocks, &i.geo, v)?, keys, used)?;
                }
                keys.extend(n.entries.get(p).map(|e| e.key().to_vec()));
            }
            Ok(())
        }
        let (mut keys, mut used) = (Vec::new(), 0);
        walk(self, &self.root, &mut keys, &mut used)?;
        if !keys.windows(2).all(|w| less(&w[0], &w[1])) {
            return Err(corrupted("entries out of order"));
        }
        let marked: u64 = match self.map {
            Some(a) => stream::read_all(self.c, a, self.c.cs, MAX_BITMAP)?
                .iter()
                .map(|b| u64::from(b.count_ones()))
                .sum(),
            None => 0,
        };
        if marked != used {
            return Err(corrupted(&format!("{used} index blocks, {marked} marked")));
        }
        Ok(())
    }

    pub fn is_empty(&self) -> Result<bool, CofferError> {
        if !self.root.entries.is_empty() {
            return Ok(false);
        }
        Ok(self.root.last.is_none() || self.all()?.is_empty())
    }
}

/// Position in a node: (block, None for the root; child or entry index).
type Path = Vec<(Option<u64>, usize)>;

/// An index being changed. Nodes are kept in memory until [`Self::finish`].
struct Tree<'a> {
    c: &'a mut Core,
    ino: &'a mut Inode,
    name: &'a str,
    geo: Geometry,
    nodes: HashMap<Option<u64>, Node>,
    changed: HashSet<Option<u64>>,
    /// One bit per block of $INDEX_ALLOCATION.
    used: Vec<u8>,
    blocks: u64,
}

impl<'a> Tree<'a> {
    fn open(c: &'a mut Core, ino: &'a mut Inode, name: &'a str) -> Result<Self, CofferError> {
        let root = ino
            .attr(INDEX_ROOT, name)
            .and_then(Attr::value)
            .ok_or_else(|| corrupted("missing index"))?;
        let geo = Geometry::parse(c, root)?;
        let node = Node::parse(root, 16)?;
        let blocks = ino
            .attr(INDEX_ALLOCATION, name)
            .map_or(0, |a| a.size() / u64::from(geo.block));
        let mut used = match ino.attr(BITMAP, name) {
            Some(a) => stream::read_all(c, a, c.cs, MAX_BITMAP)?,
            None => Vec::new(),
        };
        if (used.len() as u64) * 8 < blocks {
            return Err(corrupted("the index bitmap is too small"));
        }
        used.resize(align8(used.len()), 0);
        Ok(Self {
            c,
            ino,
            name,
            geo,
            nodes: HashMap::from([(None, node)]),
            changed: HashSet::new(),
            used,
            blocks,
        })
    }

    fn node(&mut self, id: Option<u64>) -> Result<&mut Node, CofferError> {
        if !self.nodes.contains_key(&id) {
            let vcn = id.ok_or_else(|| corrupted("missing index"))?;
            let n = read_block(
                self.c,
                self.ino.attr(INDEX_ALLOCATION, self.name),
                &self.geo,
                vcn,
            )?;
            self.nodes.insert(id, n);
        }
        self.nodes
            .get_mut(&id)
            .ok_or_else(|| corrupted("missing index"))
    }

    fn edit(&mut self, id: Option<u64>) -> Result<&mut Node, CofferError> {
        self.changed.insert(id);
        self.node(id)
    }

    /// Goes to where `key` is or should be.
    fn find(&mut self, key: &[u8]) -> Result<(Path, bool), CofferError> {
        let geo = self.geo;
        let mut path = Path::new();
        let mut id = None;
        while path.len() < MAX_DEPTH {
            self.node(id)?;
            let n = &self.nodes[&id];
            let mut pos = n.entries.len();
            for (i, e) in n.entries.iter().enumerate() {
                match geo.compare(&self.c.upcase, key, e.key())? {
                    Ordering::Equal => {
                        path.push((id, i));
                        return Ok((path, true));
                    }
                    Ordering::Less => {
                        pos = i;
                        break;
                    }
                    Ordering::Greater => {}
                }
            }
            path.push((id, pos));
            match n.child(pos) {
                Some(v) => id = Some(v),
                None => return Ok((path, false)),
            }
        }
        Err(corrupted("index too deep"))
    }

    fn new_block(&mut self, n: Node) -> Result<u64, CofferError> {
        let per = u64::from(self.geo.block);
        let free = (0..self.blocks).find(|i| self.used[(i / 8) as usize] & (1 << (i % 8)) == 0);
        let i = match free {
            Some(i) => i,
            None => {
                let i = self.blocks;
                self.grow()?;
                i
            }
        };
        self.used[(i / 8) as usize] |= 1 << (i % 8);
        let vcn = i * per / self.geo.unit;
        self.nodes.insert(Some(vcn), n);
        self.changed.insert(Some(vcn));
        Ok(vcn)
    }

    /// Adds blocks: more at a time as the directory grows.
    fn grow(&mut self) -> Result<(), CofferError> {
        let per = u64::from(self.geo.block);
        let cs = self.c.cs;
        let want = (self.blocks / 4).clamp(1, 64) * per;
        let old = self.ino.attr(INDEX_ALLOCATION, self.name);
        let hint = old
            .and_then(|a| a.runs().last())
            .and_then(|r| r.lcn.map(|l| l + r.len));
        let exists = old.is_some();
        let room = old.map_or(0, stream::allocated) * cs;
        let size = self.blocks * per + want;
        let need = stream::clusters_of(size.saturating_sub(room), cs);
        let new = self.c.alloc(need, hint)?;
        self.c.zero_direct(&new, 0, need * cs)?;
        if exists {
            self.ino
                .extend_stream(INDEX_ALLOCATION, self.name, &new, size, cs)?;
        } else {
            let a = Attr::non_resident(INDEX_ALLOCATION, self.name, size, cs, new);
            self.ino.set(a);
        }
        self.blocks = size / per;
        let bytes = align8(self.blocks.div_ceil(8) as usize);
        self.used.resize(self.used.len().max(bytes), 0);
        Ok(())
    }

    fn free_block(&mut self, id: Option<u64>) -> Result<(), CofferError> {
        if let Some(vcn) = id {
            let i = self.geo.offset(vcn)? / u64::from(self.geo.block);
            if let Some(b) = self.used.get_mut((i / 8) as usize) {
                *b &= !(1 << (i % 8));
            }
            self.nodes.remove(&id);
            self.changed.remove(&id);
        }
        Ok(())
    }

    /// Whether the root can stay as it is inside the MFT record.
    fn root_fits(&mut self) -> Result<bool, CofferError> {
        let len = {
            let n = self.node(None)?;
            if n.entries.is_empty() {
                return Ok(true);
            }
            n.len()
        };
        let name = self.name;
        let others: usize = self
            .ino
            .attrs
            .iter()
            .filter(|a| !a.is(INDEX_ROOT, name))
            .map(Attr::stored_len)
            .sum();
        // Room for the attributes a large index adds, once and for all.
        let extra = if self.ino.attr(INDEX_ALLOCATION, name).is_none() {
            0
        } else {
            32
        };
        let used = others + extra + 0x18 + align8(2 * name.len()) + 32 + len;
        Ok(used <= record::capacity(self.c.boot.record as usize))
    }

    fn insert(&mut self, mut e: Entry) -> Result<(), CofferError> {
        e.child = None;
        let (path, found) = self.find(e.key())?;
        if found {
            return Err(CofferError::AlreadyExists("index entry".into()));
        }
        let (id, pos) = *path.last().ok_or_else(|| corrupted("empty index path"))?;
        self.edit(id)?.entries.insert(pos, e);
        self.balance(path)
    }

    /// Splits the nodes of `path` that became too large, from the bottom.
    fn balance(&mut self, mut path: Path) -> Result<(), CofferError> {
        let cap = self.geo.capacity();
        while let Some((id, _)) = path.pop() {
            if id.is_none() {
                if self.root_fits()? {
                    return Ok(());
                }
                // The root moves to a block of its own, one level down.
                let old = std::mem::take(self.edit(None)?);
                let vcn = self.new_block(Node { usn: 0, ..old })?;
                self.edit(None)?.last = Some(vcn);
                path = vec![(None, 0), (Some(vcn), 0)];
                continue;
            }
            if self.node(id)?.len() <= cap {
                return Ok(());
            }
            let n = self.edit(id)?;
            let half = n.len() / 2;
            let mut at = 0;
            let mut sum = 0;
            while at + 2 < n.entries.len() && sum + n.entries[at].len() < half {
                sum += n.entries[at].len();
                at += 1;
            }
            // At least one entry on each side of the one that goes up.
            let at = at.max(1);
            if at + 1 >= n.entries.len() {
                return Err(corrupted("index entry too large"));
            }
            let right = Node {
                entries: n.entries.split_off(at + 1),
                last: n.last,
                usn: 0,
            };
            let mut up = n
                .entries
                .pop()
                .ok_or_else(|| corrupted("index entry too large"))?;
            n.last = up.child;
            up.child = id;
            let right = self.new_block(right)?;
            let (parent, pos) = *path.last().ok_or_else(|| corrupted("bad index path"))?;
            let p = self.edit(parent)?;
            p.set_child(pos, Some(right));
            p.entries.insert(pos, up);
        }
        Ok(())
    }

    fn remove(&mut self, key: &[u8]) -> Result<(), CofferError> {
        let missing = || corrupted("index entry not found");
        let (path, found) = self.find(key)?;
        if !found {
            return Err(missing());
        }
        let (id, pos) = *path.last().ok_or_else(missing)?;
        let Some(mut below) = self.node(id)?.child(pos) else {
            return self.remove_leaf(path);
        };
        // Its place is taken by the entry just before it, which is in a leaf.
        let mut before = None;
        for _ in 0..MAX_DEPTH {
            let n = self.node(Some(below))?;
            match n.last {
                Some(v) => below = v,
                None => {
                    before = n.entries.last().cloned();
                    break;
                }
            }
        }
        let before = before.ok_or_else(|| corrupted("empty index block"))?;
        let (p, found) = self.find(before.key())?;
        if !found {
            return Err(missing());
        }
        self.remove_leaf(p)?;
        // Emptying the leaf may have moved the entry to remove.
        let (path, found) = self.find(key)?;
        if !found {
            return Err(missing());
        }
        let (id, pos) = *path.last().ok_or_else(missing)?;
        if self.node(id)?.child(pos).is_none() {
            self.remove_leaf(path)?;
            return self.insert(before);
        }
        let n = self.edit(id)?;
        let child = n.child(pos);
        n.entries[pos] = Entry { child, ..before };
        self.balance(path)
    }

    /// Removes the entry at the end of `path`, which has no child.
    fn remove_leaf(&mut self, mut path: Path) -> Result<(), CofferError> {
        let bad = || corrupted("bad index path");
        let (id, pos) = path.pop().ok_or_else(bad)?;
        let n = self.edit(id)?;
        if pos >= n.entries.len() {
            return Err(bad());
        }
        n.entries.remove(pos);
        let mut empty = n.entries.is_empty();
        let mut id = id;
        while empty && id.is_some() {
            // Free the block; the entry next to it goes to another leaf.
            self.free_block(id)?;
            let (parent, pos) = path.pop().ok_or_else(bad)?;
            let p = self.edit(parent)?;
            let moved = if pos < p.entries.len() {
                Some(p.entries.remove(pos))
            } else {
                let e = p.entries.pop();
                p.last = e.as_ref().and_then(|e| e.child);
                e
            };
            empty = p.entries.is_empty() && p.last.is_none();
            let alone = if p.entries.is_empty() && parent.is_some() {
                p.last
            } else {
                None
            };
            if let Some(below) = alone {
                // Only one child left: it takes the place of its parent.
                let n = self.node(Some(below))?.clone();
                self.free_block(Some(below))?;
                let p = self.edit(parent)?;
                p.entries = n.entries;
                p.last = n.last;
            }
            id = parent;
            if let Some(e) = moved {
                return self.insert(e);
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<(), CofferError> {
        let Self {
            c,
            ino,
            name,
            geo,
            mut nodes,
            changed,
            used,
            ..
        } = self;
        if changed.is_empty() {
            return Ok(());
        }
        let root = nodes
            .remove(&None)
            .ok_or_else(|| corrupted("missing index"))?;
        let value = root_value(geo.of, geo.collation, geo.block, c.boot.cluster, &root);
        if let Some(v) = ino.attr_mut(INDEX_ROOT, name).and_then(Attr::value_mut) {
            *v = value;
        }
        if root.last.is_none() {
            // Everything is in the root again.
            for ty in [INDEX_ALLOCATION, BITMAP] {
                if let Some(a) = ino.attr(ty, name) {
                    c.release(a.runs())?;
                }
                ino.attrs.retain(|a| !a.is(ty, name));
            }
            return c.store(ino);
        }
        let blocks = ino
            .attr(INDEX_ALLOCATION, name)
            .cloned()
            .ok_or_else(|| corrupted("missing index blocks"))?;
        for vcn in changed.into_iter().flatten() {
            let Some(n) = nodes.get(&Some(vcn)) else {
                continue;
            };
            let mut b = vec![0u8; 0x18];
            put(&mut b, 0, b"INDX");
            put(&mut b, 16, &vcn.to_le_bytes());
            b.extend(n.build(geo.first(), geo.block as usize - 0x18));
            if b.len() > geo.block as usize {
                return Err(corrupted("index block too large"));
            }
            b.resize(geo.block as usize, 0);
            protect(&mut b, 0x28, n.usn);
            c.put_stream(&blocks, geo.offset(vcn)?, &b)?;
        }
        put_bitmap(c, ino, name, used)?;
        c.store(ino)
    }
}

/// Stores the block bitmap: in the record while small, then in clusters.
fn put_bitmap(c: &mut Core, ino: &mut Inode, name: &str, used: Vec<u8>) -> Result<(), CofferError> {
    const MAX_RESIDENT: usize = 64;
    let len = used.len() as u64;
    match ino.attr(BITMAP, name).cloned() {
        Some(a) if a.value().is_none() => {
            let room = stream::allocated(&a) * c.cs;
            let mut more = Vec::new();
            if len > room {
                more = c.alloc(stream::clusters_of(len - room, c.cs), None)?;
                c.zero_direct(&more, 0, stream::clusters_of(len - room, c.cs) * c.cs)?;
            }
            ino.extend_stream(BITMAP, name, &more, len, c.cs)?;
            match ino.attr(BITMAP, name).cloned() {
                Some(a) => c.put_stream(&a, 0, &used),
                None => Ok(()),
            }
        }
        _ if used.len() <= MAX_RESIDENT => {
            ino.set(Attr::resident(BITMAP, name, used));
            Ok(())
        }
        _ => {
            let n = stream::clusters_of(len, c.cs);
            let runs = c.alloc(n, None)?;
            c.zero_direct(&runs, 0, n * c.cs)?;
            let a = Attr::non_resident(BITMAP, name, len, c.cs, runs);
            c.put_stream(&a, 0, &used)?;
            ino.set(a);
            Ok(())
        }
    }
}

/// Inserts `e` in the index `name` of `ino` and stores the file.
pub(crate) fn insert(
    c: &mut Core,
    ino: &mut Inode,
    name: &str,
    e: Entry,
) -> Result<(), CofferError> {
    let mut t = Tree::open(c, ino, name)?;
    t.insert(e)?;
    t.finish()
}

pub(crate) fn remove(
    c: &mut Core,
    ino: &mut Inode,
    name: &str,
    key: &[u8],
) -> Result<(), CofferError> {
    let mut t = Tree::open(c, ino, name)?;
    t.remove(key)?;
    t.finish()
}

/// Replaces keys with others that differ only in what does not count for
/// the order (sizes and times copied from a file).
pub(crate) fn update(
    c: &mut Core,
    ino: &mut Inode,
    name: &str,
    keys: &[Vec<u8>],
) -> Result<(), CofferError> {
    let mut t = Tree::open(c, ino, name)?;
    for k in keys {
        let (path, found) = t.find(k)?;
        let (id, pos) = *path
            .last()
            .filter(|_| found)
            .ok_or_else(|| corrupted("index entry not found"))?;
        match t.edit(id)?.entries.get_mut(pos) {
            Some(e) if e.key_len == k.len() => e.body[..k.len()].copy_from_slice(k),
            _ => return Err(corrupted("index entry not found")),
        }
    }
    t.finish()
}
