use std::collections::HashMap;
use std::fs::File;
use std::hash::{BuildHasherDefault, Hasher};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::Mutex;
use std::thread;
use std::time::Instant;

use crate::win32_ntfs::{
    FileId128, NTFS_ROOT_INDEX, REFS_ROOT_DIRECTORY_ID, VolumeKind, frn_index,
};

/// Sentinel `parent_idx` values when `parent_frn` is root or unresolved.
pub const PARENT_ROOT: u32 = u32::MAX;
pub const PARENT_UNRESOLVED: u32 = u32::MAX - 1;

const FLAG_IS_DIR: u16 = 1 << 0;
const FLAG_ALIVE: u16 = 1 << 1;
const FLAG_ASCII: u16 = 1 << 2;

const LEN_MASK: u16 = 0x0FFF;
const FLAGS_SHIFT: u16 = 12;

/// 1 MB chunks for `PagedNameArena` -> zero realloc doubling, < 1 MB tail slack.
const NAME_CHUNK_SHIFT: usize = 20;
const NAME_CHUNK_SIZE: usize = 1 << NAME_CHUNK_SHIFT; // 1 MB
const NAME_CHUNK_MASK: usize = NAME_CHUNK_SIZE - 1;

/// 65,536-entry chunks (1 MB each) for `PagedEntries` -> zero realloc doubling.
const ENTRY_CHUNK_SHIFT: usize = 16;
const ENTRY_CHUNK_SIZE: usize = 1 << ENTRY_CHUNK_SHIFT;
const ENTRY_CHUNK_MASK: usize = ENTRY_CHUNK_SIZE - 1;

/// Fast non-cryptographic hasher for u64 FRN keys (used for sparse fallback > 64M MFT index).
#[derive(Default)]
pub struct FxHasher {
    hash: u64,
}

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.hash = self.hash.rotate_left(5) ^ (b as u64);
            self.hash = self.hash.wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        let mut x = i.wrapping_add(0x9e37_79b9_7f4a_7c15);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        self.hash = x ^ (x >> 31);
    }
}

pub type FastU64Map<V> = HashMap<u64, V, BuildHasherDefault<FxHasher>>;

/// Maps 128-bit ReFS file IDs to compact internal `u64` keys.
///
/// NTFS uses its raw 64-bit FRN directly (identity mapping), so the table stays
/// empty and costs nothing. ReFS IDs are 128-bit, so they are interned to a
/// dense `u64` space that the 16-byte `Entry` and `PagedFrnMap` already
/// understand. Internal keys start at 1 so `0` can mean "unresolved".
#[derive(Debug, Default)]
pub struct FileIdInterner {
    kind: VolumeKind,
    to_internal: HashMap<FileId128, u64>,
    to_raw: Vec<FileId128>,
}

impl FileIdInterner {
    pub fn new(kind: VolumeKind) -> Self {
        let mut this = Self {
            kind,
            ..Default::default()
        };
        if kind == VolumeKind::Refs {
            // Reserve the root directory up front so its children resolve.
            this.intern(FileId128 {
                low: 0,
                high: REFS_ROOT_DIRECTORY_ID,
            });
        }
        this
    }

    /// Rebuilds the table from a snapshot's raw-ID array.
    pub fn from_raw_ids(raw_ids: Vec<FileId128>) -> Self {
        let kind = if raw_ids.is_empty() {
            VolumeKind::Ntfs
        } else {
            VolumeKind::Refs
        };
        let mut to_internal = HashMap::with_capacity(raw_ids.len());
        for (idx, id) in raw_ids.iter().enumerate() {
            to_internal.insert(*id, idx as u64 + 1);
        }
        Self {
            kind,
            to_internal,
            to_raw: raw_ids,
        }
    }

    pub fn kind(&self) -> VolumeKind {
        self.kind
    }

    pub fn len(&self) -> usize {
        self.to_raw.len()
    }

    pub fn is_empty(&self) -> bool {
        self.to_raw.is_empty()
    }

    pub fn raw_ids(&self) -> &[FileId128] {
        &self.to_raw
    }

    #[inline]
    pub fn intern(&mut self, id: FileId128) -> u64 {
        if self.kind == VolumeKind::Ntfs {
            return id.low;
        }
        if let Some(&internal) = self.to_internal.get(&id) {
            return internal;
        }
        let internal = self.to_raw.len() as u64 + 1;
        self.to_raw.push(id);
        self.to_internal.insert(id, internal);
        internal
    }

    #[inline]
    pub fn get(&self, id: FileId128) -> Option<u64> {
        if self.kind == VolumeKind::Ntfs {
            Some(id.low)
        } else {
            self.to_internal.get(&id).copied()
        }
    }

    #[inline]
    pub fn resolve(&self, internal: u64) -> FileId128 {
        if self.kind == VolumeKind::Ntfs {
            return FileId128::from_u64(internal);
        }
        if internal == 0 {
            return FileId128::default();
        }
        self.to_raw
            .get(internal as usize - 1)
            .copied()
            .unwrap_or_default()
    }
}

/// Paged flat map from 48-bit NTFS MFT record index -> `u32` slot.
/// Uses 4 bytes/entry for contiguous MFT indices < 64M, with a sparse HashMap fallback.
const PAGE_SHIFT: usize = 12;
const PAGE_SIZE: usize = 1 << PAGE_SHIFT; // 4096 entries = 16 KB per page
const PAGE_MASK: usize = PAGE_SIZE - 1;
const PAGED_LIMIT: u64 = 64 * 1024 * 1024;

pub struct PagedFrnMap {
    pages: Vec<Option<Box<[u32; PAGE_SIZE]>>>,
    sparse: FastU64Map<u32>,
    len: usize,
}

