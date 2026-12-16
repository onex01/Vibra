//! Read-only, single-device Btrfs. Disk format: Btrfs on-disk
//! format specification; no kernel code from other projects is used here.
//! See docs/btrfs.md for admission rules and coverage.
use super::disk::DiskIo;
use super::slot::IoSlot;
use super::vfs::{
    DirEntry, File, FileMetadata, FileSystem, FileType, FsError, Permissions, SeekFrom,
};
use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};

const SECTOR: usize = 4096;
const SUPER: u64 = 65536;
const MAGIC: &[u8] = b"_BHRfS_M";
const HEADER: usize = 101;
const MAX_CHUNKS: usize = 8192;
const MAX_ENTRIES: usize = 8192;
const MAX_BLOCKS: usize = 8192;
const MAX_EXTENTS: usize = 8192;
const CHUNK: u8 = 228;
const ROOT: u8 = 132;
const ROOT_BACKREF: u8 = 144;
const ROOT_REF: u8 = 156;
const INODE: u8 = 1;
const DIR_INDEX: u8 = 96;
const DIR_TYPE: u8 = 2;
const FIRST_FREE_OBJECTID: u64 = 256;
const LAST_FREE_OBJECTID: u64 = u64::MAX - 255;
const FILE_EXTENT: u8 = 108;
const CSUM: u8 = 128;
const CSUM_OBJECT: u64 = u64::MAX - 9;
const NO_HOLES: u64 = 1 << 9;
const CORRUPT: FsError = FsError::IoError;

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

const fn crc_table() -> [u32; 256] {
    let mut t = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut r = i as u32;
        let mut j = 0;
        while j < 8 {
            r = (r >> 1) ^ if r & 1 != 0 { 0x82f6_3b78 } else { 0 };
            j += 1;
        }
        t[i] = r;
        i += 1;
    }
    t
}
static CRC_TABLE: [u32; 256] = crc_table();
fn crc32c(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |crc, &b| {
        (crc >> 8) ^ CRC_TABLE[((crc as u8) ^ b) as usize]
    })
}
fn valid_crc(block: &[u8]) -> bool {
    u32_at(block, 0) == crc32c(&block[32..])
}
fn aligned(n: u64) -> bool {
    n % SECTOR as u64 == 0
}
fn csum_end(start: u64, item: &[u8]) -> Result<u64, FsError> {
    if !aligned(start) || item.is_empty() || item.len() % 4 != 0 {
        return Err(CORRUPT);
    }
    start.checked_add((item.len() / 4) as u64 * SECTOR as u64).ok_or(CORRUPT)
}
fn cancelled() -> Result<(), FsError> {
    if crate::poll_cancel() {
        Err(FsError::Cancelled)
    } else {
        Ok(())
    }
}
fn push<T>(v: &mut Vec<T>, item: T, max: usize) -> Result<(), FsError> {
    if v.len() >= max {
        return Err(FsError::ResourceLimit);
    }
    v.try_reserve(1).map_err(|_| FsError::ResourceLimit)?;
    v.push(item);
    Ok(())
}
fn zeros(n: usize) -> Result<Vec<u8>, FsError> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| FsError::ResourceLimit)?;
    v.resize(n, 0);
    Ok(v)
}