impl PagedFrnMap {
    pub fn with_capacity(cap_entries: usize) -> Self {
        let approx_pages = (cap_entries / PAGE_SIZE).min(16_384);
        Self {
            pages: Vec::with_capacity(approx_pages),
            sparse: FastU64Map::default(),
            len: 0,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn clear(&mut self) {
        self.pages.clear();
        self.sparse.clear();
        self.len = 0;
    }

    pub fn shrink_to_fit(&mut self) {
        while matches!(self.pages.last(), Some(None)) {
            self.pages.pop();
        }
        self.pages.shrink_to_fit();
        self.sparse.shrink_to_fit();
    }

    pub fn approx_bytes(&self) -> usize {
        let dir_bytes =
            self.pages.capacity() * std::mem::size_of::<Option<Box<[u32; PAGE_SIZE]>>>();
        let page_bytes = self.pages.iter().filter(|p| p.is_some()).count()
            * (PAGE_SIZE * std::mem::size_of::<u32>());
        let sparse_bytes = self.sparse.capacity() * 16;
        dir_bytes + page_bytes + sparse_bytes
    }

    #[inline]
    pub fn insert(&mut self, frn: u64, slot: u32) {
        let idx = frn_index(frn);
        if idx < PAGED_LIMIT {
            let page_idx = (idx as usize) >> PAGE_SHIFT;
            let off = (idx as usize) & PAGE_MASK;
            if page_idx >= self.pages.len() {
                self.pages.resize_with(page_idx + 1, || None);
            }
            let page =
                self.pages[page_idx].get_or_insert_with(|| Box::new([u32::MAX; PAGE_SIZE]));
            if page[off] == u32::MAX {
                self.len += 1;
            }
            page[off] = slot;
        } else if self.sparse.insert(frn, slot).is_none() {
            self.len += 1;
        }
    }

    #[inline]
    pub fn get(&self, frn: u64, entries: &PagedEntries) -> Option<u32> {
        let idx = frn_index(frn);
        if idx < PAGED_LIMIT {
            let page_idx = (idx as usize) >> PAGE_SHIFT;
            let off = (idx as usize) & PAGE_MASK;
            let slot = *self.pages.get(page_idx)?.as_ref()?.get(off)?;
            if slot == u32::MAX {
                return None;
            }
            let e = entries.get(slot)?;
            if e.is_alive() && e.mft_seq == (frn >> 48) as u16 {
                Some(slot)
            } else {
                None
            }
        } else {
            self.sparse.get(&frn).copied()
        }
    }

    #[inline]
    pub fn remove(&mut self, frn: u64, entries: &PagedEntries) -> Option<u32> {
        let idx = frn_index(frn);
        if idx < PAGED_LIMIT {
            let page_idx = (idx as usize) >> PAGE_SHIFT;
            let off = (idx as usize) & PAGE_MASK;
            let page = self.pages.get_mut(page_idx)?.as_mut()?;
            let slot = page[off];
            if slot == u32::MAX {
                return None;
            }
            if let Some(e) = entries.get(slot) {
                if e.mft_seq == (frn >> 48) as u16 {
                    page[off] = u32::MAX;
                    self.len = self.len.saturating_sub(1);
                    return Some(slot);
                }
            }
            None
        } else {
            let removed = self.sparse.remove(&frn);
            if removed.is_some() {
                self.len = self.len.saturating_sub(1);
            }
            removed
        }
    }

    #[inline]
    pub fn contains_key(&self, frn: u64, entries: &PagedEntries) -> bool {
        self.get(frn, entries).is_some()
    }
}

/// Chunked 1 MB name arena: appends sequentially without ever reallocating/copying old bytes.
pub struct PagedNameArena {
    chunks: Vec<Vec<u8>>,
    total_bytes: usize,
}

impl Default for PagedNameArena {
    fn default() -> Self {
        Self::new()
    }
}

impl PagedNameArena {
    pub fn new() -> Self {
        Self {
            chunks: Vec::new(),
            total_bytes: 0,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.total_bytes
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.total_bytes == 0
    }

    #[inline]
    pub fn append(&mut self, bytes: &[u8]) -> Option<u32> {
        if bytes.len() > LEN_MASK as usize {
            return None;
        }
        let need_new = match self.chunks.last() {
            None => true,
            Some(c) => c.len() + bytes.len() > NAME_CHUNK_SIZE,
        };
        if need_new {
            if self.chunks.len() >= (u32::MAX as usize >> NAME_CHUNK_SHIFT) {
                return None;
            }
            self.chunks.push(Vec::with_capacity(NAME_CHUNK_SIZE));
        }

        let chunk_idx = self.chunks.len() - 1;
        let chunk = &mut self.chunks[chunk_idx];
        let in_off = chunk.len();
        chunk.extend_from_slice(bytes);
        self.total_bytes += bytes.len();

        Some(((chunk_idx as u32) << NAME_CHUNK_SHIFT) | (in_off as u32))
    }

    #[inline]
    pub fn get(&self, packed_off: u32, len: usize) -> &[u8] {
        let chunk_idx = (packed_off as usize) >> NAME_CHUNK_SHIFT;
        let in_off = (packed_off as usize) & NAME_CHUNK_MASK;
        &self.chunks[chunk_idx][in_off..in_off + len]
    }

    pub fn approx_bytes(&self) -> usize {
        let vec_meta = self.chunks.capacity() * std::mem::size_of::<Vec<u8>>();
        let chunk_caps: usize = self.chunks.iter().map(|c| c.capacity()).sum();
        vec_meta + chunk_caps
    }

    pub fn shrink_tail(&mut self) {
        if let Some(last) = self.chunks.last_mut() {
            last.shrink_to_fit();
        }
        self.chunks.shrink_to_fit();
    }

    #[inline]
    fn free_chunk(&mut self, chunk_idx: usize) {
        if chunk_idx < self.chunks.len() {
            self.chunks[chunk_idx] = Vec::new();
        }
    }
}

/// Chunked 1 MB storage for 16-byte `Entry` records (65,536 entries per chunk).
/// Eliminates realloc/shrink double-buffering peaks during MFT scan and allows in-place compaction.
pub struct PagedEntries {
    chunks: Vec<Vec<Entry>>,
    len: usize,
}

impl PagedEntries {
    pub fn new() -> Self {
        Self {
            chunks: Vec::new(),
            len: 0,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn push(&mut self, entry: Entry) -> u32 {
        let slot = self.len as u32;
        if self.chunks.last().map_or(true, |c| c.len() == ENTRY_CHUNK_SIZE) {
            self.chunks.push(Vec::with_capacity(ENTRY_CHUNK_SIZE));
        }
        self.chunks.last_mut().unwrap().push(entry);
        self.len += 1;
        slot
    }

    #[inline]
    pub fn get(&self, slot: u32) -> Option<&Entry> {
        let idx = slot as usize;
        let c = idx >> ENTRY_CHUNK_SHIFT;
        let o = idx & ENTRY_CHUNK_MASK;
        self.chunks.get(c)?.get(o)
    }

    #[inline]
    pub fn get_mut(&mut self, slot: u32) -> Option<&mut Entry> {
        let idx = slot as usize;
        let c = idx >> ENTRY_CHUNK_SHIFT;
        let o = idx & ENTRY_CHUNK_MASK;
        self.chunks.get_mut(c)?.get_mut(o)
    }

    #[inline]
    pub fn get_unchecked(&self, idx: usize) -> &Entry {
        &self.chunks[idx >> ENTRY_CHUNK_SHIFT][idx & ENTRY_CHUNK_MASK]
    }

    #[inline]
    pub fn set(&mut self, idx: usize, entry: Entry) {
        self.chunks[idx >> ENTRY_CHUNK_SHIFT][idx & ENTRY_CHUNK_MASK] = entry;
    }

    /// Calls `f(base_slot_idx, slice)` for each contiguous chunk slice overlapping `[start, end)`.
    #[inline]
    pub fn for_each_slice_in_range<F>(&self, start: usize, end: usize, mut f: F)
    where
        F: FnMut(usize, &[Entry]),
    {
        if start >= end {
            return;
        }
        let mut pos = start;
        while pos < end {
            let chunk_idx = pos >> ENTRY_CHUNK_SHIFT;
            let in_off = pos & ENTRY_CHUNK_MASK;
            let chunk = &self.chunks[chunk_idx];
            let take = (end - pos).min(chunk.len() - in_off);
            f(pos, &chunk[in_off..in_off + take]);
            pos += take;
        }
    }

    pub fn truncate(&mut self, new_len: usize) {
        if new_len >= self.len {
            return;
        }
        let keep_chunks = (new_len + ENTRY_CHUNK_SIZE - 1) / ENTRY_CHUNK_SIZE;
        self.chunks.truncate(keep_chunks);
        if let Some(last) = self.chunks.last_mut() {
            let rem = new_len & ENTRY_CHUNK_MASK;
            if rem > 0 {
                last.truncate(rem);
            }
        }
        self.len = new_len;
    }

    pub fn shrink_tail(&mut self) {
        if let Some(last) = self.chunks.last_mut() {
            last.shrink_to_fit();
        }
        self.chunks.shrink_to_fit();
    }

    pub fn approx_bytes(&self) -> usize {
        let meta = self.chunks.capacity() * std::mem::size_of::<Vec<Entry>>();
        let data: usize = self
            .chunks
            .iter()
            .map(|c| c.capacity() * std::mem::size_of::<Entry>())
            .sum();
        meta + data
    }
}

/// Chunked temporary `u64` buffer for `parent_frns` during MFT scan (1 MB chunks = 131,072 u64s).
const PFRN_CHUNK_SHIFT: usize = 17;
const PFRN_CHUNK_SIZE: usize = 1 << PFRN_CHUNK_SHIFT;
const PFRN_CHUNK_MASK: usize = PFRN_CHUNK_SIZE - 1;

pub struct PagedParentFrns {
    chunks: Vec<Vec<u64>>,
    len: usize,
}

impl Default for PagedParentFrns {
    fn default() -> Self {
        Self::new()
    }
}

impl PagedParentFrns {
    pub fn new() -> Self {
        Self {
            chunks: Vec::new(),
            len: 0,
        }
    }

    #[inline]
    pub fn push(&mut self, val: u64) {
        if self.chunks.last().map_or(true, |c| c.len() == PFRN_CHUNK_SIZE) {
            self.chunks.push(Vec::with_capacity(PFRN_CHUNK_SIZE));
        }
        self.chunks.last_mut().unwrap().push(val);
        self.len += 1;
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn get(&self, idx: usize) -> u64 {
        self.chunks[idx >> PFRN_CHUNK_SHIFT][idx & PFRN_CHUNK_MASK]
    }
}

/// Compact 16-byte metadata record for a single file or directory.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Entry {
    pub parent_idx: u32,
    pub name_off: u32,
    pub mft_idx: u32,
    pub mft_seq: u16,
    pub len_flags: u16,
}

const _: () = assert!(std::mem::size_of::<Entry>() == 16);

impl Entry {
    #[inline]
    pub fn new(frn: u64, parent_idx: u32, name_off: u32, name_len: u16, flags: u16) -> Self {
        debug_assert!(name_len <= LEN_MASK);
        Self {
            parent_idx,
            name_off,
            mft_idx: frn_index(frn) as u32,
            mft_seq: (frn >> 48) as u16,
            len_flags: (name_len & LEN_MASK) | ((flags & 0x0F) << FLAGS_SHIFT),
        }
    }

    #[inline]
    pub fn frn(&self) -> u64 {
        ((self.mft_seq as u64) << 48) | (self.mft_idx as u64)
    }

    #[inline]
    pub fn set_frn(&mut self, frn: u64) {
        self.mft_idx = frn_index(frn) as u32;
        self.mft_seq = (frn >> 48) as u16;
    }

    #[inline]
    pub fn name_len(&self) -> usize {
        (self.len_flags & LEN_MASK) as usize
    }

    #[inline]
    pub fn flags(&self) -> u16 {
        self.len_flags >> FLAGS_SHIFT
    }

    #[inline]
    pub fn set_alive(&mut self, alive: bool) {
        if alive {
            self.len_flags |= FLAG_ALIVE << FLAGS_SHIFT;
        } else {
            self.len_flags &= !(FLAG_ALIVE << FLAGS_SHIFT);
        }
    }

    #[inline]
    pub fn is_dir(&self) -> bool {
        (self.flags() & FLAG_IS_DIR) != 0
    }

    #[inline]
    pub fn is_alive(&self) -> bool {
        (self.flags() & FLAG_ALIVE) != 0
    }

    #[inline]
    pub fn is_ascii(&self) -> bool {
        (self.flags() & FLAG_ASCII) != 0
    }
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub slot: u32,
    pub frn: u64,
    pub is_dir: bool,
    pub full_path: String,
}

#[derive(Debug, Clone)]
pub struct SearchResult {
    pub total_matches: usize,
    pub hits: Vec<SearchHit>,
    pub elapsed_us: u128,
}

#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub raw: String,
    pub case_sensitive: bool,
    pub match_path: bool,
    pub limit: usize,
}

impl SearchQuery {
    pub fn new(raw: impl Into<String>) -> Self {
        let raw = raw.into();
        let match_path = raw.contains('\\') || raw.contains('/');
        Self {
            raw,
            case_sensitive: false,
            match_path,
            limit: 50,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct MemoryStats {
    pub total_slots: usize,
    pub alive_entries: usize,
    pub dead_entries: usize,
    pub dead_name_bytes: usize,
    pub entries_bytes: usize,
    pub name_arena_bytes: usize,
    pub frn_map_bytes: usize,
}

impl MemoryStats {
    pub fn total_bytes(&self) -> usize {
        self.entries_bytes + self.name_arena_bytes + self.frn_map_bytes
    }
}

/// Peak-memory-optimized NTFS volume index:
/// - 1 MB chunked `PagedEntries` & `PagedNameArena` (zero realloc doubling spikes)
/// - In-place entry compaction + chunk-streaming name compaction (frees 1 MB old chunks incrementally)
/// - 16-byte `Entry`, `PagedFrnMap`, ASCII in-place matching, two-stage path search
pub struct VolumeIndex {
    pub drive_letter: char,
    pub journal_id: u64,
    pub last_usn: i64,
    pub entries: PagedEntries,
    pub name_arena: PagedNameArena,
    pub frn_map: PagedFrnMap,
    /// 128-bit -> internal `u64` mapping (empty identity table for NTFS).
    pub ids: FileIdInterner,
    /// Internal key of the volume root directory.
    pub root_internal: u64,
    pub dead_count: usize,
    pub dead_name_bytes: usize,
    /// O2: Reusable dir_flags buffer for path search (avoids per-query calloc).
    dir_flags_buf: Mutex<Vec<u8>>,
    /// O5: Reusable old-to-new slot remap buffer for compact() (avoids per-compact 8 MB alloc).
    compact_buf: Vec<u32>,
}

impl VolumeIndex {
    pub fn with_capacity(drive_letter: char, cap_entries: usize) -> Self {
        Self {
            drive_letter: drive_letter.to_ascii_uppercase(),
            journal_id: 0,
            last_usn: 0,
            entries: PagedEntries::new(),
            name_arena: PagedNameArena::new(),
            frn_map: PagedFrnMap::with_capacity(cap_entries),
            ids: FileIdInterner::new(VolumeKind::Ntfs),
            root_internal: NTFS_ROOT_INDEX,
            dead_count: 0,
            dead_name_bytes: 0,
            dir_flags_buf: Mutex::new(Vec::new()),
            compact_buf: Vec::new(),
        }
    }

    /// Selects the 128-bit ID scheme before any entries are inserted.
    ///
    /// ReFS reserves its root directory OID so parent resolution works.
    pub fn set_volume_kind(&mut self, kind: VolumeKind) {
        debug_assert!(
            self.entries.is_empty(),
            "volume kind must be selected before indexing"
        );
        self.ids = FileIdInterner::new(kind);
        self.root_internal = if kind == VolumeKind::Refs {
            self.ids
                .get(FileId128 {
                    low: 0,
                    high: REFS_ROOT_DIRECTORY_ID,
                })
                .unwrap_or(0)
        } else {
            NTFS_ROOT_INDEX
        };
    }

    #[inline]
    pub fn intern_file_id(&mut self, id: FileId128) -> u64 {
        self.ids.intern(id)
    }

    #[inline]
    pub fn intern_parent_id(&mut self, id: FileId128) -> u64 {
        self.ids.intern(id)
    }

    #[inline]
    pub fn file_id_of(&self, internal: u64) -> FileId128 {
        self.ids.resolve(internal)
    }

    /// True when `internal` denotes the volume root.
    ///
    /// NTFS still needs the 48-bit mask because the root FRN carries a
    /// sequence number; ReFS uses the exact internal key reserved for OID 0x600.
    #[inline]
    fn is_root_key(&self, internal: u64) -> bool {
        if self.ids.kind() == VolumeKind::Ntfs {
            frn_index(internal) == NTFS_ROOT_INDEX
        } else {
            internal == self.root_internal
        }
    }

    #[inline]
    pub fn alive_count(&self) -> usize {
        self.entries.len().saturating_sub(self.dead_count)
    }

    pub fn memory_stats(&self) -> MemoryStats {
        MemoryStats {
            total_slots: self.entries.len(),
            alive_entries: self.alive_count(),
            dead_entries: self.dead_count,
            dead_name_bytes: self.dead_name_bytes,
            entries_bytes: self.entries.approx_bytes(),
            name_arena_bytes: self.name_arena.approx_bytes(),
            frn_map_bytes: self.frn_map.approx_bytes(),
        }
    }

    pub fn shrink_to_fit(&mut self) {
        self.entries.shrink_tail();
        self.name_arena.shrink_tail();
        self.frn_map.shrink_to_fit();
    }

    /// Drops the FRN lookup map for pure offline/read-only search workloads.
    pub fn release_frn_map(&mut self) {
        self.frn_map = PagedFrnMap::with_capacity(0);
    }

    #[inline]
    fn append_name(&mut self, name: &str) -> Option<(u32, u16, bool)> {
        let name_off = self.name_arena.append(name.as_bytes())?;
        Some((name_off, name.len() as u16, name.is_ascii()))
    }

    /// Fast bulk append used during MFT scan.
    #[inline]
    pub fn push_mft_entry_with_parent_buf(
        &mut self,
        frn: u64,
        parent_frn: u64,
        name: &str,
        is_dir: bool,
        parent_frns: &mut PagedParentFrns,
    ) {
        let Some((name_off, name_len, is_ascii)) = self.append_name(name) else {
            return;
        };

        let flags = FLAG_ALIVE
            | if is_dir { FLAG_IS_DIR } else { 0 }
            | if is_ascii { FLAG_ASCII } else { 0 };

        let slot = self.entries.push(Entry::new(
            frn,
            PARENT_UNRESOLVED,
            name_off,
            name_len,
            flags,
        ));
        parent_frns.push(parent_frn);
        self.frn_map.insert(frn, slot);
    }

    /// Resolves `parent_idx` for every alive entry using `parent_frns` and `frn_map`.
    /// Frees `parent_frns` chunks incrementally as each chunk is consumed.
    pub fn resolve_parents(&mut self, mut parent_frns: PagedParentFrns) {
        debug_assert_eq!(self.entries.len(), parent_frns.len());
        let total = self.entries.len();
        let mut idx = 0usize;
        while idx < total {
            let chunk_idx = idx >> PFRN_CHUNK_SHIFT;
            let chunk_end = ((chunk_idx + 1) << PFRN_CHUNK_SHIFT).min(total);
            while idx < chunk_end {
                let e = *self.entries.get_unchecked(idx);
                if e.is_alive() {
                    let p_frn = parent_frns.get(idx);
                    let p_idx = if self.is_root_key(p_frn) {
                        PARENT_ROOT
                    } else {
                        self.frn_map
                            .get(p_frn, &self.entries)
                            .unwrap_or(PARENT_UNRESOLVED)
                    };
                    if let Some(mut_e) = self.entries.get_mut(idx as u32) {
                        mut_e.parent_idx = p_idx;
                    }
                }
                idx += 1;
            }
            // Immediately release the consumed 1 MB parent_frns chunk.
            parent_frns.chunks[chunk_idx] = Vec::new();
        }
    }

    #[inline]
    fn resolve_single_parent(&self, parent_frn: u64) -> u32 {
        if self.is_root_key(parent_frn) {
            PARENT_ROOT
        } else {
            self.frn_map
                .get(parent_frn, &self.entries)
                .unwrap_or(PARENT_UNRESOLVED)
        }
    }

    /// Incremental insert or update used by USN Journal sync.
    pub fn upsert(&mut self, frn: u64, parent_frn: u64, name: &str, is_dir: bool) {
        let parent_idx = self.resolve_single_parent(parent_frn);

        if let Some(slot) = self.frn_map.get(frn, &self.entries) {
            let existing = *self.entries.get(slot).unwrap();
            if existing.is_alive() {
                let old_name = self.entry_name(&existing);
                if old_name == name
                    && existing.parent_idx == parent_idx
                    && existing.is_dir() == is_dir
                {
                    return;
                }
                self.dead_name_bytes += existing.name_len();
            } else {
                self.dead_count = self.dead_count.saturating_sub(1);
            }

            let Some((name_off, name_len, is_ascii)) = self.append_name(name) else {
                return;
            };
            let flags = FLAG_ALIVE
                | if is_dir { FLAG_IS_DIR } else { 0 }
                | if is_ascii { FLAG_ASCII } else { 0 };
            self.entries.set(
                slot as usize,
                Entry::new(frn, parent_idx, name_off, name_len, flags),
            );
        } else {
            let Some((name_off, name_len, is_ascii)) = self.append_name(name) else {
                return;
            };
            let flags = FLAG_ALIVE
                | if is_dir { FLAG_IS_DIR } else { 0 }
                | if is_ascii { FLAG_ASCII } else { 0 };
            let slot = self
                .entries
                .push(Entry::new(frn, parent_idx, name_off, name_len, flags));
            self.frn_map.insert(frn, slot);
        }
    }

    /// Removes an entry by FRN (used on `USN_REASON_FILE_DELETE`).
    pub fn remove_by_frn(&mut self, frn: u64) -> bool {
        if let Some(slot) = self.frn_map.remove(frn, &self.entries) {
            if let Some(entry) = self.entries.get_mut(slot) {
                if entry.is_alive() {
                    self.dead_name_bytes += entry.name_len();
                    entry.set_alive(false);
                    self.dead_count += 1;
                    return true;
                }
            }
        }
        false
    }

    /// Low-peak streaming compaction:
    /// 1. Compacts `entries` IN-PLACE (zero duplicate `entries` allocation).
    /// 2. Remaps `parent_idx` + `frn_map` and counts live references per 1 MB name chunk.
    /// 3. Streams names into `new_arena`, freeing each old 1 MB chunk the moment its refcount hits 0.
    pub fn compact(&mut self) {
        if self.dead_count == 0 && self.dead_name_bytes == 0 {
            return;
        }

        let total = self.entries.len();
        // O5: Reuse compact_buf to avoid a fresh 4*total-byte allocation each compaction.
        self.compact_buf.clear();
        self.compact_buf.resize(total, PARENT_UNRESOLVED);

        // Pass 1: In-place compaction of `entries`.
        let mut write_idx = 0usize;
        for old_idx in 0..total {
            let e = *self.entries.get_unchecked(old_idx);
            if !e.is_alive() {
                continue;
            }
            self.compact_buf[old_idx] = write_idx as u32;
            if write_idx != old_idx {
                self.entries.set(write_idx, e);
            }
            write_idx += 1;
        }
        self.entries.truncate(write_idx);

        // Pass 2: Remap `parent_idx`, renumber ReFS IDs, rebuild `frn_map`,
        // count per-chunk refs.
        let mut chunk_refs = vec![0u32; self.name_arena.chunks.len()];
        self.frn_map.clear();
        let mut new_ids = (self.ids.kind() == VolumeKind::Refs)
            .then(|| FileIdInterner::new(VolumeKind::Refs));
        for slot in 0..write_idx {
            let mut e = *self.entries.get_unchecked(slot);
            let mut changed = false;
            if e.parent_idx != PARENT_ROOT && e.parent_idx != PARENT_UNRESOLVED {
                e.parent_idx = self.compact_buf
                    .get(e.parent_idx as usize)
                    .copied()
                    .unwrap_or(PARENT_UNRESOLVED);
                changed = true;
            }
            if let Some(ids) = new_ids.as_mut() {
                let raw = self.ids.resolve(e.frn());
                e.set_frn(ids.intern(raw));
                changed = true;
            }
            if changed {
                self.entries.set(slot, e);
            }
            self.frn_map.insert(e.frn(), slot as u32);
            let c_idx = (e.name_off as usize) >> NAME_CHUNK_SHIFT;
            if c_idx < chunk_refs.len() {
                chunk_refs[c_idx] += 1;
            }
        }
        if let Some(ids) = new_ids {
            let root_raw = self.ids.resolve(self.root_internal);
            self.root_internal = ids.get(root_raw).unwrap_or(0);
            self.ids = ids;
        }
        // Don't drop compact_buf — keep it for reuse next time.

        // Pass 3: Streaming name compaction — free each old 1 MB chunk as soon as drained.
        let mut new_arena = PagedNameArena::new();
        for slot in 0..write_idx {
            let mut e = *self.entries.get_unchecked(slot);
            let old_off = e.name_off;
            let len = e.name_len();
            let old_chunk = (old_off as usize) >> NAME_CHUNK_SHIFT;

            let new_off = new_arena
                .append(self.name_arena.get(old_off, len))
                .expect("name arena capacity exceeded during compact");
            e.name_off = new_off;
            self.entries.set(slot, e);

            if old_chunk < chunk_refs.len() {
                chunk_refs[old_chunk] -= 1;
                if chunk_refs[old_chunk] == 0 {
                    self.name_arena.free_chunk(old_chunk);
                }
            }
        }

        self.name_arena = new_arena;
        self.dead_count = 0;
        self.dead_name_bytes = 0;
    }

    /// Automatically runs `compact()` when dead slots or dead arena bytes exceed 25%.
    pub fn maybe_compact(&mut self) -> bool {
        let too_many_dead_slots =
            self.dead_count > 10_000 && self.dead_count * 4 > self.entries.len();
        let too_much_dead_arena = self.dead_name_bytes > 2 * 1024 * 1024
            && self.dead_name_bytes * 4 > self.name_arena.len();
        if too_many_dead_slots || too_much_dead_arena {
            self.compact();
            true
        } else {
            false
        }
    }

    #[inline]
    pub fn entry_name_bytes(&self, entry: &Entry) -> &[u8] {
        self.name_arena.get(entry.name_off, entry.name_len())
    }

    #[inline]
    pub fn entry_name(&self, entry: &Entry) -> &str {
        // SAFETY: `name_arena` only receives valid UTF-8 strings.
        unsafe { std::str::from_utf8_unchecked(self.entry_name_bytes(entry)) }
    }

    /// Reconstructs the full Windows path (e.g. `D:\dir\file.txt`) by following `parent_idx`.
    pub fn build_full_path(&self, slot: u32) -> String {
        let mut parts: [&str; 64] = [""; 64];
        let mut depth = 0usize;
        let mut cur = slot;

        while (cur as usize) < self.entries.len() && depth < parts.len() {
            let entry = self.entries.get_unchecked(cur as usize);
            if !entry.is_alive() || self.is_root_key(entry.frn()) {
                break;
            }
            parts[depth] = self.entry_name(entry);
            depth += 1;

            if entry.parent_idx == PARENT_ROOT
                || entry.parent_idx == PARENT_UNRESOLVED
                || entry.parent_idx == cur
            {
                break;
            }
            cur = entry.parent_idx;
        }

        let mut total_len = 3;
        for part in &parts[..depth] {
            total_len += part.len() + 1;
        }
        let mut path = String::with_capacity(total_len);
        path.push(self.drive_letter);
        path.push_str(":\\");
        for i in (0..depth).rev() {
            path.push_str(parts[i]);
            if i > 0 {
                path.push('\\');
            }
        }
        path
    }

    /// Searches all alive entries in parallel across CPU cores.
    pub fn search(&self, query: &SearchQuery) -> SearchResult {
        let start = Instant::now();

        let raw_terms: Vec<&str> = query.raw.split_whitespace().collect();
        if raw_terms.is_empty() {
            let mut hits = Vec::new();
            let mut total_matches = 0usize;
            self.entries
                .for_each_slice_in_range(0, self.entries.len(), |base, slice| {
                    for (off, e) in slice.iter().enumerate() {
                        if e.is_alive() {
                            total_matches += 1;
                            if hits.len() < query.limit {
                                let slot = (base + off) as u32;
                                hits.push(SearchHit {
                                    slot,
                                    frn: e.frn(),
                                    is_dir: e.is_dir(),
                                    full_path: self.build_full_path(slot),
                                });
                            }
                        }
                    }
                });
            return SearchResult {
                total_matches,
                hits,
                elapsed_us: start.elapsed().as_micros(),
            };
        }

        let prepared: Vec<PreparedTerm> = raw_terms
            .iter()
            .map(|t| PreparedTerm::new(t, query.case_sensitive, query.match_path))
            .collect();

        let num_threads = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .min(16)
            .max(1);

        let total_entries = self.entries.len();

        let (total_matches, matched_slots) = if !query.match_path {
            self.search_filename_parallel(&prepared, query, num_threads, total_entries)
        } else {
            self.search_path_two_stage(&prepared, query, num_threads, total_entries)
        };

        let hits = matched_slots
            .into_iter()
            .map(|slot| {
                let e = self.entries.get_unchecked(slot as usize);
                SearchHit {
                    slot,
                    frn: e.frn(),
                    is_dir: e.is_dir(),
                    full_path: self.build_full_path(slot),
                }
            })
            .collect();

        SearchResult {
            total_matches,
            hits,
            elapsed_us: start.elapsed().as_micros(),
        }
    }

    fn search_filename_parallel(
        &self,
        terms: &[PreparedTerm],
        query: &SearchQuery,
        num_threads: usize,
        total_entries: usize,
    ) -> (usize, Vec<u32>) {
        if total_entries < 20_000 || num_threads == 1 {
            return self.search_filename_range(0, total_entries, terms, query);
        }

        let chunk_size = (total_entries + num_threads - 1) / num_threads;
        let chunk_results: Vec<(usize, Vec<u32>)> = thread::scope(|s| {
            let mut handles = Vec::with_capacity(num_threads);
            let mut offset = 0usize;
            while offset < total_entries {
                let end = (offset + chunk_size).min(total_entries);
                handles.push(
                    s.spawn(move || self.search_filename_range(offset, end, terms, query)),
                );
                offset = end;
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        merge_chunk_results(chunk_results, query.limit)
    }

    fn search_filename_range(
        &self,
        start: usize,
        end: usize,
        terms: &[PreparedTerm],
        query: &SearchQuery,
    ) -> (usize, Vec<u32>) {
        let mut count = 0usize;
        let mut slots = Vec::new();
        let mut lower_scratch = String::new();
        let all_terms_ascii = terms.iter().all(|t| t.is_ascii);

        self.entries
            .for_each_slice_in_range(start, end, |base, slice| {
                for (off, entry) in slice.iter().enumerate() {
                    if !entry.is_alive() {
                        continue;
                    }
                    let name_bytes = self.entry_name_bytes(entry);
                    let matched = if query.case_sensitive {
                        terms.iter().all(|t| contains_subslice(name_bytes, &t.bytes))
                    } else if entry.is_ascii() && all_terms_ascii {
                        terms
                            .iter()
                            .all(|t| contains_subslice_ignore_ascii_case(name_bytes, &t.bytes))
                    } else {
                        let name_str = unsafe { std::str::from_utf8_unchecked(name_bytes) };
                        lowercase_into(name_str, &mut lower_scratch);
                        let hay = lower_scratch.as_bytes();
                        terms.iter().all(|t| contains_subslice(hay, &t.bytes))
                    };

                    if matched {
                        count += 1;
                        if slots.len() < query.limit {
                            slots.push((base + off) as u32);
                        }
                    }
                }
            });
        (count, slots)
    }

    fn search_path_two_stage(
        &self,
        terms: &[PreparedTerm],
        query: &SearchQuery,
        num_threads: usize,
        total_entries: usize,
    ) -> (usize, Vec<u32>) {
        let path_terms: Vec<&PreparedTerm> = terms.iter().filter(|t| t.has_sep).collect();
        let bare_terms: Vec<&PreparedTerm> = terms.iter().filter(|t| !t.has_sep).collect();

        // O2: Reuse cached dir_flags buffer to avoid per-query 2 MB OS page zeroing.
        let mut dir_flags = self.dir_flags_buf.lock().unwrap();
        dir_flags.resize(total_entries, 0);
        dir_flags[..total_entries].fill(0);
        let dir_flags_slice = &mut dir_flags[..total_entries];

        if total_entries < 20_000 || num_threads == 1 {
            self.eval_dirs_range(
                0,
                total_entries,
                &path_terms,
                &bare_terms,
                terms,
                query.case_sensitive,
                dir_flags_slice,
            );
        } else {
            let chunk_size = (total_entries + num_threads - 1) / num_threads;
            thread::scope(|s| {
                let mut chunks = dir_flags_slice.chunks_mut(chunk_size);
                let mut offset = 0usize;
                while let Some(chunk) = chunks.next() {
                    let end = offset + chunk.len();
                    let pt = &path_terms;
                    let bt = &bare_terms;
                    s.spawn(move || {
                        self.eval_dirs_range(
                            offset,
                            end,
                            pt,
                            bt,
                            terms,
                            query.case_sensitive,
                            chunk,
                        );
                    });
                    offset = end;
                }
            });
        }

        let dir_flags_ref: &[u8] = dir_flags_slice;
        let pt_ref = &path_terms;
        let bt_ref = &bare_terms;

        if total_entries < 20_000 || num_threads == 1 {
            self.search_path_stage2_range(
                0,
                total_entries,
                terms,
                pt_ref,
                bt_ref,
                dir_flags_ref,
                query,
            )
        } else {
            let chunk_size = (total_entries + num_threads - 1) / num_threads;
            let chunk_results: Vec<(usize, Vec<u32>)> = thread::scope(|s| {
                let mut handles = Vec::with_capacity(num_threads);
                let mut offset = 0usize;
                while offset < total_entries {
                    let end = (offset + chunk_size).min(total_entries);
                    handles.push(s.spawn(move || {
                        self.search_path_stage2_range(
                            offset,
                            end,
                            terms,
                            pt_ref,
                            bt_ref,
                            dir_flags_ref,
                            query,
                        )
                    }));
                    offset = end;
                }
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            merge_chunk_results(chunk_results, query.limit)
        }
    }

    fn eval_dirs_range(
        &self,
        start: usize,
        end: usize,
        path_terms: &[&PreparedTerm],
        bare_terms: &[&PreparedTerm],
        all_terms: &[PreparedTerm],
        case_sensitive: bool,
        out_flags: &mut [u8],
    ) {
        let mut path_buf = String::with_capacity(260);
        self.entries
            .for_each_slice_in_range(start, end, |base, slice| {
                for (off, entry) in slice.iter().enumerate() {
                    if !entry.is_alive() || !entry.is_dir() {
                        continue;
                    }
                    let idx = base + off;
                    let local_idx = idx - start;
                    self.write_full_path_into(idx as u32, !case_sensitive, &mut path_buf);
                    path_buf.push('\\');
                    let hay_with_slash = path_buf.as_bytes();
                    let prefix_ok = path_terms
                        .iter()
                        .all(|t| contains_subslice(hay_with_slash, &t.prefix_with_slash));
                    if !prefix_ok {
                        continue;
                    }
                    let mut flags = 1u8;

                    let path_ok = path_terms
                        .iter()
                        .all(|t| contains_subslice(hay_with_slash, &t.bytes));
                    if path_ok {
                        flags |= 2;
                    }

                    path_buf.pop();
                    let hay_exact = path_buf.as_bytes();
                    let bare_ok = bare_terms
                        .iter()
                        .all(|t| contains_subslice(hay_exact, &t.bytes));
                    if bare_ok {
                        flags |= 4;
                    }

                    if all_terms.iter().all(|t| contains_subslice(hay_exact, &t.bytes)) {
                        flags |= 8;
                    }
                    out_flags[local_idx] = flags;
                }
            });
    }

    fn search_path_stage2_range(
        &self,
        start: usize,
        end: usize,
        all_terms: &[PreparedTerm],
        path_terms: &[&PreparedTerm],
        bare_terms: &[&PreparedTerm],
        dir_flags: &[u8],
        query: &SearchQuery,
    ) -> (usize, Vec<u32>) {
        let mut count = 0usize;
        let mut slots = Vec::new();
        let mut path_buf = String::with_capacity(260);
        let mut lower_scratch = String::new();
        let bare_all_ascii = bare_terms.iter().all(|t| t.is_ascii);
        let tail_all_ascii = path_terms.iter().all(|t| t.tail_is_ascii);
        let any_tail_empty = path_terms.iter().any(|t| t.tail.is_empty());

        self.entries
            .for_each_slice_in_range(start, end, |base, slice| {
                for (off, entry) in slice.iter().enumerate() {
                    if !entry.is_alive() {
                        continue;
                    }
                    let idx = base + off;

                    if entry.is_dir() {
                        if (dir_flags[idx] & 8) != 0 {
                            count += 1;
                            if slots.len() < query.limit {
                                slots.push(idx as u32);
                            }
                        }
                        continue;
                    }

                    if (entry.parent_idx as usize) < dir_flags.len() {
                        let pf = dir_flags[entry.parent_idx as usize];
                        if (pf & 1) == 0 {
                            continue;
                        }

                        if (pf & 4) == 0 && !bare_terms.is_empty() {
                            let name_bytes = self.entry_name_bytes(entry);
                            let bare_in_name = if query.case_sensitive {
                                bare_terms
                                    .iter()
                                    .all(|t| contains_subslice(name_bytes, &t.bytes))
                            } else if entry.is_ascii() && bare_all_ascii {
                                bare_terms.iter().all(|t| {
                                    contains_subslice_ignore_ascii_case(name_bytes, &t.bytes)
                                })
                            } else {
                                let s = unsafe { std::str::from_utf8_unchecked(name_bytes) };
                                lowercase_into(s, &mut lower_scratch);
                                bare_terms
                                    .iter()
                                    .all(|t| contains_subslice(lower_scratch.as_bytes(), &t.bytes))
                            };
                            if !bare_in_name {
                                continue;
                            }
                        }

                        if (pf & 2) != 0 {
                            count += 1;
                            if slots.len() < query.limit {
                                slots.push(idx as u32);
                            }
                            continue;
                        }

                        if !any_tail_empty {
                            let name_bytes = self.entry_name_bytes(entry);
                            let tail_prefix_hit = if query.case_sensitive {
                                path_terms.iter().any(|t| name_bytes.starts_with(&t.tail))
                            } else if entry.is_ascii() && tail_all_ascii {
                                path_terms.iter().any(|t| {
                                    name_bytes.len() >= t.tail.len()
                                        && name_bytes[..t.tail.len()].eq_ignore_ascii_case(&t.tail)
                                })
                            } else {
                                let s = unsafe { std::str::from_utf8_unchecked(name_bytes) };
                                lowercase_into(s, &mut lower_scratch);
                                path_terms
                                    .iter()
                                    .any(|t| lower_scratch.as_bytes().starts_with(&t.tail))
                            };
                            if !tail_prefix_hit {
                                continue;
                            }
                        }
                    }

                    self.write_full_path_into(idx as u32, !query.case_sensitive, &mut path_buf);
                    let hay = path_buf.as_bytes();
                    if all_terms.iter().all(|t| contains_subslice(hay, &t.bytes)) {
                        count += 1;
                        if slots.len() < query.limit {
                            slots.push(idx as u32);
                        }
                    }
                }
            });

        (count, slots)
    }

    fn write_full_path_into(&self, slot: u32, lowercase: bool, out: &mut String) {
        out.clear();
        let mut parts: [u32; 64] = [0; 64];
        let mut depth = 0usize;
        let mut cur = slot;

        while (cur as usize) < self.entries.len() && depth < parts.len() {
            let entry = self.entries.get_unchecked(cur as usize);
            if !entry.is_alive() || self.is_root_key(entry.frn()) {
                break;
            }
            parts[depth] = cur;
            depth += 1;
            if entry.parent_idx == PARENT_ROOT
                || entry.parent_idx == PARENT_UNRESOLVED
                || entry.parent_idx == cur
            {
                break;
            }
            cur = entry.parent_idx;
        }

        if lowercase {
            out.push(self.drive_letter.to_ascii_lowercase());
        } else {
            out.push(self.drive_letter);
        }
        out.push_str(":\\");

        for i in (0..depth).rev() {
            let e = self.entries.get_unchecked(parts[i] as usize);
            let name = self.entry_name(e);
            if lowercase {
                if e.is_ascii() {
                    // O1: Bulk memcpy + vectorized ASCII lowercase instead of per-char push.
                    // SAFETY: `e.is_ascii()` guarantees all bytes are < 0x80, so lowercased bytes remain valid UTF-8.
                    let v = unsafe { out.as_mut_vec() };
                    let start = v.len();
                    v.extend_from_slice(name.as_bytes());
                    v[start..].make_ascii_lowercase();
                } else {
                    for ch in name.chars() {
                        for lc in ch.to_lowercase() {
                            out.push(lc);
                        }
                    }
                }
            } else {
                out.push_str(name);
            }
            if i > 0 {
                out.push('\\');
            }
        }
    }

    /// Saves compact V4 snapshot (V3 + 128-bit ID interner + root key).
    pub fn save_to_file(&self, path: &Path) -> io::Result<()> {
        let file = File::create(path)?;
        let mut w = BufWriter::with_capacity(1024 * 1024, file);

        w.write_all(b"FSTIDX04")?;
        w.write_all(&[self.drive_letter as u8])?;
        w.write_all(&self.journal_id.to_le_bytes())?;
        w.write_all(&self.last_usn.to_le_bytes())?;
        w.write_all(&(self.entries.len() as u64).to_le_bytes())?;
        w.write_all(&(self.dead_count as u64).to_le_bytes())?;
        w.write_all(&(self.dead_name_bytes as u64).to_le_bytes())?;
        w.write_all(&(self.name_arena.chunks.len() as u64).to_le_bytes())?;
        w.write_all(&(self.name_arena.total_bytes as u64).to_le_bytes())?;
        w.write_all(&self.root_internal.to_le_bytes())?;
        w.write_all(&(self.ids.len() as u64).to_le_bytes())?;
        for id in self.ids.raw_ids() {
            w.write_all(&id.low.to_le_bytes())?;
            w.write_all(&id.high.to_le_bytes())?;
        }

        self.entries
            .for_each_slice_in_range(0, self.entries.len(), |_, slice| {
                for e in slice {
                    let _ = w.write_all(&e.parent_idx.to_le_bytes());
                    let _ = w.write_all(&e.name_off.to_le_bytes());
                    let _ = w.write_all(&e.mft_idx.to_le_bytes());
                    let _ = w.write_all(&e.mft_seq.to_le_bytes());
                    let _ = w.write_all(&e.len_flags.to_le_bytes());
                }
            });

        for chunk in &self.name_arena.chunks {
            w.write_all(&(chunk.len() as u32).to_le_bytes())?;
            w.write_all(chunk)?;
        }

        w.flush()
    }

    /// Loads V3 snapshot + USN checkpoint from disk.
    pub fn load_from_file(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let mut r = BufReader::with_capacity(1024 * 1024, file);

        let mut magic = [0u8; 8];
        r.read_exact(&mut magic)?;
        let is_v4 = match &magic {
            b"FSTIDX04" => true,
            // V3 snapshots predate ReFS support and are NTFS-only.
            b"FSTIDX03" => false,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid snapshot magic",
                ));
            }
        };

        let mut drive_buf = [0u8; 1];
        r.read_exact(&mut drive_buf)?;
        let drive_letter = (drive_buf[0] as char).to_ascii_uppercase();

        let journal_id = read_u64(&mut r)?;
        let last_usn = read_i64(&mut r)?;
        let entry_count = read_u64(&mut r)? as usize;
        let dead_count = read_u64(&mut r)? as usize;
        let dead_name_bytes = read_u64(&mut r)? as usize;
        let chunk_count = read_u64(&mut r)? as usize;
        let total_name_bytes = read_u64(&mut r)? as usize;

        let (ids, root_internal) = if is_v4 {
            let root_internal = read_u64(&mut r)?;
            let id_count = read_u64(&mut r)? as usize;
            let mut raw_ids = Vec::with_capacity(id_count);
            for _ in 0..id_count {
                let low = read_u64(&mut r)?;
                let high = read_u64(&mut r)?;
                raw_ids.push(FileId128 { low, high });
            }
            (FileIdInterner::from_raw_ids(raw_ids), root_internal)
        } else {
            (FileIdInterner::new(VolumeKind::Ntfs), NTFS_ROOT_INDEX)
        };

        let mut entries = PagedEntries::new();
        let mut frn_map = PagedFrnMap::with_capacity(entry_count);

        let mut rec_buf = [0u8; 16];
        for slot in 0..entry_count {
            r.read_exact(&mut rec_buf)?;
            let entry = Entry {
                parent_idx: u32::from_le_bytes(rec_buf[0..4].try_into().unwrap()),
                name_off: u32::from_le_bytes(rec_buf[4..8].try_into().unwrap()),
                mft_idx: u32::from_le_bytes(rec_buf[8..12].try_into().unwrap()),
                mft_seq: u16::from_le_bytes(rec_buf[12..14].try_into().unwrap()),
                len_flags: u16::from_le_bytes(rec_buf[14..16].try_into().unwrap()),
            };
            let s = entries.push(entry);
            debug_assert_eq!(s, slot as u32);
            if entry.is_alive() {
                frn_map.insert(entry.frn(), s);
            }
        }
        entries.shrink_tail();

        let mut chunks = Vec::with_capacity(chunk_count);
        let mut len_buf = [0u8; 4];
        for _ in 0..chunk_count {
            r.read_exact(&mut len_buf)?;
            let clen = u32::from_le_bytes(len_buf) as usize;
            let mut chunk = vec![0u8; clen];
            r.read_exact(&mut chunk)?;
            chunks.push(chunk);
        }

        Ok(Self {
            drive_letter,
            journal_id,
            last_usn,
            entries,
            name_arena: PagedNameArena {
                chunks,
                total_bytes: total_name_bytes,
            },
            frn_map,
            ids,
            root_internal,
            dead_count,
            dead_name_bytes,
            dir_flags_buf: Mutex::new(Vec::new()),
            compact_buf: Vec::new(),
        })
    }
}

struct PreparedTerm {
    bytes: Vec<u8>,
    is_ascii: bool,
    has_sep: bool,
    prefix_with_slash: Vec<u8>,
    tail: Vec<u8>,
    tail_is_ascii: bool,
}

impl PreparedTerm {
    fn new(raw: &str, case_sensitive: bool, match_path: bool) -> Self {
        let normalized = if match_path {
            raw.replace('/', "\\")
        } else {
            raw.to_string()
        };
        let has_sep = normalized.contains('\\');
        let bytes = if case_sensitive {
            normalized.as_bytes().to_vec()
        } else {
            normalized.to_lowercase().into_bytes()
        };
        let is_ascii = bytes.is_ascii();

        let (prefix_with_slash, tail) = if has_sep {
            let pos = bytes.iter().rposition(|&b| b == b'\\').unwrap();
            (bytes[..=pos].to_vec(), bytes[pos + 1..].to_vec())
        } else {
            (Vec::new(), Vec::new())
        };
        let tail_is_ascii = tail.is_ascii();

        Self {
            bytes,
            is_ascii,
            has_sep,
            prefix_with_slash,
            tail,
            tail_is_ascii,
        }
    }
}

fn merge_chunk_results(chunk_results: Vec<(usize, Vec<u32>)>, limit: usize) -> (usize, Vec<u32>) {
    let mut total_matches = 0usize;
    let mut matched_slots = Vec::with_capacity(limit.min(1024));
    for (cnt, slots) in chunk_results {
        total_matches += cnt;
        if matched_slots.len() < limit {
            let need = limit - matched_slots.len();
            matched_slots.extend(slots.into_iter().take(need));
        }
    }
    (total_matches, matched_slots)
}

#[inline]
fn lowercase_into(s: &str, scratch: &mut String) {
    scratch.clear();
    for ch in s.chars() {
        for lc in ch.to_lowercase() {
            scratch.push(lc);
        }
    }
}

fn read_u64(r: &mut impl Read) -> io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn read_i64(r: &mut impl Read) -> io::Result<i64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(i64::from_le_bytes(b))
}

#[inline(always)]
fn has_zero_byte(x: u64) -> bool {
    (x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080) != 0
}

#[inline]
fn find_byte(hay: &[u8], b: u8) -> Option<usize> {
    let mut i = 0;
    let len = hay.len();
    if len >= 8 {
        let mask = (b as u64).wrapping_mul(0x0101_0101_0101_0101);
        while i + 8 <= len {
            let w = u64::from_ne_bytes(hay[i..i + 8].try_into().unwrap());
            if has_zero_byte(w ^ mask) {
                for j in 0..8 {
                    if hay[i + j] == b {
                        return Some(i + j);
                    }
                }
            }
            i += 8;
        }
    }
    while i < len {
        if hay[i] == b {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[inline]
fn find_byte_alpha_icase(hay: &[u8], lower_alpha: u8) -> Option<usize> {
    let mut i = 0;
    let len = hay.len();
    if len >= 8 {
        let m = (lower_alpha as u64).wrapping_mul(0x0101_0101_0101_0101);
        while i + 8 <= len {
            let w = u64::from_ne_bytes(hay[i..i + 8].try_into().unwrap()) | 0x2020_2020_2020_2020;
            if has_zero_byte(w ^ m) {
                for j in 0..8 {
                    if (hay[i + j] | 0x20) == lower_alpha {
                        return Some(i + j);
                    }
                }
            }
            i += 8;
        }
    }
    while i < len {
        if (hay[i] | 0x20) == lower_alpha {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[inline]
fn find_byte2(hay: &[u8], b1: u8, b2: u8) -> Option<usize> {
    let mut i = 0;
    let len = hay.len();
    if len >= 8 {
        let m1 = (b1 as u64).wrapping_mul(0x0101_0101_0101_0101);
        let m2 = (b2 as u64).wrapping_mul(0x0101_0101_0101_0101);
        while i + 8 <= len {
            let w = u64::from_ne_bytes(hay[i..i + 8].try_into().unwrap());
            if has_zero_byte(w ^ m1) || has_zero_byte(w ^ m2) {
                for j in 0..8 {
                    let c = hay[i + j];
                    if c == b1 || c == b2 {
                        return Some(i + j);
                    }
                }
            }
            i += 8;
        }
    }
    while i < len {
        let c = hay[i];
        if c == b1 || c == b2 {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Fast byte-slice substring check.
#[inline]
pub fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    let n_len = needle.len();
    if n_len == 0 {
        return true;
    }
    if haystack.len() < n_len {
        return false;
    }
    if n_len == 1 {
        return find_byte(haystack, needle[0]).is_some();
    }
    let first = needle[0];
    let last_byte = needle[n_len - 1];
    let limit = haystack.len() - n_len;
    let mut i = 0usize;
    while i <= limit {
        if let Some(pos) = find_byte(&haystack[i..=limit], first) {
            let idx = i + pos;
            if haystack[idx + n_len - 1] == last_byte
                && haystack[idx + 1..idx + n_len - 1] == needle[1..n_len - 1]
            {
                return true;
            }
            i = idx + 1;
        } else {
            return false;
        }
    }
    false
}

/// Zero-allocation in-place ASCII case-insensitive substring check.
#[inline]
pub fn contains_subslice_ignore_ascii_case(haystack: &[u8], needle_lower: &[u8]) -> bool {
    let n_len = needle_lower.len();
    if n_len == 0 {
        return true;
    }
    if haystack.len() < n_len {
        return false;
    }
    let f_low = needle_lower[0];
    let f_up = f_low.to_ascii_uppercase();

    if n_len == 1 {
        return if f_low == f_up {
            find_byte(haystack, f_low).is_some()
        } else {
            find_byte2(haystack, f_low, f_up).is_some()
        };
    }

    let l_low = needle_lower[n_len - 1];
    let l_up = l_low.to_ascii_uppercase();
    let limit = haystack.len() - n_len;
    let mut i = 0usize;

    if f_low == f_up {
        while i <= limit {
            if let Some(pos) = find_byte(&haystack[i..=limit], f_low) {
                let idx = i + pos;
                let h_last = haystack[idx + n_len - 1];
                if (h_last == l_low || h_last == l_up)
                    && haystack[idx + 1..idx + n_len - 1]
                        .eq_ignore_ascii_case(&needle_lower[1..n_len - 1])
                {
                    return true;
                }
                i = idx + 1;
            } else {
                return false;
            }
        }
    } else if f_low.is_ascii_lowercase() {
        while i <= limit {
            if let Some(pos) = find_byte_alpha_icase(&haystack[i..=limit], f_low) {
                let idx = i + pos;
                let h_last = haystack[idx + n_len - 1];
                if (h_last == l_low || h_last == l_up)
                    && haystack[idx + 1..idx + n_len - 1]
                        .eq_ignore_ascii_case(&needle_lower[1..n_len - 1])
                {
                    return true;
                }
                i = idx + 1;
            } else {
                return false;
            }
        }
    } else {
        while i <= limit {
            if let Some(pos) = find_byte2(&haystack[i..=limit], f_low, f_up) {
                let idx = i + pos;
                let h_last = haystack[idx + n_len - 1];
                if (h_last == l_low || h_last == l_up)
                    && haystack[idx + 1..idx + n_len - 1]
                        .eq_ignore_ascii_case(&needle_lower[1..n_len - 1])
                {
                    return true;
                }
                i = idx + 1;
            } else {
                return false;
            }
        }
    }
    false
}