pub fn has_magic(disk: &mut dyn DiskIo) -> bool {
    let mut head = [0; 512];
    disk.read(SUPER / 512, &mut head).is_ok() && &head[64..72] == MAGIC
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Key(u64, u8, u64);
impl Key {
    fn parse(b: &[u8]) -> Self {
        Self(u64_at(b, 0), b[8], u64_at(b, 9))
    }
}
#[derive(Clone, Copy)]
struct Tree {
    logical: u64,
    generation: u64,
    owner: u64,
    level: u8,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Chunk {
    logical: u64,
    len: u64,
    physical: u64,
    mirror: Option<u64>,
    kind: u64,
}

struct Volume {
    disk: IoSlot<Box<dyn DiskIo>>,
    fsid: [u8; 16],
    devid: u64,
    dev_uuid: [u8; 16],
    bytes: u64,
    node_size: usize,
    chunks: Vec<Chunk>,
}
impl Volume {
    fn parse_chunk(&self, key: Key, b: &[u8]) -> Result<Chunk, FsError> {
        if key.0 != 256 || key.1 != CHUNK || b.len() < 48 {
            return Err(CORRUPT);
        }
        let ty = u64_at(b, 24);
        let kind = ty & 7;
        let count = match ty & !7 {
            0 => 1,
            32 => 2, // DUP: two offsets on the same device
            _ => return Err(FsError::NotSupported),
        };
        if !matches!(kind, 1 | 2 | 4 | 5)
            || b.len() != 48 + count * 32
            || u32_at(b, 40) as usize != SECTOR
            || u16_at(b, 44) as usize != count
        {
            return Err(CORRUPT);
        }
        let len = u64_at(b, 0);
        if len == 0 || !aligned(len) || !aligned(key.2) || key.2.checked_add(len).is_none() {
            return Err(CORRUPT);
        }
        let stripe = |at| {
            let physical = u64_at(b, at + 8);
            if u64_at(b, at) != self.devid
                || b[at + 16..at + 32] != self.dev_uuid
                || physical < 1024 * 1024
                || !aligned(physical)
                || physical.checked_add(len).is_none_or(|e| e > self.bytes)
            {
                return Err(CORRUPT);
            }
            Ok(physical)
        };
        let physical = stripe(48)?;
        let mirror = if count == 2 {
            let second = stripe(80)?;
            if physical.abs_diff(second) < len {
                return Err(CORRUPT);
            }
            Some(second)
        } else {
            None
        };
        Ok(Chunk {
            logical: key.2,
            len,
            physical,
            mirror,
            kind,
        })
    }

    fn read_logical(&self, logical: u64, out: &mut [u8], kind: u64) -> Result<(), FsError> {
        if !aligned(logical) || !aligned(out.len() as u64) {
            return Err(CORRUPT);
        }
        let idx = self.chunks.partition_point(|c| c.logical <= logical);
        let c = self
            .chunks
            .get(idx.checked_sub(1).ok_or(CORRUPT)?)
            .ok_or(CORRUPT)?;
        let offset = logical - c.logical;
        if c.kind & kind == 0
            || offset
                .checked_add(out.len() as u64)
                .is_none_or(|end| end > c.len)
        {
            return Err(CORRUPT);
        }
        self.disk
            .with(|disk| disk.read((c.physical + offset) / 512, out))
    }

    fn block(&self, t: Tree, first: Option<Key>, upper: Option<Key>) -> Result<Block, FsError> {
        cancelled()?;
        if t.level > 7 || t.generation == 0 {
            return Err(CORRUPT);
        }
        let mut bytes = zeros(self.node_size)?;
        self.read_logical(t.logical, &mut bytes, if t.owner == 3 { 2 } else { 4 })?;
        if !valid_crc(&bytes)
            || bytes[32..48] != self.fsid
            || u64_at(&bytes, 48) != t.logical
            || u64_at(&bytes, 80) != t.generation
            || u64_at(&bytes, 88) != t.owner
            || bytes[100] != t.level
        {
            return Err(CORRUPT);
        }
        let n = u32_at(&bytes, 96) as usize;
        let stride = if t.level == 0 { 25 } else { 33 };
        let data_start = HEADER + n * stride;
        if data_start > bytes.len() || (n == 0 && (first.is_some() || t.level != 0)) {
            return Err(CORRUPT);
        }
        let block = Block { bytes, n, stride };
        let mut previous = None;
        let mut data_end = block.bytes.len();
        for i in 0..n {
            let key = block.key(i);
            if previous.is_some_and(|k| k >= key)
                || (i == 0 && first.is_some_and(|k| k != key))
                || upper.is_some_and(|k| key >= k)
            {
                return Err(CORRUPT);
            }
            previous = Some(key);
            if t.level == 0 {
                let data = block.range(i);
                if data.start < data_start || data.end > data_end {
                    return Err(CORRUPT);
                }
                data_end = data.start;
            }
        }
        Ok(block)
    }

    fn scan(
        &self,
        tree: Tree,
        from: Key,
        to: Key,
        mut visit: impl FnMut(Key, &[u8]) -> Result<(), FsError>,
    ) -> Result<(), FsError> {
        let mut budget = MAX_BLOCKS;
        self.scan_block(tree, (None, None), (from, to), &mut budget, &mut visit)
    }

    // Follow only children intersecting the requested range. Every child
    // level decreases and its first key and generation must match its pointer.
    fn scan_block(
        &self,
        t: Tree,
        (first, upper): (Option<Key>, Option<Key>),
        (from, to): (Key, Key),
        budget: &mut usize,
        visit: &mut impl FnMut(Key, &[u8]) -> Result<(), FsError>,
    ) -> Result<(), FsError> {
        *budget = budget.checked_sub(1).ok_or(FsError::ResourceLimit)?;
        let block = self.block(t, first, upper)?;
        for i in 0..block.n {
            let key = block.key(i);
            if key > to {
                break;
            }
            if t.level == 0 {
                if key >= from {
                    visit(key, block.item(i))?;
                }
            } else {
                let next = block.next(i).or(upper);
                if next.is_some_and(|limit| limit <= from) {
                    continue;
                }
                let child = block.child(i, t)?;
                self.scan_block(child, (Some(key), next), (from, to), budget, visit)?;
            }
        }
        Ok(())
    }

    fn floor(&self, mut t: Tree, key: Key) -> Result<Option<(Block, usize)>, FsError> {
        let (mut first, mut upper) = (None, None);
        loop {
            let block = self.block(t, first, upper)?;
            let (mut lo, mut hi) = (0, block.n);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if block.key(mid) <= key {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            let Some(i) = lo.checked_sub(1) else {
                return Ok(None);
            };
            if t.level == 0 {
                return Ok(Some((block, i)));
            }
            first = Some(block.key(i));
            upper = block.next(i).or(upper);
            t = block.child(i, t)?;
        }
    }

    fn exact(&self, tree: Tree, key: Key) -> Result<(Block, usize), FsError> {
        self.floor(tree, key)?
            .filter(|(block, i)| block.key(*i) == key)
            .ok_or(FsError::NotFound)
    }

    fn read_root(&self, roots: Tree, id: u64) -> Result<(Tree, u64), FsError> {
        let (block, idx) = self.exact(roots, Key(id, ROOT, 0)).map_err(missing_is_corrupt)?;
        let item = block.item(idx);
        if item.len() < 239 || u64_at(item, 160) > roots.generation || u32_at(item, 216) == 0 {
            return Err(CORRUPT);
        }
        Ok((
            Tree {
                generation: u64_at(item, 160),
                logical: u64_at(item, 176),
                owner: id,
                level: item[238],
            },
            u64_at(item, 168),
        ))
    }
}

struct Block {
    bytes: Vec<u8>,
    n: usize,
    stride: usize,
}
impl Block {
    fn descriptor(&self, i: usize) -> &[u8] {
        let off = HEADER + i * self.stride;
        &self.bytes[off..off + self.stride]
    }
    fn key(&self, i: usize) -> Key {
        Key::parse(self.descriptor(i))
    }
    fn next(&self, i: usize) -> Option<Key> {
        (i + 1 < self.n).then(|| self.key(i + 1))
    }
    fn range(&self, i: usize) -> core::ops::Range<usize> {
        let d = self.descriptor(i);
        let start = HEADER + u32_at(d, 17) as usize;
        start..start + u32_at(d, 21) as usize
    }
    fn item(&self, i: usize) -> &[u8] {
        &self.bytes[self.range(i)]
    }
    fn child(&self, i: usize, parent: Tree) -> Result<Tree, FsError> {
        let d = self.descriptor(i);
        let generation = u64_at(d, 25);
        if generation > parent.generation {
            return Err(CORRUPT);
        }
        Ok(Tree {
            logical: u64_at(d, 17),
            generation,
            level: parent.level - 1,
            ..parent
        })
    }
}

pub struct BtrfsFs {
    vol: Arc<Volume>,
    roots: Tree,
    files: Tree,
    csums: Tree,
    root: u64,
    no_holes: bool,
    identity: Option<(usize, u64)>,
}
impl BtrfsFs {
    pub fn new(mut disk: Box<dyn DiskIo>) -> Result<Self, FsError> {
        let mut sb = zeros(SECTOR)?;
        disk.read(SUPER / 512, &mut sb)?;
        if &sb[64..72] != MAGIC {
            return Err(FsError::NotSupported);
        }
        if u16_at(&sb, 196) != 0 {
            return Err(FsError::NotSupported);
        }
        if !valid_crc(&sb) || u64_at(&sb, 48) != SUPER {
            return Err(CORRUPT);
        }
        // Written primary super only; no replay, extra devices, metadata UUID,
        // default subvolume override or unknown incompat/RO feature bits.
        const INCOMPAT: u64 = (1 << 0) // mixed backrefs
            | (1 << 2) // mixed block groups
            | (1 << 3) | (1 << 4) // LZO/ZSTD may be present; encoded extents fail on open
            | (1 << 5) // big metadata
            | (1 << 6) // extref
            | (1 << 8) // skinny metadata
            | NO_HOLES;
        let incompat = u64_at(&sb, 188);
        if u64_at(&sb, 56) != 1
            || u64_at(&sb, 96) != 0
            || u64_at(&sb, 136) != 1
            || u32_at(&sb, 144) as usize != SECTOR
            || u64_at(&sb, 172) != 0
            || u64_at(&sb, 180) & !3 != 0
            || incompat & !INCOMPAT != 0
        {
            return Err(FsError::NotSupported);
        }
        let bytes = u64_at(&sb, 112);
        let node_size = u32_at(&sb, 148) as usize;
        if !(SECTOR..=65536).contains(&node_size)
            || !node_size.is_power_of_two()
            || bytes != u64_at(&sb, 209)
            || !aligned(bytes)
            || bytes < SUPER + SECTOR as u64
            || sb[283..299] != sb[32..48]
        {
            return Err(CORRUPT);
        }
        // Verify the stated volume fits this DiskIo partition window.
        let mut last = [0; 512];
        disk.read(bytes / 512 - 1, &mut last)?;
        let identity = disk.volume_id();
        let mut vol = Volume {
            disk: IoSlot::new(disk),
            fsid: sb[32..48].try_into().unwrap(),
            devid: u64_at(&sb, 201),
            dev_uuid: sb[267..283].try_into().unwrap(),
            bytes,
            node_size,
            chunks: Vec::new(),
        };
        let size = u32_at(&sb, 160) as usize;
        if size == 0 || size > 2048 {
            return Err(CORRUPT);
        }
        let mut array = &sb[811..811 + size];
        while !array.is_empty() {
            if array.len() < 17 + 48 {
                return Err(CORRUPT);
            }
            let n = 17 + 48 + usize::from(u16_at(array, 17 + 44)) * 32;
            let record = array.get(..n).ok_or(CORRUPT)?;
            let c = vol.parse_chunk(Key::parse(record), &record[17..])?;
            if c.kind != 2 {
                return Err(CORRUPT);
            }
            add_chunk(&mut vol.chunks, c)?;
            array = &array[n..];
        }
        let ct = Tree {
            logical: u64_at(&sb, 88),
            generation: u64_at(&sb, 164),
            owner: 3,
            level: sb[199],
        };
        let mut chunks = Vec::new();
        vol.scan(
            ct,
            Key(256, CHUNK, 0),
            Key(256, CHUNK, u64::MAX),
            |key, b| add_chunk(&mut chunks, vol.parse_chunk(key, b)?),
        )?;
        if !vol.chunks.iter().all(|c| {
            chunks
                .binary_search_by_key(&c.logical, |c| c.logical)
                .ok()
                .is_some_and(|idx| chunks[idx] == *c)
        }) {
            return Err(CORRUPT);
        }
        // Logical ranges were checked while inserting; no two physical
        // stripes (including DUP copies) may overlap, either.
        let mut physical = Vec::new();
        physical
            .try_reserve_exact(chunks.len() * 2)
            .map_err(|_| FsError::ResourceLimit)?;
        for c in &chunks {
            physical.push((c.physical, c.physical + c.len));
            if let Some(p) = c.mirror {
                physical.push((p, p + c.len));
            }
        }
        physical.sort_unstable();
        if physical.windows(2).any(|pair| pair[0].1 > pair[1].0) {
            return Err(CORRUPT);
        }
        vol.chunks = chunks;
        let roots = Tree {
            logical: u64_at(&sb, 80),
            generation: u64_at(&sb, 72),
            owner: 1,
            level: sb[198],
        };
        let (files, root) = vol.read_root(roots, 5)?;
        if root != FIRST_FREE_OBJECTID {
            return Err(CORRUPT);
        }
        let (csums, _) = vol.read_root(roots, 7)?;
        // Validate checksum ranges in key order, including at leaf boundaries.
        // A floor lookup or its cached item is unambiguous only after this pass.
        let mut previous_end = 0;
        vol.scan(csums, Key(CSUM_OBJECT, CSUM, 0), Key(CSUM_OBJECT, CSUM, u64::MAX), |key, item| {
            if key.2 < previous_end {
                return Err(CORRUPT);
            }
            previous_end = csum_end(key.2, item)?;
            Ok(())
        })?;
        let fs = Self {
            vol: Arc::new(vol),
            roots,
            files,
            root,
            csums,
            no_holes: incompat & NO_HOLES != 0,
            identity,
        };
        if fs.inode(files, root).map_err(missing_is_corrupt)?.kind != FileType::Directory {
            return Err(CORRUPT);
        }
        Ok(fs)
    }

    fn inode(&self, tree: Tree, oid: u64) -> Result<Inode, FsError> {
        let (block, i) = self.vol.exact(tree, Key(oid, INODE, 0))?;
        let b = block.item(i);
        if b.len() != 160 {
            return Err(CORRUPT);
        }
        let mode = u32_at(b, 52);
        let kind = match mode & 0xf000 {
            0x8000 => FileType::File,
            0x4000 => FileType::Directory,
            0xa000 => FileType::Symlink,
            _ => FileType::Device,
        };
        Ok(Inode {
            tree,
            oid,
            kind,
            permissions: Permissions::new(mode as u16),
            uid: u32_at(b, 44),
            gid: u32_at(b, 48),
            size: u64_at(b, 16),
            flags: u64_at(b, 64),
            created: u64_at(b, 148),
            modified: u64_at(b, 136),
        })
    }
    fn directory(
        &self,
        dir: Inode,
        mut visit: impl FnMut(DirIndex<'_>) -> Result<(), FsError>,
    ) -> Result<(), FsError> {
        if dir.kind != FileType::Directory {
            return Err(FsError::NotADirectory);
        }
        let mut count = 0;
        self.vol.scan(
            dir.tree,
            Key(dir.oid, DIR_INDEX, 0),
            Key(dir.oid, DIR_INDEX, u64::MAX),
            |index, b| {
                count += 1;
                if count > MAX_ENTRIES {
                    return Err(FsError::ResourceLimit);
                }
                if b.len() < 30 {
                    return Err(CORRUPT);
                }
                let n = u16_at(b, 27) as usize;
                let key = Key::parse(b);
                if n == 0 || n > 255 || b.len() != 30 + n || u16_at(b, 25) != 0 {
                    return Err(CORRUPT);
                }
                let name = core::str::from_utf8(&b[30..]).map_err(|_| FsError::NotSupported)?;
                if name == "." || name == ".." || name.contains(['/', '\0']) {
                    return Err(CORRUPT);
                }
                visit(DirIndex { name, target: key, sequence: index.2, kind: b[29] })
            },
        )
    }
    fn resolve(&self, path: &str) -> Result<Inode, FsError> {
        let mut cur = self.inode(self.files, self.root)?;
        for part in path.split('/').filter(|p| !p.is_empty() && *p != ".") {
            if part == ".." {
                return Err(FsError::InvalidPath);
            }
            let mut found = None;
            self.directory(cur, |entry| {
                if entry.name != part {
                    return Ok(());
                }
                if found.replace((entry.target, entry.sequence, entry.kind)).is_some() {
                    return Err(CORRUPT);
                }
                Ok(())
            })?;
            let (target, sequence, kind) = found.ok_or(FsError::NotFound)?;
            cur = self.dir_target(cur, DirIndex { name: part, target, sequence, kind })?;
        }
        Ok(cur)
    }
    fn dir_target(&self, parent: Inode, entry: DirIndex<'_>) -> Result<Inode, FsError> {
        let DirIndex { name, target, sequence, kind } = entry;
        if target.1 == ROOT {
            // A directory entry pointing at ROOT_ITEM denotes a subvolume,
            // not an inode in the current filesystem tree. Linux follows it
            // only after validating the matching ROOT_REF (including name
            // and containing directory inode).
            if kind != DIR_TYPE
                || !(FIRST_FREE_OBJECTID..=LAST_FREE_OBJECTID).contains(&target.0)
                || target.0 == parent.tree.owner
            {
                return Err(CORRUPT);
            }
            // Snapshot roots can have nonzero offsets and shared blocks
            // stamped with another tree's owner. Keep strict block ownership.
            if target.2 != 0 {
                return Err(FsError::NotSupported);
            }
            let owner = parent.tree.owner;
            for key in [Key(owner, ROOT_REF, target.0), Key(target.0, ROOT_BACKREF, owner)] {
                let (block, i) = self.vol.exact(self.roots, key).map_err(missing_is_corrupt)?;
                let item = block.item(i);
                if item.len() != 18 + name.len()
                    || u64_at(item, 0) != parent.oid
                    || u64_at(item, 8) != sequence
                    || u16_at(item, 16) as usize != name.len()
                    || &item[18..] != name.as_bytes()
                {
                    return Err(CORRUPT);
                }
            }
            let (tree, root) = self.vol.read_root(self.roots, target.0)?;
            if root != FIRST_FREE_OBJECTID {
                return Err(CORRUPT);
            }
            let inode = self.inode(tree, root).map_err(missing_is_corrupt)?;
            if inode.kind != FileType::Directory {
                return Err(CORRUPT);
            }
            return Ok(inode);
        }
        if target.1 != INODE || target.2 != 0 {
            return Err(CORRUPT);
        }
        self.inode(parent.tree, target.0).map_err(missing_is_corrupt)
    }
}

fn missing_is_corrupt(error: FsError) -> FsError {
    if error == FsError::NotFound {
        CORRUPT
    } else {
        error
    }
}
fn add_chunk(chunks: &mut Vec<Chunk>, new: Chunk) -> Result<(), FsError> {
    if chunks
        .last()
        .is_some_and(|last| last.logical + last.len > new.logical)
    {
        return Err(CORRUPT);
    }
    push(chunks, new, MAX_CHUNKS)
}

#[derive(Clone, Copy)]
struct Inode {
    tree: Tree,
    oid: u64,
    kind: FileType,
    permissions: Permissions,
    uid: u32,
    gid: u32,
    size: u64,
    flags: u64,
    created: u64,
    modified: u64,
}
struct DirIndex<'a> {
    name: &'a str,
    target: Key,
    sequence: u64,
    kind: u8,
}
enum Payload {
    Inline(Vec<u8>),
    Disk(u64),
    Hole,
}
struct Extent {
    start: u64,
    end: u64,
    data: Payload,
}
struct BtrfsFile {
    vol: Arc<Volume>,
    csums: Tree,
    extents: Vec<Extent>,
    size: u64,
    pos: u64,
}
impl BtrfsFile {
    fn get_extent(size: u64, start: u64, b: &[u8]) -> Result<Extent, FsError> {
        if b.len() < 21 {
            return Err(CORRUPT);
        }
        // Preallocation can extend beyond EOF; it is not a regular hole.
        if b[20] == 2 || b[16..20] != [0; 4] {
            return Err(FsError::NotSupported);
        }
        if start >= size {
            return Err(CORRUPT);
        }
        let ram = u64_at(b, 8);
        let (len, data) = match b[20] {
            0 => {
                if start != 0 || ram != size || (b.len() - 21) as u64 != size {
                    return Err(CORRUPT);
                }
                let mut data = zeros(b.len() - 21)?;
                data.copy_from_slice(&b[21..]);
                (ram, Payload::Inline(data))
            }
            1 => {
                if b.len() != 53 || !aligned(start) {
                    return Err(CORRUPT);
                }
                let logical = u64_at(b, 21);
                let disk_len = u64_at(b, 29);
                let offset = u64_at(b, 37);
                let len = u64_at(b, 45);
                if len == 0
                    || !aligned(len)
                    || !aligned(logical)
                    || !aligned(offset)
                    || !aligned(disk_len)
                {
                    return Err(CORRUPT);
                }
                let data = if logical == 0 {
                    if disk_len != 0 || offset != 0 {
                        return Err(CORRUPT);
                    }
                    Payload::Hole
                } else {
                    if disk_len != ram
                        || logical.checked_add(disk_len).is_none()
                        || offset.checked_add(len).is_none_or(|end| end > disk_len)
                    {
                        return Err(CORRUPT);
                    }
                    Payload::Disk(logical + offset)
                };
                (len, data)
            }
            _ => return Err(FsError::NotSupported),
        };
        let end = start.checked_add(len).ok_or(CORRUPT)?;
        Ok(Extent { start, end, data })
    }

    fn expected_crc(
        &self,
        logical: u64,
        cache: &mut Option<(Block, usize)>,
    ) -> Result<u32, FsError> {
        let find = |block: &Block, i| -> Result<Option<u32>, FsError> {
            let Key(object, kind, start) = block.key(i);
            if object != CSUM_OBJECT || kind != CSUM || start > logical {
                return Ok(None);
            }
            let item = block.item(i);
            let index = (logical - start) / SECTOR as u64;
            Ok((logical < csum_end(start, item)?).then(|| u32_at(item, index as usize * 4)))
        };
        if let Some((block, i)) = cache {
            if let Some(crc) = find(block, *i)? {
                return Ok(crc);
            }
        }
        let (block, i) = self
            .vol
            .floor(self.csums, Key(CSUM_OBJECT, CSUM, logical))?
            .ok_or(CORRUPT)?;
        let crc = find(&block, i)?.ok_or(CORRUPT)?;
        *cache = Some((block, i));
        Ok(crc)
    }
}
impl File for BtrfsFile {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, FsError> {
        let count = buf.len().min(self.size.saturating_sub(self.pos) as usize);
        let mut done = 0;
        let mut cache = None;
        let mut sector = None;
        while done < count {
            cancelled()?;
            let pos = self.pos + done as u64;
            let idx = self.extents.partition_point(|e| e.end <= pos);
            let max = count - done;
            let n = match self.extents.get(idx) {
                Some(e) if e.start <= pos => {
                    let len = max.min((e.end - pos) as usize);
                    let off = pos - e.start;
                    match &e.data {
                        Payload::Inline(bytes) => buf[done..done + len]
                            .copy_from_slice(&bytes[off as usize..off as usize + len]),
                        Payload::Hole => buf[done..done + len].fill(0),
                        Payload::Disk(logical) => {
                            let at = *logical + off;
                            let head = at as usize % SECTOR;
                            let n = len.min(SECTOR - head);
                            let base = at - head as u64;
                            let crc = self.expected_crc(base, &mut cache)?;
                            if sector.is_none() {
                                sector = Some(zeros(SECTOR)?);
                            }
                            let sector = sector.as_mut().unwrap();
                            self.vol.read_logical(base, sector, 1)?;
                            if crc32c(sector) != crc {
                                return Err(CORRUPT);
                            }
                            buf[done..done + n].copy_from_slice(&sector[head..head + n]);
                            done += n;
                            continue;
                        }
                    }
                    len
                }
                next => {
                    let len = next.map_or(max, |e| max.min((e.start - pos) as usize));
                    buf[done..done + len].fill(0);
                    len
                }
            };
            done += n;
        }
        self.pos += done as u64;
        Ok(done)
    }
    fn write(&mut self, _: &[u8]) -> Result<usize, FsError> {
        Err(FsError::ReadOnly)
    }
    fn seek(&mut self, seek: SeekFrom) -> Result<u64, FsError> {
        self.pos = match seek {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
            SeekFrom::End(delta) => self.size.checked_add_signed(delta),
        }
        .ok_or(FsError::InvalidPath)?;
        Ok(self.pos)
    }
    fn position(&self) -> u64 {
        self.pos
    }
    fn size(&self) -> usize {
        self.size as usize
    }
}
impl FileSystem for BtrfsFs {
    fn name(&self) -> &str {
        "btrfs"
    }
    fn mount(&mut self) -> Result<(), FsError> {
        Ok(())
    } // new validates all roots before publication
    fn unmount(&mut self) -> Result<(), FsError> {
        Ok(())
    }
    fn volume_id(&self) -> Option<(usize, u64)> {
        self.identity
    }
    fn is_unavailable_usb(&self) -> bool {
        self.vol
            .disk
            .with(|disk| Ok(disk.is_unavailable_usb()))
            .unwrap_or(false)
    }
    fn open(&self, path: &str) -> Result<Box<dyn File>, FsError> {
        let inode = self.resolve(path)?;
        match inode.kind {
            FileType::Directory => return Err(FsError::IsADirectory),
            FileType::File => (),
            _ => return Err(FsError::NotSupported),
        }
        if inode.flags & 1 != 0 {
            return Err(FsError::NotSupported);
        } // NODATASUM
        let mut extents: Vec<Extent> = Vec::new();
        let mut end = 0;
        self.vol.scan(
            inode.tree,
            Key(inode.oid, FILE_EXTENT, 0),
            Key(inode.oid, FILE_EXTENT, u64::MAX),
            |key, b| {
                let e = BtrfsFile::get_extent(inode.size, key.2, b)?;
                if end > e.start || (!self.no_holes && end != e.start) {
                    return Err(CORRUPT);
                }
                end = e.end;
                push(&mut extents, e, MAX_EXTENTS)
            },
        )?;
        if !self.no_holes && end < inode.size {
            return Err(CORRUPT);
        }
        Ok(Box::new(BtrfsFile {
            vol: self.vol.clone(),
            csums: self.csums,
            extents,
            size: inode.size,
            pos: 0,
        }))
    }
    fn readdir(&mut self, path: &str) -> Result<Vec<DirEntry>, FsError> {
        let dir = self.resolve(path)?;
        let mut entries = Vec::new();
        self.directory(dir, |entry| {
            let name = entry.name;
            let i = self.dir_target(dir, entry)?;
            let mut entry_name = String::new();
            entry_name
                .try_reserve_exact(name.len())
                .map_err(|_| FsError::ResourceLimit)?;
            entry_name.push_str(name);
            push(
                &mut entries,
                DirEntry {
                    name: entry_name,
                    file_type: i.kind,
                    size: i.size as usize,
                    permissions: i.permissions,
                    uid: i.uid,
                    gid: i.gid,
                },
                MAX_ENTRIES,
            )
        })?;
        Ok(entries)
    }
    fn exists(&self, path: &str) -> bool {
        self.resolve(path).is_ok()
    }
    fn stat(&self, path: &str) -> Result<FileMetadata, FsError> {
        let i = self.resolve(path)?;
        Ok(FileMetadata {
            name: String::from(path.rsplit('/').find(|s| !s.is_empty()).unwrap_or("/")),
            file_type: i.kind,
            size: i.size as usize,
            permissions: i.permissions,
            uid: i.uid,
            gid: i.gid,
            created: i.created,
            modified: i.modified,
        })
    }
    fn create(&mut self, _: &str) -> Result<Box<dyn File>, FsError> {
        Err(FsError::ReadOnly)
    }
    fn remove(&mut self, _: &str) -> Result<(), FsError> {
        Err(FsError::ReadOnly)
    }
    fn mkdir(&mut self, _: &str) -> Result<(), FsError> {
        Err(FsError::ReadOnly)
    }
    fn rmdir(&mut self, _: &str) -> Result<(), FsError> {
        Err(FsError::ReadOnly)
    }
}
