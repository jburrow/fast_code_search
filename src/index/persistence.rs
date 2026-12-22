//! Persistent index storage
//!
//! Provides save/load functionality for the trigram index to speed up restarts.
//! Includes file locking for safe concurrent access (exclusive writes, shared reads).

use anyhow::{Context, Result};
use fs2::FileExt;
use roaring::RoaringBitmap;
use rustc_hash::FxHashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::trigram::Trigram;
use crate::faults::{self, Limit};
use crate::symbols::extractor::PackedRef;
use crate::symbols::PersistedSymbols;
use crate::utils::normalize_path_for_comparison;

/// One entry of the on-disk trigram directory: where a posting list lives
/// in the bitmap region. Fixed 16 bytes on disk (trigram, pad, offset, len).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirEntry {
    pub trigram: Trigram,
    pub offset: u64,
    pub len: u32,
}

const DIR_ENTRY_LEN: usize = 16;

/// A configured root in comparable form: canonical where the path exists
/// (so `/var/x` and `/private/var/x`, or a Windows 8.3 short name and its
/// long form, are one root), forward slashes, lowercased. A root that no
/// longer exists keeps its spelling.
fn root_key(path: &str) -> String {
    let canonical = crate::search::engine::canonicalize_lossy(std::path::Path::new(path));
    normalize_path_for_comparison(&canonical.to_string_lossy())
}

/// Serializes [`PersistedIndex::save`] within the process (see there).
static SAVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Makes every temp file name unique within the process.
static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Where a save of `path` writes before it renames: this prefix, then the
/// process id and a counter (`index.bin.tmp.<pid>.<n>`).
fn temp_prefix(path: &Path) -> std::path::PathBuf {
    let mut name = path.with_extension("bin.tmp").into_os_string();
    name.push(".");
    name.into()
}

/// One file operation of a save of `path`, as a fault point (see
/// `src/faults.rs`): called just before each of them.
fn step(path: &Path) -> std::io::Result<()> {
    crate::faults::io("save.step", path)
}

/// The temp file a save writes, with every write a [`step`].
struct SaveFile<'a> {
    file: &'a std::fs::File,
    /// The index being saved.
    path: &'a Path,
}

impl std::io::Write for &SaveFile<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        step(self.path)?;
        let mut file = self.file;
        file.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        let mut file = self.file;
        file.flush()
    }
}

/// Move a finished temp file over the index.
fn replace(tmp_path: &Path, path: &Path) -> std::io::Result<()> {
    step(path)?;
    crate::faults::io("save.rename", path)?;
    std::fs::rename(tmp_path, path)
}

/// Remove the temp files earlier saves of `path` left behind, and return
/// how many there were and their size in bytes.
///
/// A save that is killed (`kill -9`, a power cut) leaves its temp file, as
/// large as the index, and nothing used to remove it: each kill during a
/// save cost that much disk for good. Call it only while holding the index
/// lock (`crate::index_lock`) and before this process saves, so no other
/// save can be writing one of these files.
pub fn remove_stale_temp_files(path: &Path) -> (usize, u64) {
    let prefix = temp_prefix(path);
    let (Some(dir), Some(prefix)) = (prefix.parent(), prefix.file_name()) else {
        return (0, 0);
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let prefix = prefix.to_string_lossy();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    let (mut count, mut bytes) = (0, 0);
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(&*prefix) {
            continue;
        }
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if std::fs::remove_file(entry.path()).is_ok() {
            count += 1;
            bytes += size;
        }
    }
    (count, bytes)
}

/// One posting list to save: bytes already in the saved form (copied
/// from the mapped index file without decoding), an inline small list of
/// 0..=3 sorted unique doc IDs, or a bitmap.
pub enum Posting<'a> {
    Bytes(&'a [u8]),
    List(std::borrow::Cow<'a, RoaringBitmap>),
    /// 0..=3 sorted unique doc IDs stored inline (serialized directly into
    /// standard Roaring format without allocating a `RoaringBitmap`).
    Inline {
        ids: [u32; 3],
        len: u8,
    },
}

impl Posting<'_> {
    fn serialized_size(&self) -> usize {
        match self {
            Posting::Bytes(b) => b.len(),
            Posting::List(bm) => bm.serialized_size(),
            Posting::Inline { ids, len } => {
                let n = *len as usize;
                if n == 0 {
                    return 8;
                }
                let mut containers = 1usize;
                let mut prev_hi = (ids[0] >> 16) as u16;
                for &id in &ids[1..n] {
                    let hi = (id >> 16) as u16;
                    if hi != prev_hi {
                        containers += 1;
                        prev_hi = hi;
                    }
                }
                // COOKIE_NO_RUN (4) + size (4) + descriptions (4*c) + offsets (4*c) + values (2*n)
                8 + 8 * containers + 2 * n
            }
        }
    }

    fn write_to(&self, w: &mut impl std::io::Write) -> std::io::Result<()> {
        match self {
            Posting::Bytes(b) => w.write_all(b),
            Posting::List(bm) => bm.serialize_into(w),
            Posting::Inline { ids, len } => {
                const COOKIE_NO_RUN: u32 = 12346;
                let n = *len as usize;
                let mut buf = [0u8; 40];
                buf[0..4].copy_from_slice(&COOKIE_NO_RUN.to_le_bytes());
                if n == 0 {
                    return w.write_all(&buf[..8]);
                }
                let mut keys = [0u16; 3];
                let mut counts = [0u16; 3];
                let mut c = 0usize;
                for &id in &ids[..n] {
                    let hi = (id >> 16) as u16;
                    if c > 0 && keys[c - 1] == hi {
                        counts[c - 1] += 1;
                    } else {
                        keys[c] = hi;
                        counts[c] = 1;
                        c += 1;
                    }
                }
                buf[4..8].copy_from_slice(&(c as u32).to_le_bytes());
                let mut pos = 8usize;
                for i in 0..c {
                    buf[pos..pos + 2].copy_from_slice(&keys[i].to_le_bytes());
                    buf[pos + 2..pos + 4].copy_from_slice(&(counts[i] - 1).to_le_bytes());
                    pos += 4;
                }
                let mut data_off = (8 + 8 * c) as u32;
                for &cnt in &counts[..c] {
                    buf[pos..pos + 4].copy_from_slice(&data_off.to_le_bytes());
                    pos += 4;
                    data_off += 2 * u32::from(cnt);
                }
                for &id in &ids[..n] {
                    buf[pos..pos + 2].copy_from_slice(&(id as u16).to_le_bytes());
                    pos += 2;
                }
                w.write_all(&buf[..pos])
            }
        }
    }
}

impl<'a> From<&'a RoaringBitmap> for Posting<'a> {
    fn from(bm: &'a RoaringBitmap) -> Self {
        Posting::List(std::borrow::Cow::Borrowed(bm))
    }
}

impl From<RoaringBitmap> for Posting<'_> {
    fn from(bm: RoaringBitmap) -> Self {
        Posting::List(std::borrow::Cow::Owned(bm))
    }
}

/// The posting lists of a *loaded* index: the directory plus the mapped
/// bitmap region they point into. Bitmaps are deserialized straight from
/// the mapping by [`PersistedIndex::restore_trigram_index`]; nothing is
/// copied in between. Empty for an index built in memory for saving (the
/// live map is passed to [`PersistedIndex::save`] instead).
pub struct PersistedTrigramIndex {
    dir: Vec<DirEntry>,
    /// Start index in `dir` for each first trigram byte `0..=255`, with
    /// `first_byte_offsets[256] == dir.len()`. Enables O(log N) prefix and
    /// suffix lookups for 2-byte queries without changing the on-disk format.
    first_byte_offsets: [u32; 257],
    region: Option<Arc<memmap2::Mmap>>,
    region_start: usize,
}

impl Default for PersistedTrigramIndex {
    fn default() -> Self {
        Self {
            dir: Vec::new(),
            first_byte_offsets: [0; 257],
            region: None,
            region_start: 0,
        }
    }
}

impl PersistedTrigramIndex {
    fn from_parts_with_offsets(
        dir: Vec<DirEntry>,
        first_byte_offsets: [u32; 257],
        region: Option<Arc<memmap2::Mmap>>,
        region_start: usize,
    ) -> Self {
        Self {
            dir,
            first_byte_offsets,
            region,
            region_start,
        }
    }

    /// Number of trigrams in the loaded directory.
    pub fn len(&self) -> usize {
        self.dir.len()
    }

    /// Whether the loaded directory is empty.
    pub fn is_empty(&self) -> bool {
        self.dir.is_empty()
    }

    /// The directory, sorted by trigram.
    pub fn entries(&self) -> &[DirEntry] {
        &self.dir
    }

    /// The serialized posting list of `trigram`, read in place from the
    /// mapped file (a binary search of the directory), or `None` when the
    /// index has no such trigram.
    pub fn posting_bytes(&self, trigram: Trigram) -> Option<&[u8]> {
        self.find(trigram).map(|e| self.bitmap_bytes(e))
    }

    /// The directory entry of `trigram`, if the index has one.
    pub fn find(&self, trigram: Trigram) -> Option<&DirEntry> {
        let key = trigram.as_bytes();
        let lo = self.first_byte_offsets[key[0] as usize] as usize;
        let hi = self.first_byte_offsets[key[0] as usize + 1] as usize;
        let slice = &self.dir[lo..hi];
        slice
            .binary_search_by_key(&key, |e| e.trigram.as_bytes())
            .ok()
            .map(|i| &slice[i])
    }

    /// Union of every posting list whose trigram starts with `[a, b]` or ends
    /// with `[a, b]`, minus `void`. Every document with content/stem length >= 3
    /// containing the 2-byte sequence `[a, b]` appears in at least one such
    /// trigram (`[a, b, c]` or `[c, a, b]`).
    pub fn search_bigram(&self, a: u8, b: u8, void: &RoaringBitmap) -> RoaringBitmap {
        let mut out = RoaringBitmap::new();
        // 1. All trigrams `[a, b, *]`: contiguous subslice within `first_byte == a`.
        let a_lo = self.first_byte_offsets[a as usize] as usize;
        let a_hi = self.first_byte_offsets[a as usize + 1] as usize;
        let a_slice = &self.dir[a_lo..a_hi];
        let start = a_slice.partition_point(|e| e.trigram.as_bytes()[1] < b);
        for e in &a_slice[start..] {
            if e.trigram.as_bytes()[1] != b {
                break;
            }
            out |= self.decode(e);
        }
        // 2. All trigrams `[c, a, b]` for each populated first byte `c`.
        for c in 0usize..256 {
            let lo = self.first_byte_offsets[c] as usize;
            let hi = self.first_byte_offsets[c + 1] as usize;
            if lo == hi {
                continue;
            }
            let key = [c as u8, a, b];
            let slice = &self.dir[lo..hi];
            if let Ok(idx) = slice.binary_search_by_key(&key, |e| e.trigram.as_bytes()) {
                out |= self.decode(&slice[idx]);
            }
        }
        if !void.is_empty() {
            out -= void;
        }
        out
    }

    /// Decode one posting list from the mapping. The file's checksum was
    /// verified when it was mapped, so a list that fails to decode means
    /// the file changed underneath us; it is logged and read as empty.
    pub fn decode(&self, e: &DirEntry) -> RoaringBitmap {
        RoaringBitmap::deserialize_from(self.bitmap_bytes(e)).unwrap_or_else(|err| {
            tracing::error!(
                trigram = ?e.trigram,
                error = %err,
                "A posting list in the mapped index file does not decode; \
                 the file was changed on disk while the server ran"
            );
            RoaringBitmap::new()
        })
    }

    /// Whether the posting list of `e` holds `doc_id`, read from the
    /// mapping without decoding the list: only the container that would
    /// hold it is looked at. A list that does not parse is decoded instead,
    /// which logs it.
    pub fn list_contains(&self, e: &DirEntry, doc_id: u32) -> bool {
        serialized_contains(self.bitmap_bytes(e), doc_id)
            .unwrap_or_else(|| self.decode(e).contains(doc_id))
    }

    /// Bytes of posting lists in the mapping (what the page cache may
    /// hold of them).
    pub fn mapped_bytes(&self) -> u64 {
        self.dir.last().map_or(0, |e| e.offset + e.len as u64)
    }

    /// Heap bytes of the directory.
    pub fn heap_bytes(&self) -> u64 {
        crate::heap_size::vec(&self.dir)
    }

    pub(crate) fn region_bytes(&self) -> &[u8] {
        self.region
            .as_deref()
            .map(|m| &m[self.region_start..])
            .unwrap_or(&[])
    }

    pub(crate) fn bitmap_bytes(&self, e: &DirEntry) -> &[u8] {
        let region = self.region_bytes();
        &region[e.offset as usize..e.offset as usize + e.len as usize]
    }
}

/// Whether a bitmap in the standard Roaring format (as
/// `RoaringBitmap::serialize_into` writes it) holds `value`, found by a
/// binary search of its container keys and of that one container, without
/// decoding the bitmap. `None` when the bytes are not a well-formed bitmap.
///
/// The integrity check asks this for every trigram of a file; decoding a
/// whole list per question made a scrub step hold the read lock for
/// seconds on a large loaded index.
pub(crate) fn serialized_contains(bytes: &[u8], value: u32) -> Option<bool> {
    const COOKIE_NO_RUN: u32 = 12346;
    const COOKIE_RUN: u32 = 12347;
    let u16_at = |at: usize| -> Option<u16> {
        Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
    };
    let u32_at = |at: usize| -> Option<u32> {
        Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
    };
    let cookie = u32_at(0)?;
    let (size, run_flags, header_end, has_offsets) = if cookie == COOKIE_NO_RUN {
        (u32_at(4)? as usize, None, 8, true)
    } else if cookie & 0xFFFF == COOKIE_RUN {
        let size = (cookie >> 16) as usize + 1;
        let flags = bytes.get(4..4 + size.div_ceil(8))?;
        (size, Some(flags), 4 + size.div_ceil(8), size >= 4)
    } else {
        return None;
    };
    let descriptions = header_end;
    let key_of = |i: usize| u16_at(descriptions + 4 * i);
    let card_of = |i: usize| u16_at(descriptions + 4 * i + 2).map(|c| c as usize + 1);
    let high = (value >> 16) as u16;
    let low = value as u16;
    // Container keys are sorted.
    let (mut lo, mut hi) = (0usize, size);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if key_of(mid)? < high {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo == size || key_of(lo)? != high {
        return Some(false);
    }
    let i = lo;
    let is_run = |i: usize| run_flags.is_some_and(|f| f[i / 8] & (1 << (i % 8)) != 0);
    let offsets = descriptions + 4 * size;
    // Where a container starts, and how many bytes one takes.
    let container_len = |i: usize, at: usize| -> Option<usize> {
        Some(if is_run(i) {
            2 + 4 * u16_at(at)? as usize
        } else if card_of(i)? > 4096 {
            8 * 1024
        } else {
            2 * card_of(i)?
        })
    };
    let start = if has_offsets {
        u32_at(offsets + 4 * i)? as usize
    } else {
        // Fewer than four containers and no offsets: walk them.
        let mut at = offsets;
        for j in 0..i {
            at += container_len(j, at)?;
        }
        at
    };
    let len = container_len(i, start)?;
    let body = bytes.get(start..start + len)?;
    let word = |k: usize| u16::from_le_bytes([body[2 * k], body[2 * k + 1]]);
    Some(if is_run(i) {
        let runs = word(0) as usize;
        // Runs are (start, length - 1), sorted by start: the last run
        // starting at or before `low`.
        let (mut lo, mut hi) = (0usize, runs);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if word(1 + 2 * mid) <= low {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo > 0 && {
            let run = lo - 1;
            let first = word(1 + 2 * run) as u32;
            (low as u32) <= first + word(2 + 2 * run) as u32
        }
    } else if card_of(i)? > 4096 {
        let w = low as usize / 64;
        let bits = u64::from_le_bytes(body[8 * w..8 * w + 8].try_into().ok()?);
        bits & (1 << (low % 64)) != 0
    } else {
        let n = body.len() / 2;
        let (mut lo, mut hi) = (0usize, n);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if word(mid) < low {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo < n && word(lo) == low
    })
}

#[inline(always)]
fn array_or_bitmap_is_disjoint(body: &[u8], card: usize, lows: &[u16]) -> bool {
    if card > 4096 {
        let bptr = body.as_ptr();
        for &low in lows {
            // SAFETY: `card > 4096` guarantees `body.len() == 8192` and `low >> 3 < 8192`.
            let byte = unsafe { *bptr.add((low >> 3) as usize) };
            if byte & (1u8 << (low & 7)) != 0 {
                return false;
            }
        }
        return true;
    }
    let n = card;
    if n == 0 {
        return true;
    }
    let bptr = body.as_ptr();
    let word = |k: usize| -> u16 {
        // SAFETY: `k < n` and `body.len() == 2 * n`.
        u16::from_le(unsafe { (bptr.add(2 * k) as *const u16).read_unaligned() })
    };
    let first = word(0);
    let last = word(n - 1);
    if lows[lows.len() - 1] < first || lows[0] > last {
        return true;
    }
    if n == 1 {
        return if lows.len() <= 8 {
            !lows.contains(&first)
        } else {
            lows.binary_search(&first).is_err()
        };
    }
    #[cfg(target_arch = "x86_64")]
    if (8..=16).contains(&n) && lows.len() <= 4 {
        use std::arch::x86_64::*;
        // SAFETY: SSE2 is baseline on x86_64; `n >= 8` guarantees `body.len() >= 16`.
        unsafe {
            let v0 = _mm_loadu_si128(bptr as *const __m128i);
            let v1 = _mm_loadu_si128(bptr.add(2 * (n - 8)) as *const __m128i);
            for &low in lows {
                if low < first {
                    continue;
                }
                if low > last {
                    break;
                }
                let q = _mm_set1_epi16(low as i16);
                let eq = _mm_or_si128(_mm_cmpeq_epi16(v0, q), _mm_cmpeq_epi16(v1, q));
                if _mm_movemask_epi8(eq) != 0 {
                    return false;
                }
            }
            return true;
        }
    }
    if n <= 16 {
        let mut a = 0usize;
        let mut b = 0usize;
        let mut va = first;
        while b < lows.len() {
            let vb = lows[b];
            if va < vb {
                a += 1;
                if a >= n {
                    break;
                }
                va = word(a);
            } else if va > vb {
                b += 1;
            } else {
                return false;
            }
        }
        return true;
    }
    if lows.len() * 8 < n {
        let mut alo = 0usize;
        for &low in lows {
            if low < first {
                continue;
            }
            if low > last {
                break;
            }
            let (mut l, mut r) = (alo, n);
            while l < r {
                let mid = (l + r) / 2;
                if word(mid) < low {
                    l = mid + 1;
                } else {
                    r = mid;
                }
            }
            if l < n && word(l) == low {
                return false;
            }
            alo = l;
        }
    } else {
        let mut a = 0usize;
        let mut b = 0usize;
        while a < n && b < lows.len() {
            let va = word(a);
            let vb = lows[b];
            if va < vb {
                a += 1;
            } else if va > vb {
                b += 1;
            } else {
                return false;
            }
        }
    }
    true
}

/// Whether a serialized Roaring bitmap is disjoint from `groups` — pairs of
/// `(high_16_bits, sorted_non_empty_low_16_bits)` sorted ascending by `high`.
///
/// Inspects only the matching containers directly in the mapped bytes without
/// decoding or allocating a `RoaringBitmap`. Returns `None` if `bytes` is not
/// a well-formed Roaring bitmap.
#[inline]
pub(crate) fn serialized_is_disjoint_grouped(
    bytes: &[u8],
    groups: &[(u16, Vec<u16>)],
) -> Option<bool> {
    if groups.is_empty() {
        return Some(true);
    }
    const COOKIE_NO_RUN: u32 = 12346;
    const COOKIE_RUN: u32 = 12347;
    if bytes.len() < 8 {
        return None;
    }
    let ptr = bytes.as_ptr();
    // SAFETY: `bytes.len() >= 8`, unaligned little-endian read of first 4 bytes.
    let cookie = u32::from_le(unsafe { (ptr as *const u32).read_unaligned() });

    // Fast path: single-group query against single-container bitmap (handles
    // virtually all posting lists for corpora under 65,536 documents).
    if groups.len() == 1 {
        let (high, lows) = &groups[0];
        if lows.is_empty() {
            return Some(true);
        }
        if cookie == COOKIE_NO_RUN && bytes.len() >= 16 {
            // SAFETY: `bytes.len() >= 16`.
            let size = u32::from_le(unsafe { (ptr.add(4) as *const u32).read_unaligned() });
            if size == 1 {
                let key = u16::from_le(unsafe { (ptr.add(8) as *const u16).read_unaligned() });
                if key != *high {
                    return Some(true);
                }
                let card = u16::from_le(unsafe { (ptr.add(10) as *const u16).read_unaligned() })
                    as usize
                    + 1;
                let start =
                    u32::from_le(unsafe { (ptr.add(12) as *const u32).read_unaligned() }) as usize;
                let need = if card > 4096 { 8 * 1024 } else { 2 * card };
                let body = bytes.get(start..start.checked_add(need)?)?;
                return Some(array_or_bitmap_is_disjoint(body, card, lows));
            }
        } else if cookie == COOKIE_RUN && bytes.len() >= 9 {
            // `cookie == COOKIE_RUN` implies `size == 1` (`cookie >> 16 == 0`),
            // `run_flags` is 1 byte at offset 4, description at 5..9, no offsets.
            let is_run = (bytes[4] & 1) != 0;
            // SAFETY: `bytes.len() >= 9`.
            let key = u16::from_le(unsafe { (ptr.add(5) as *const u16).read_unaligned() });
            if key != *high {
                return Some(true);
            }
            if !is_run {
                let card = u16::from_le(unsafe { (ptr.add(7) as *const u16).read_unaligned() })
                    as usize
                    + 1;
                let need = if card > 4096 { 8 * 1024 } else { 2 * card };
                let body = bytes.get(9..9 + need)?;
                return Some(array_or_bitmap_is_disjoint(body, card, lows));
            }
            if bytes.len() >= 11 {
                let runs =
                    u16::from_le(unsafe { (ptr.add(9) as *const u16).read_unaligned() }) as usize;
                let body = bytes.get(9..9 + 2 + 4 * runs)?;
                return Some(run_container_is_disjoint(body, runs, lows));
            }
        }
    }

    let u16_at = |at: usize| -> Option<u16> {
        Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
    };
    let u32_at = |at: usize| -> Option<u32> {
        Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
    };
    let (size, run_flags, header_end, has_offsets) = if cookie == COOKIE_NO_RUN {
        (u32_at(4)? as usize, None, 8, true)
    } else if cookie & 0xFFFF == COOKIE_RUN {
        let size = (cookie >> 16) as usize + 1;
        let flags = bytes.get(4..4 + size.div_ceil(8))?;
        (size, Some(flags), 4 + size.div_ceil(8), size >= 4)
    } else {
        return None;
    };
    if size == 0 {
        return Some(true);
    }
    let descriptions = header_end;
    let key_of = |i: usize| u16_at(descriptions + 4 * i);
    let card_of = |i: usize| u16_at(descriptions + 4 * i + 2).map(|c| c as usize + 1);
    let is_run = |i: usize| run_flags.is_some_and(|f| f[i / 8] & (1 << (i % 8)) != 0);
    let offsets = descriptions + 4 * size;
    let container_len = |i: usize, at: usize| -> Option<usize> {
        Some(if is_run(i) {
            2 + 4 * u16_at(at)? as usize
        } else if card_of(i)? > 4096 {
            8 * 1024
        } else {
            2 * card_of(i)?
        })
    };

    let mut search_lo = 0usize;
    for (high, lows) in groups {
        if lows.is_empty() {
            continue;
        }
        let (mut lo, mut hi) = (search_lo, size);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if key_of(mid)? < *high {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        search_lo = lo;
        if lo == size || key_of(lo)? != *high {
            continue;
        }
        let i = lo;
        search_lo = i + 1;

        let start = if has_offsets {
            u32_at(offsets + 4 * i)? as usize
        } else {
            let mut at = offsets;
            for j in 0..i {
                at += container_len(j, at)?;
            }
            at
        };
        let len = container_len(i, start)?;
        let body = bytes.get(start..start + len)?;
        let word = |k: usize| u16::from_le_bytes([body[2 * k], body[2 * k + 1]]);

        if is_run(i) {
            let runs = word(0) as usize;
            let mut r = 0usize;
            for &low in lows {
                let low32 = low as u32;
                while r < runs {
                    let first = word(1 + 2 * r) as u32;
                    let end = first + word(2 + 2 * r) as u32;
                    if end < low32 {
                        r += 1;
                    } else {
                        if first <= low32 {
                            return Some(false);
                        }
                        break;
                    }
                }
                if r == runs {
                    break;
                }
            }
        } else if card_of(i)? > 4096 {
            for &low in lows {
                let byte_idx = (low >> 3) as usize;
                if body[byte_idx] & (1u8 << (low & 7)) != 0 {
                    return Some(false);
                }
            }
        } else {
            let n = body.len() / 2;
            if n == 0 {
                continue;
            }
            let first = word(0);
            let last = word(n - 1);
            if lows[lows.len() - 1] < first || lows[0] > last {
                continue;
            }
            if lows.len() * 8 < n {
                let mut alo = 0usize;
                for &low in lows {
                    if low > last {
                        break;
                    }
                    let (mut l, mut r) = (alo, n);
                    while l < r {
                        let mid = (l + r) / 2;
                        if word(mid) < low {
                            l = mid + 1;
                        } else {
                            r = mid;
                        }
                    }
                    if l < n && word(l) == low {
                        return Some(false);
                    }
                    alo = l;
                }
            } else {
                let mut a = 0usize;
                let mut b = 0usize;
                while a < n && b < lows.len() {
                    let va = word(a);
                    let vb = lows[b];
                    if va < vb {
                        a += 1;
                    } else if va > vb {
                        b += 1;
                    } else {
                        return Some(false);
                    }
                }
            }
        }
    }
    Some(true)
}

/// Check whether `(B \ V) ∪ H == B` directly on serialized Roaring bitmap bytes `B`,
/// where `V` is given as sorted `(high, sorted lows)` groups and `H` is a small
/// `RoaringBitmap` (`len <= 64`).
///
/// Mathematically: `(B \ V) ∪ H == B  <=>  (H ⊆ B) ∧ (B ∩ (V \ H) == ∅)`.
/// Uses stack storage (zero heap allocations). Returns `None` if `H` exceeds
/// the stack cap or `bytes` is malformed.
pub(crate) fn serialized_unchanged_after_update(
    bytes: &[u8],
    void_groups: &[(u16, Vec<u16>)],
    heap: &RoaringBitmap,
) -> Option<bool> {
    if heap.is_empty() {
        return serialized_is_disjoint_grouped(bytes, void_groups);
    }
    const MAX_STACK_HEAP: u64 = 64;
    if heap.len() > MAX_STACK_HEAP {
        return None;
    }
    let mut ids = [0u32; 64];
    let mut n = 0usize;
    for id in heap {
        ids[n] = id;
        n += 1;
    }
    serialized_unchanged_after_update_ids(bytes, void_groups, &ids[..n])
}

/// Test whether a serialized Roaring run container `body` (`2 + 4 * runs` bytes)
/// is disjoint from sorted unique `lows`.
#[inline]
fn run_container_is_disjoint(body: &[u8], runs: usize, lows: &[u16]) -> bool {
    if runs == 0 || lows.is_empty() {
        return true;
    }
    let bptr = body.as_ptr();
    let word = |k: usize| -> u16 {
        // SAFETY: `body.len() == 2 + 4 * runs` and `k < 1 + 2 * runs`.
        u16::from_le(unsafe { (bptr.add(2 * k) as *const u16).read_unaligned() })
    };
    let min_val = word(1);
    let max_val = word(2 * runs - 1) as u32 + word(2 * runs) as u32;
    if (lows[lows.len() - 1] as u32) < min_val as u32 || (lows[0] as u32) > max_val {
        return true;
    }
    let mut r_lo = 0usize;
    for &low in lows {
        let low32 = low as u32;
        if low32 > max_val {
            break;
        }
        if runs - r_lo <= 8 {
            while r_lo < runs {
                let first = word(1 + 2 * r_lo) as u32;
                let end = first + word(2 + 2 * r_lo) as u32;
                if end < low32 {
                    r_lo += 1;
                } else {
                    if first <= low32 {
                        return false;
                    }
                    break;
                }
            }
            if r_lo == runs {
                break;
            }
        } else {
            let (mut l, mut r) = (r_lo, runs);
            while l < r {
                let mid = (l + r) / 2;
                let end = word(1 + 2 * mid) as u32 + word(2 + 2 * mid) as u32;
                if end < low32 {
                    l = mid + 1;
                } else {
                    r = mid;
                }
            }
            r_lo = l;
            if l == runs {
                break;
            }
            if (word(1 + 2 * l) as u32) <= low32 {
                return false;
            }
        }
    }
    true
}

/// Check whether a single serialized Roaring container `body` satisfies
/// `H ⊆ B` and `B ∩ (V \ H) == ∅` for sorted unique `h_lows` and `v_lows`.
#[inline]
fn container_unchanged_after_update(
    body: &[u8],
    is_run: bool,
    card: usize,
    v_lows: &[u16],
    h_lows: &[u16],
) -> bool {
    let bptr = body.as_ptr();
    let word = |k: usize| -> u16 {
        // SAFETY: callers validate `body` length before calling.
        u16::from_le(unsafe { (bptr.add(2 * k) as *const u16).read_unaligned() })
    };

    if is_run {
        let runs = word(0) as usize;
        if runs == 0 {
            return h_lows.is_empty();
        }
        let max_val = word(2 * runs - 1) as u32 + word(2 * runs) as u32;
        // 1. Check H ⊆ B
        let mut r_lo = 0usize;
        for &low in h_lows {
            let low32 = low as u32;
            if low32 > max_val {
                return false;
            }
            let (mut l, mut r) = (r_lo, runs);
            while l < r {
                let mid = (l + r) / 2;
                let end = word(1 + 2 * mid) as u32 + word(2 + 2 * mid) as u32;
                if end < low32 {
                    l = mid + 1;
                } else {
                    r = mid;
                }
            }
            if l == runs || low32 < word(1 + 2 * l) as u32 {
                return false;
            }
            r_lo = l;
        }
        // 2. Check B ∩ (V \ H) == ∅
        let mut r_lo = 0usize;
        let mut hi_p = 0usize;
        for &vlow in v_lows {
            while hi_p < h_lows.len() && h_lows[hi_p] < vlow {
                hi_p += 1;
            }
            if hi_p < h_lows.len() && h_lows[hi_p] == vlow {
                continue;
            }
            let low32 = vlow as u32;
            if low32 > max_val {
                break;
            }
            let (mut l, mut r) = (r_lo, runs);
            while l < r {
                let mid = (l + r) / 2;
                let end = word(1 + 2 * mid) as u32 + word(2 + 2 * mid) as u32;
                if end < low32 {
                    l = mid + 1;
                } else {
                    r = mid;
                }
            }
            r_lo = l;
            if l == runs {
                break;
            }
            if (word(1 + 2 * l) as u32) <= low32 {
                return false;
            }
        }
        return true;
    }

    if card > 4096 {
        // Bitmap container: O(1) bit probe per element.
        for &low in h_lows {
            // SAFETY: `card > 4096` guarantees `body.len() == 8192`.
            let byte = unsafe { *bptr.add((low >> 3) as usize) };
            if byte & (1u8 << (low & 7)) == 0 {
                return false;
            }
        }
        let mut hi_p = 0usize;
        for &vlow in v_lows {
            while hi_p < h_lows.len() && h_lows[hi_p] < vlow {
                hi_p += 1;
            }
            if hi_p < h_lows.len() && h_lows[hi_p] == vlow {
                continue;
            }
            // SAFETY: `card > 4096` guarantees `body.len() == 8192`.
            let byte = unsafe { *bptr.add((vlow >> 3) as usize) };
            if byte & (1u8 << (vlow & 7)) != 0 {
                return false;
            }
        }
        return true;
    }

    // Array container: sorted u16 slice of length `n`.
    let n = card;
    if n == 0 {
        return h_lows.is_empty();
    }
    let first = word(0);
    let last = word(n - 1);
    // 1. Check H ⊆ B
    if !h_lows.is_empty() {
        if h_lows[0] < first || h_lows[h_lows.len() - 1] > last {
            return false;
        }
        let mut alo = 0usize;
        for &low in h_lows {
            let (mut l, mut r) = (alo, n);
            while l < r {
                let mid = (l + r) / 2;
                if word(mid) < low {
                    l = mid + 1;
                } else {
                    r = mid;
                }
            }
            if l >= n || word(l) != low {
                return false;
            }
            alo = l + 1;
        }
    }
    // 2. Check B ∩ (V \ H) == ∅
    if !v_lows.is_empty() && !(v_lows[v_lows.len() - 1] < first || v_lows[0] > last) {
        let mut alo = 0usize;
        let mut hi_p = 0usize;
        for &vlow in v_lows {
            if vlow > last {
                break;
            }
            while hi_p < h_lows.len() && h_lows[hi_p] < vlow {
                hi_p += 1;
            }
            if hi_p < h_lows.len() && h_lows[hi_p] == vlow {
                continue;
            }
            let (mut l, mut r) = (alo, n);
            while l < r {
                let mid = (l + r) / 2;
                if word(mid) < vlow {
                    l = mid + 1;
                } else {
                    r = mid;
                }
            }
            if l < n && word(l) == vlow {
                return false;
            }
            alo = l;
        }
    }
    true
}

/// Check whether `(B \ V) ∪ H == B` directly on serialized Roaring bitmap bytes `B`,
/// where `V` is sorted `(high, sorted lows)` groups and `H` is a sorted unique
/// slice of `<= 64` document IDs.
pub(crate) fn serialized_unchanged_after_update_ids(
    bytes: &[u8],
    void_groups: &[(u16, Vec<u16>)],
    heap_ids: &[u32],
) -> Option<bool> {
    if heap_ids.is_empty() {
        return serialized_is_disjoint_grouped(bytes, void_groups);
    }
    if heap_ids.len() > 64 {
        return None;
    }

    const COOKIE_NO_RUN: u32 = 12346;
    const COOKIE_RUN: u32 = 12347;
    if bytes.len() < 8 {
        return None;
    }
    let ptr = bytes.as_ptr();
    // SAFETY: `bytes.len() >= 8`, unaligned LE read.
    let cookie = u32::from_le(unsafe { (ptr as *const u32).read_unaligned() });

    // Single-container fast path: covers all corpora < 65,536 docs where both
    // `heap_ids` and `void_groups` sit in a single high-16-bit container.
    let first_h_hi = (heap_ids[0] >> 16) as u16;
    let last_h_hi = (heap_ids[heap_ids.len() - 1] >> 16) as u16;
    if first_h_hi == last_h_hi
        && (void_groups.is_empty() || (void_groups.len() == 1 && void_groups[0].0 == first_h_hi))
    {
        let single = if cookie == COOKIE_NO_RUN && bytes.len() >= 16 {
            let size = u32::from_le(unsafe { (ptr.add(4) as *const u32).read_unaligned() });
            if size == 1 {
                let key = u16::from_le(unsafe { (ptr.add(8) as *const u16).read_unaligned() });
                let card = u16::from_le(unsafe { (ptr.add(10) as *const u16).read_unaligned() })
                    as usize
                    + 1;
                let start =
                    u32::from_le(unsafe { (ptr.add(12) as *const u32).read_unaligned() }) as usize;
                let need = if card > 4096 { 8 * 1024 } else { 2 * card };
                Some((
                    key,
                    false,
                    card,
                    bytes.get(start..start.checked_add(need)?)?,
                ))
            } else {
                None
            }
        } else if cookie == COOKIE_RUN && bytes.len() >= 9 {
            let is_run = (bytes[4] & 1) != 0;
            let key = u16::from_le(unsafe { (ptr.add(5) as *const u16).read_unaligned() });
            if !is_run {
                let card = u16::from_le(unsafe { (ptr.add(7) as *const u16).read_unaligned() })
                    as usize
                    + 1;
                let need = if card > 4096 { 8 * 1024 } else { 2 * card };
                Some((key, false, card, bytes.get(9..9 + need)?))
            } else if bytes.len() >= 11 {
                let runs =
                    u16::from_le(unsafe { (ptr.add(9) as *const u16).read_unaligned() }) as usize;
                Some((key, true, 0, bytes.get(9..9 + 2 + 4 * runs)?))
            } else {
                return None;
            }
        } else {
            None
        };

        if let Some((key, is_run, card, body)) = single {
            if key != first_h_hi {
                // `heap_ids` is non-empty so `H ⊄ B`.
                return Some(false);
            }
            let mut h_buf = [0u16; 64];
            for (dst, &id) in h_buf.iter_mut().zip(heap_ids.iter()) {
                *dst = id as u16;
            }
            let v_lows: &[u16] = void_groups.first().map_or(&[], |(_, lows)| lows.as_slice());
            return Some(container_unchanged_after_update(
                body,
                is_run,
                card,
                v_lows,
                &h_buf[..heap_ids.len()],
            ));
        }
    }

    let u16_at = |at: usize| -> Option<u16> {
        Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
    };
    let u32_at = |at: usize| -> Option<u32> {
        Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
    };
    let (size, run_flags, header_end, has_offsets) = if cookie == COOKIE_NO_RUN {
        (u32_at(4)? as usize, None, 8, true)
    } else if cookie & 0xFFFF == COOKIE_RUN {
        let size = (cookie >> 16) as usize + 1;
        let flags = bytes.get(4..4 + size.div_ceil(8))?;
        (size, Some(flags), 4 + size.div_ceil(8), size >= 4)
    } else {
        return None;
    };
    if size == 0 {
        // `heap_ids` is non-empty so `H ⊄ ∅`.
        return Some(false);
    }
    let descriptions = header_end;
    let key_of = |i: usize| u16_at(descriptions + 4 * i);
    let card_of = |i: usize| u16_at(descriptions + 4 * i + 2).map(|c| c as usize + 1);
    let is_run = |i: usize| run_flags.is_some_and(|f| f[i / 8] & (1 << (i % 8)) != 0);
    let offsets = descriptions + 4 * size;
    let container_len = |i: usize, at: usize| -> Option<usize> {
        Some(if is_run(i) {
            2 + 4 * u16_at(at)? as usize
        } else if card_of(i)? > 4096 {
            8 * 1024
        } else {
            2 * card_of(i)?
        })
    };

    let mut hi_pos = 0usize;
    let mut h_buf = [0u16; 64];
    let mut vi = 0usize;
    let mut search_lo = 0usize;

    while vi < void_groups.len() || hi_pos < heap_ids.len() {
        let v_hi = void_groups.get(vi).map(|(h, _)| *h);
        let h_hi = heap_ids.get(hi_pos).map(|&id| (id >> 16) as u16);
        let hi = match (v_hi, h_hi) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => break,
        };

        let v_lows: &[u16] = if v_hi == Some(hi) {
            let lows = &void_groups[vi].1;
            vi += 1;
            lows.as_slice()
        } else {
            &[]
        };

        let mut h_len = 0usize;
        while hi_pos < heap_ids.len() {
            let id = heap_ids[hi_pos];
            if (id >> 16) as u16 != hi {
                break;
            }
            h_buf[h_len] = id as u16;
            h_len += 1;
            hi_pos += 1;
        }
        let h_lows = &h_buf[..h_len];
        if v_lows.is_empty() && h_lows.is_empty() {
            continue;
        }

        // Locate container `hi` in `bytes`.
        let found_i = if search_lo < size && key_of(search_lo)? == hi {
            Some(search_lo)
        } else {
            let (mut lo, mut hi_idx) = (search_lo, size);
            while lo < hi_idx {
                let mid = (lo + hi_idx) / 2;
                if key_of(mid)? < hi {
                    lo = mid + 1;
                } else {
                    hi_idx = mid;
                }
            }
            search_lo = lo;
            if lo < size && key_of(lo)? == hi {
                Some(lo)
            } else {
                None
            }
        };

        let Some(i) = found_i else {
            if !h_lows.is_empty() {
                return Some(false);
            }
            continue;
        };
        search_lo = i + 1;

        let start = if has_offsets {
            u32_at(offsets + 4 * i)? as usize
        } else {
            let mut at = offsets;
            for j in 0..i {
                at += container_len(j, at)?;
            }
            at
        };
        let len = container_len(i, start)?;
        let body = bytes.get(start..start + len)?;
        if !container_unchanged_after_update(body, is_run(i), card_of(i)?, v_lows, h_lows) {
            return Some(false);
        }
    }

    Some(true)
}

// ---------------------------------------------------------------- CRC32

/// CRC-32 (IEEE 802.3, as in zlib/PNG) of `bytes`, by `crc32fast`
/// (carry-less multiply where the CPU has it). The table-driven version
/// before it was 16% of a load's instructions at 302,000 files.
pub fn crc32(bytes: &[u8]) -> u32 {
    crc32fast::hash(bytes)
}

/// Parallel IEEE CRC-32 for large contiguous buffers (e.g. mapped index
/// verification on load). Combines per-chunk CRCs mathematically via
/// `crc32fast::Hasher::combine`, producing the exact same digest as [`crc32`].
/// Falls back directly to [`crc32`] on small buffers or single-threaded pools.
fn crc32_parallel(bytes: &[u8]) -> u32 {
    use rayon::prelude::*;
    const MIN_CHUNK: usize = 2 * 1024 * 1024;
    let threads = rayon::current_num_threads();
    if bytes.len() < MIN_CHUNK * 2 || threads <= 1 {
        return crc32fast::hash(bytes);
    }
    let chunk_size = (bytes.len() / (threads * 4)).max(MIN_CHUNK);
    let partials: Vec<(u32, u64)> = bytes
        .par_chunks(chunk_size)
        .map(|chunk| (crc32fast::hash(chunk), chunk.len() as u64))
        .collect();
    let mut acc = crc32fast::Hasher::new();
    for (part_crc, part_len) in partials {
        acc.combine(&crc32fast::Hasher::new_with_initial_len(part_crc, part_len));
    }
    acc.finalize()
}

/// A writer that counts bytes and folds them into a CRC as they pass.
struct CrcWriter<W: std::io::Write> {
    inner: W,
    crc: crc32fast::Hasher,
    written: u64,
}

impl<W: std::io::Write> CrcWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            crc: crc32fast::Hasher::new(),
            written: 0,
        }
    }
    fn crc(&self) -> u32 {
        self.crc.clone().finalize()
    }
    /// Hash and write `buf` in 256 KiB chunks, running CRC in userspace *before*
    /// `write_all` so cold file-backed `mmap` pages are faulted in userspace and
    /// hot in L2 cache before entering the kernel's `copy_from_user` loop.
    /// Safe for `write_then_rename` because any `write_all` error aborts the save
    /// and discards the CRC.
    fn write_all_crc_first(&mut self, buf: &[u8]) -> std::io::Result<()> {
        const CHUNK: usize = 256 * 1024;
        for chunk in buf.chunks(CHUNK) {
            self.crc.update(chunk);
            self.inner.write_all(chunk)?;
            self.written += chunk.len() as u64;
        }
        Ok(())
    }
}

impl<W: std::io::Write> std::io::Write for CrcWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.crc.update(&buf[..n]);
        self.written += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Serializable representation of file metadata
#[derive(Clone, Debug, PartialEq)]
pub struct PersistedFileMetadata {
    /// Original file path, stored as raw bytes so a non-UTF-8 name (Latin-1
    /// on Unix) cannot make every checkpoint fail.
    pub path: PathBuf,
    /// File modification time in nanoseconds since the Unix epoch (for the
    /// staleness check; whole seconds missed same-size edits within a second)
    pub mtime: u64,
    /// File size
    pub size: u64,
    /// The base path from config that this file belongs to
    pub source_base_path: Option<String>,
}

/// Complete persisted index state
pub struct PersistedIndex {
    /// Version for forward compatibility
    pub version: u32,
    /// Configuration fingerprint for detecting config changes
    pub config_fingerprint: String,
    /// The indexed base paths from config (for reconciliation)
    pub indexed_paths: Vec<String>,
    /// File metadata for staleness detection
    pub files: Vec<PersistedFileMetadata>,
    /// Posting lists of a loaded index (not part of the metadata section).
    pub trigram_index: PersistedTrigramIndex,
    /// Per-file symbols (by position in `files`), each name stored once.
    /// (Format v14 / magic FCSIDX11: each symbol names its container.)
    pub symbols: PersistedSymbols,
    /// Resolved dependency edges as (from_file_idx, to_file_idx) pairs
    /// where indices are positions in the `files` Vec
    pub dependency_edges: Vec<(u32, u32)>,
    /// Imports that had not resolved when the index was saved, as
    /// (file position, importing path, import strings). Restored so the
    /// edge still appears once the target file is indexed after a reload.
    /// (Format v4 / magic FCSIDX02.)
    pub pending_imports: Vec<(u32, PathBuf, Vec<String>)>,
    /// Interned reference names; `PackedRef::name` indexes this table.
    /// (Format v6 / magic FCSIDX04.)
    pub reference_names: Vec<String>,
    /// Per-file symbol references (parallel to `files`, by position).
    pub references: Vec<Vec<PackedRef>>,
    /// The symbol name dictionary, so a load need not rebuild it (about
    /// 2 s at 302,000 files). `None` when the index had none yet.
    /// (Format v9 / magic FCSIDX06.)
    pub symbol_names: Option<PersistedSymbolNames>,
    /// What the last complete walk saw of each folder, so a restart
    /// re-reads only the folders that changed (`search::dir_stamps`).
    /// `None` when no complete walk has run since the index was built
    /// (a checkpoint, an interrupted build). (Format v10 / magic FCSIDX07.)
    pub dir_stamps: Option<DirStamps>,
    /// Positions in `files` that hold no file: ids removed while the
    /// server ran, kept as empty slots by a checkpoint so every other file
    /// keeps its id and the posting lists can be written and read in place
    /// (`SearchEngine::checkpoint_index`). A load tombstones them. A full
    /// save (`SearchEngine::save_index`) leaves none. (Format v11 / magic
    /// FCSIDX08.)
    pub dead_slots: Vec<u32>,
}

/// Each walked folder's modification time and a fingerprint of its ignore
/// files, plus a fingerprint of the user's global excludes file.
#[derive(Default, Clone, Debug, PartialEq)]
pub struct DirStamps {
    pub global: u64,
    pub dirs: Vec<DirStamp>,
}

#[derive(Default, Clone, Debug, PartialEq)]
pub struct DirStamp {
    pub path: PathBuf,
    /// Nanoseconds since the Unix epoch; 0 means "always re-read".
    pub mtime_ns: u64,
    /// Fingerprint of the folder's ignore files (and `.git`'s presence).
    pub ignores: u64,
    /// Files directly in the folder that the walk found eligible, counting
    /// those it skipped for their size. A restart reads the folder again
    /// when the index holds a different number of files from it: an
    /// eligible file that is not indexed (too large, binary, unreadable)
    /// is not in the load's stat pass, so only a read of its folder sees
    /// it change.
    pub files: u32,
}

/// The symbol name dictionary (`search::engine::symbol_names`), with file
/// positions in place of ids.
#[derive(Default, Clone, Debug, PartialEq)]
pub struct PersistedSymbolNames {
    /// The distinct folded names, each followed by a line break.
    pub text: String,
    /// Where each name starts in `text`.
    pub starts: Vec<u32>,
    /// Name `i`'s files are `files[file_ranges[i]..file_ranges[i + 1]]`.
    pub file_ranges: Vec<u32>,
    pub files: Vec<u32>,
    /// Parallel to `files`: the kinds of symbol the name names there.
    pub kinds: Vec<u8>,
    /// Positions whose symbols the dictionary does not describe (changed
    /// or added after it was built): searched symbol by symbol.
    pub stale: Vec<u32>,
}

/// On-disk layout (all integers little-endian):
///
/// ```text
/// magic[8] version:u32 crc:u32 meta_len:u64 dir_count:u32 bitmaps_len:u64   (36-byte header)
/// META    `PersistedIndex` but the posting lists, in sections (`index::meta`)
/// DIR     dir_count x { trigram[3], pad[1], offset:u64, len:u32 }, sorted by trigram
/// BITMAPS the roaring bitmaps back to back; DIR offsets index this region
/// ```
///
/// `crc` covers META + DIR + BITMAPS. The directory is fixed-width and
/// sorted so it can be binary-searched in place, and bitmaps are read
/// directly out of the mapped file: neither saving nor loading materializes
/// a second copy of the posting lists.
const HEADER_LEN: usize = 8 + 4 + 4 + 8 + 4 + 8;

/// Fixed magic header written before the metadata.
///
/// Validated *before* anything else is decoded so a corrupt, truncated,
/// or foreign file is rejected immediately. The trailing digits are a
/// format version; bump them on any incompatible on-disk change.
const INDEX_MAGIC: &[u8; 8] = b"FCSIDX13";

impl PersistedIndex {
    /// Current persistence format version (bump this when format changes)
    /// 8: trigrams are Unicode simple case folded (`search::fold`).
    /// 9: the symbol name dictionary is saved (`symbol_names`).
    /// 10: folder stamps are saved (`dir_stamps`).
    /// 11: checkpoints keep removed ids as empty slots (`dead_slots`).
    /// 12: folder stamps count each folder's eligible files.
    /// 13: symbols are packed, each name stored once (`symbols`).
    /// 14: each symbol names its container (`PackedSymbol::container`).
    /// 15: integer tables and paths are written as byte blocks
    ///     (`index::pod`), so a load copies each in one go.
    /// 16: the metadata is written by hand in sections (`index::meta`)
    ///     instead of by bincode.
    pub const CURRENT_VERSION: u32 = 16;

    /// Create a new persisted index from the current state
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config_fingerprint: String,
        indexed_paths: Vec<String>,
        files: Vec<PersistedFileMetadata>,
        symbols: PersistedSymbols,
        dependency_edges: Vec<(u32, u32)>,
        pending_imports: Vec<(u32, PathBuf, Vec<String>)>,
        reference_names: Vec<String>,
        references: Vec<Vec<PackedRef>>,
    ) -> Result<Self> {
        Ok(Self {
            version: Self::CURRENT_VERSION,
            config_fingerprint,
            indexed_paths,
            files,
            trigram_index: PersistedTrigramIndex::default(),
            symbols,
            dependency_edges,
            pending_imports,
            reference_names,
            references,
            symbol_names: None,
            dir_stamps: None,
            dead_slots: Vec::new(),
        })
    }

    /// Save the index atomically.
    ///
    /// `trigrams` are the live posting lists (borrowed: nothing is copied
    /// before it is written). Writes to a sibling temp file (with an
    /// exclusive lock), flushes and fsyncs it, then renames over the target,
    /// so a reader holding a shared lock never observes a truncated file and
    /// a crash mid-write leaves the previous index intact.
    pub fn save<'a, T, P>(
        &self,
        path: &Path,
        trigrams: impl IntoIterator<Item = (T, P)>,
    ) -> Result<()>
    where
        T: std::borrow::Borrow<Trigram>,
        P: Into<Posting<'a>>,
    {
        self.save_inner(path, trigrams, false).map(drop)
    }

    /// [`Self::save`], and map the written file's posting lists so the
    /// caller can read them in place from now on. The mapping is made
    /// before the rename, so it is of the file just written whatever
    /// happens to the path later. `None` on Windows, which cannot replace
    /// a mapped file: nothing is mapped there.
    pub fn save_and_map<'a, T, P>(
        &self,
        path: &Path,
        trigrams: impl IntoIterator<Item = (T, P)>,
    ) -> Result<Option<PersistedTrigramIndex>>
    where
        T: std::borrow::Borrow<Trigram>,
        P: Into<Posting<'a>>,
    {
        self.save_inner(path, trigrams, cfg!(not(windows)))
    }

    /// Like [`Self::save_and_map`], taking an already-collected postings vector
    /// directly without allocating a second copy of the directory entries.
    /// When `mapped_region` is `Some(region)`, consecutive `Posting::Bytes`
    /// slices that are adjacent inside `region` are coalesced into a single
    /// zero-copy `write_all` straight to the checksummed file writer.
    pub fn save_and_map_postings<'a>(
        &self,
        path: &Path,
        entries: Vec<(Trigram, Posting<'a>)>,
        mapped_region: Option<&'a [u8]>,
    ) -> Result<Option<PersistedTrigramIndex>> {
        self.save_inner_entries(path, entries, mapped_region, cfg!(not(windows)))
    }

    fn save_inner<'a, T, P>(
        &self,
        path: &Path,
        trigrams: impl IntoIterator<Item = (T, P)>,
        map: bool,
    ) -> Result<Option<PersistedTrigramIndex>>
    where
        T: std::borrow::Borrow<Trigram>,
        P: Into<Posting<'a>>,
    {
        let entries: Vec<(Trigram, Posting<'a>)> = trigrams
            .into_iter()
            .map(|(t, p)| (*t.borrow(), p.into()))
            .collect();
        self.save_inner_entries(path, entries, None, map)
    }

    fn save_inner_entries<'a>(
        &self,
        path: &Path,
        entries: Vec<(Trigram, Posting<'a>)>,
        mapped_region: Option<&'a [u8]>,
        map: bool,
    ) -> Result<Option<PersistedTrigramIndex>> {
        // Saves are serialized process-wide. The watcher's shutdown save, the
        // indexer's final save and periodic checkpoints can all fire at once;
        // letting them race meant two writers sharing a temp file, and the
        // remove-then-rename fallback could delete the index outright.
        let _serialize = SAVE_LOCK.lock().unwrap_or_else(|p| p.into_inner());

        // Create parent directories if needed
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("Failed to create index directory: {}", parent.display())
            })?;
        }

        // Unique per process and per call so a concurrent writer (another
        // process sharing `index_path`) can never truncate our in-flight file.
        let mut tmp_path = temp_prefix(path).into_os_string();
        tmp_path.push(format!(
            "{}.{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let tmp_path = std::path::PathBuf::from(tmp_path);

        let result = self.write_then_rename(path, &tmp_path, entries, mapped_region, map);
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        result
    }

    fn write_then_rename<'a>(
        &self,
        path: &Path,
        tmp_path: &Path,
        mut entries: Vec<(Trigram, Posting<'a>)>,
        mapped_region: Option<&'a [u8]>,
        map: bool,
    ) -> Result<Option<PersistedTrigramIndex>> {
        use std::io::{Seek, SeekFrom, Write};

        let mapped = {
            step(path)?;
            // Readable too: the written file may be mapped below.
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(tmp_path)
                .with_context(|| {
                    format!("Failed to create temp index file: {}", tmp_path.display())
                })?;

            // Acquire exclusive lock for writing
            step(path)?;
            file.lock_exclusive().with_context(|| {
                format!(
                    "Failed to acquire exclusive lock on: {}",
                    tmp_path.display()
                )
            })?;

            // Directory: sorted, with each bitmap's offset in the region.
            // Checkpoints from a mapped base emit all mapped entries already in
            // sorted order followed by only a handful of newly-added heap
            // trigrams; merging that tiny unsorted tail avoids sorting 350k+
            // entries from scratch.
            use rayon::slice::ParallelSliceMut;
            let trigram_ord = |t: &Trigram| {
                let b = t.as_bytes();
                u32::from_be_bytes([0, b[0], b[1], b[2]])
            };
            let mut sorted_prefix = entries.len();
            for i in 1..entries.len() {
                if trigram_ord(&entries[i - 1].0) > trigram_ord(&entries[i].0) {
                    sorted_prefix = i;
                    break;
                }
            }
            if sorted_prefix < entries.len() {
                let tail_len = entries.len() - sorted_prefix;
                if tail_len.saturating_mul(8) < entries.len() {
                    let mut tail = entries.split_off(sorted_prefix);
                    tail.sort_unstable_by_key(|(t, _)| trigram_ord(t));
                    let mut merged = Vec::with_capacity(entries.len() + tail.len());
                    let mut it_a = entries.into_iter().peekable();
                    let mut it_b = tail.into_iter().peekable();
                    while let (Some(a), Some(b)) = (it_a.peek(), it_b.peek()) {
                        if trigram_ord(&a.0) <= trigram_ord(&b.0) {
                            merged.push(it_a.next().unwrap());
                        } else {
                            merged.push(it_b.next().unwrap());
                        }
                    }
                    merged.extend(it_a);
                    merged.extend(it_b);
                    entries = merged;
                } else {
                    entries.par_sort_unstable_by_key(|(t, _)| trigram_ord(t));
                }
            }
            let dir_count = entries.len();
            let err = |what: &str| format!("Failed to write index {what}: {}", tmp_path.display());

            // Header placeholder; the real one is written once the body
            // length and CRC are known.
            let out = SaveFile { file: &file, path };
            (&out)
                .write_all(&[0u8; HEADER_LEN])
                .with_context(|| err("header"))?;

            // The buffer sits in front of the checksum, so the CRC runs
            // over whole buffers: the metadata is written a few bytes at a
            // time, and per write the CRC's set-up cost more than its work
            // (7% of a save's instructions, from B6's slicing-by-8 CRC).
            let mut body = std::io::BufWriter::with_capacity(256 * 1024, CrcWriter::new(&out));
            let meta_len = super::meta::write(self, &mut body).with_context(|| err("metadata"))?;

            // Stream 16-byte directory entries directly from `entries` in a
            // single pass, avoiding a ~5.6 MB `Vec<DirEntry>` allocation and
            // extra pass when `map == false` (normal `save_index`). When
            // `map == true` (`checkpoint_index`), build `dir` and
            // `first_byte_offsets` simultaneously in the same pass.
            let mut dir = Vec::new();
            let mut first_byte_offsets = [0u32; 257];
            let mut offset = 0u64;
            let mut dir_buf = [0u8; 256 * DIR_ENTRY_LEN];
            let mut used = 0usize;
            if map {
                dir.reserve(dir_count);
                let mut fbo_byte = 0usize;
                for (idx, (t, bm)) in entries.iter().enumerate() {
                    let len = bm.serialized_size();
                    if len > u32::MAX as usize {
                        anyhow::bail!("posting list too large");
                    }
                    let len_u32 = len as u32;
                    let tb = t.as_bytes();
                    dir_buf[used] = tb[0];
                    dir_buf[used + 1] = tb[1];
                    dir_buf[used + 2] = tb[2];
                    dir_buf[used + 3] = 0;
                    dir_buf[used + 4..used + 12].copy_from_slice(&offset.to_le_bytes());
                    dir_buf[used + 12..used + 16].copy_from_slice(&len_u32.to_le_bytes());
                    used += DIR_ENTRY_LEN;
                    if used == dir_buf.len() {
                        body.write_all(&dir_buf).with_context(|| err("directory"))?;
                        used = 0;
                    }
                    let b0 = tb[0] as usize;
                    while fbo_byte <= b0 {
                        first_byte_offsets[fbo_byte] = idx as u32;
                        fbo_byte += 1;
                    }
                    dir.push(DirEntry {
                        trigram: *t,
                        offset,
                        len: len_u32,
                    });
                    offset += len as u64;
                }
                let total = dir_count as u32;
                while fbo_byte <= 256 {
                    first_byte_offsets[fbo_byte] = total;
                    fbo_byte += 1;
                }
            } else {
                for (t, bm) in &entries {
                    let len = bm.serialized_size();
                    if len > u32::MAX as usize {
                        anyhow::bail!("posting list too large");
                    }
                    let len_u32 = len as u32;
                    let tb = t.as_bytes();
                    dir_buf[used] = tb[0];
                    dir_buf[used + 1] = tb[1];
                    dir_buf[used + 2] = tb[2];
                    dir_buf[used + 3] = 0;
                    dir_buf[used + 4..used + 12].copy_from_slice(&offset.to_le_bytes());
                    dir_buf[used + 12..used + 16].copy_from_slice(&len_u32.to_le_bytes());
                    used += DIR_ENTRY_LEN;
                    if used == dir_buf.len() {
                        body.write_all(&dir_buf).with_context(|| err("directory"))?;
                        used = 0;
                    }
                    offset += len as u64;
                }
            }
            if used > 0 {
                body.write_all(&dir_buf[..used])
                    .with_context(|| err("directory"))?;
            }
            let bitmaps_len = offset;

            let crc = if let Some(region) = mapped_region.filter(|r| !r.is_empty()) {
                // Flush metadata + directory and coalesce consecutive
                // `Posting::Bytes` slices that lie adjacently inside `region`
                // into single zero-copy writes straight to `CrcWriter`.
                let mut crc_writer = body
                    .into_inner()
                    .map_err(|e| e.into_error())
                    .with_context(|| err("directory"))?;
                const STAGE_FLUSH_BYTES: usize = 256 * 1024;
                let stage_flush = faults::limit(Limit::SaveStage, STAGE_FLUSH_BYTES);
                const DIRECT_RUN_MIN_BYTES: usize = 64 * 1024;
                let direct_run = faults::limit(Limit::SaveDirectRun, DIRECT_RUN_MIN_BYTES);
                let r_start = region.as_ptr() as usize;
                let r_end = r_start + region.len();
                let mut stage: Vec<u8> = Vec::new();
                let mut idx = 0usize;
                while idx < entries.len() {
                    let mapped_span = match &entries[idx].1 {
                        Posting::Bytes(b) => {
                            let b_start = b.as_ptr() as usize;
                            let b_end = b_start.wrapping_add(b.len());
                            if b_start >= r_start && b_end <= r_end && b_start <= b_end {
                                Some((b_start - r_start, b_end - r_start))
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    if let Some((run_start, mut run_end)) = mapped_span {
                        idx += 1;
                        while idx < entries.len() {
                            if let Posting::Bytes(next) = &entries[idx].1 {
                                let n_start = next.as_ptr() as usize;
                                let n_end = n_start.wrapping_add(next.len());
                                if n_start == r_start + run_end
                                    && n_end <= r_end
                                    && n_start <= n_end
                                {
                                    run_end += next.len();
                                    idx += 1;
                                    continue;
                                }
                            }
                            break;
                        }
                        let slice = &region[run_start..run_end];
                        if slice.len() >= direct_run {
                            if !stage.is_empty() {
                                crc_writer
                                    .write_all_crc_first(&stage)
                                    .with_context(|| err("posting lists"))?;
                                stage.clear();
                            }
                            crc_writer
                                .write_all_crc_first(slice)
                                .with_context(|| err("posting lists"))?;
                        } else {
                            if stage.len() + slice.len() > stage_flush && !stage.is_empty() {
                                crc_writer
                                    .write_all_crc_first(&stage)
                                    .with_context(|| err("posting lists"))?;
                                stage.clear();
                            }
                            if stage.capacity() == 0 {
                                stage.reserve(STAGE_FLUSH_BYTES + 64 * 1024);
                            }
                            stage.extend_from_slice(slice);
                        }
                    } else {
                        if stage.len() >= stage_flush {
                            crc_writer
                                .write_all_crc_first(&stage)
                                .with_context(|| err("posting lists"))?;
                            stage.clear();
                        }
                        if stage.capacity() == 0 {
                            stage.reserve(STAGE_FLUSH_BYTES + 64 * 1024);
                        }
                        entries[idx]
                            .1
                            .write_to(&mut stage)
                            .with_context(|| err("posting lists"))?;
                        idx += 1;
                    }
                }
                if !stage.is_empty() {
                    crc_writer
                        .write_all_crc_first(&stage)
                        .with_context(|| err("posting lists"))?;
                }
                drop(stage);
                drop(entries);
                crate::faults::io("save.write", path).with_context(|| err("body"))?;
                crc_writer.crc()
            } else {
                for (_, posting) in &entries {
                    posting
                        .write_to(&mut body)
                        .with_context(|| err("posting lists"))?;
                }
                drop(entries);
                crate::faults::io("save.write", path).with_context(|| err("body"))?;
                let body = body
                    .into_inner()
                    .map_err(|e| e.into_error())
                    .with_context(|| err("body"))?;
                body.crc()
            };

            let mut header = [0u8; HEADER_LEN];
            header[0..8].copy_from_slice(INDEX_MAGIC);
            header[8..12].copy_from_slice(&Self::CURRENT_VERSION.to_le_bytes());
            header[12..16].copy_from_slice(&crc.to_le_bytes());
            header[16..24].copy_from_slice(&meta_len.to_le_bytes());
            header[24..28].copy_from_slice(&(dir_count as u32).to_le_bytes());
            header[28..36].copy_from_slice(&bitmaps_len.to_le_bytes());
            step(path)?;
            (&file)
                .seek(SeekFrom::Start(0))
                .with_context(|| err("header"))?;
            (&out).write_all(&header).with_context(|| err("header"))?;
            step(path)?;
            file.sync_all()
                .with_context(|| format!("Failed to fsync index: {}", tmp_path.display()))?;
            if map {
                step(path)?;
                // SAFETY: as in `load`: fcs replaces index files by rename
                // and never rewrites one in place.
                let mmap = unsafe { memmap2::Mmap::map(&file) }
                    .with_context(|| format!("Failed to map index file: {}", tmp_path.display()))?;
                // A mapping keeps the open file, and with it the lock,
                // alive: release the lock now, or every later load of the
                // index waits for it.
                step(path)?;
                FileExt::unlock(&file)
                    .with_context(|| format!("Failed to unlock: {}", tmp_path.display()))?;
                let region_start = HEADER_LEN + meta_len as usize + dir_count * DIR_ENTRY_LEN;
                Some(PersistedTrigramIndex::from_parts_with_offsets(
                    dir,
                    first_byte_offsets,
                    Some(Arc::new(mmap)),
                    region_start,
                ))
            } else {
                None
            }
            // Exclusive lock released as `file` drops at end of scope.
        };

        // Atomic replace. On Windows, rename onto an existing file can fail
        // (the file is open elsewhere), so the old index is moved aside and
        // the rename tried again; if that fails too the old index is put
        // back. It used to be deleted first, so a second failure left no
        // index at all.
        if let Err(e) = replace(tmp_path, path) {
            if !tmp_path.exists() {
                return Err(anyhow::Error::new(e).context(format!(
                    "Failed to atomically replace index file: {} (temp file {} vanished)",
                    path.display(),
                    tmp_path.display()
                )));
            }
            tracing::debug!(error = %e, "Direct rename failed; retrying with the old index moved aside");
            let aside = tmp_path.with_extension("old");
            if step(path)
                .and_then(|()| std::fs::rename(path, &aside))
                .is_err()
            {
                return Err(anyhow::Error::new(e).context(format!(
                    "Failed to atomically replace index file: {}",
                    path.display()
                )));
            }
            if let Err(e) = replace(tmp_path, path) {
                let _ = std::fs::rename(&aside, path);
                return Err(anyhow::Error::new(e).context(format!(
                    "Failed to atomically replace index file: {}",
                    path.display()
                )));
            }
            let _ = std::fs::remove_file(&aside);
        }
        // Make the rename itself durable: without this a power cut soon
        // after the save could bring back the previous index (never a torn
        // one). Best effort; Windows cannot open a folder this way.
        #[cfg(unix)]
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            if let Ok(d) = std::fs::File::open(dir) {
                let _ = d.sync_all();
            }
        }

        Ok(mapped)
    }

    /// Load an index from a file with shared lock (allows multiple readers).
    ///
    /// The file is memory-mapped and validated (magic, version, section
    /// bounds, CRC) before anything is decoded. The metadata section is
    /// decoded eagerly; posting lists stay in the mapping until
    /// [`Self::restore_trigram_index`] deserializes them.
    pub fn load(path: &Path) -> Result<Self> {
        let file = std::fs::File::open(path)
            .with_context(|| format!("Failed to open index file: {}", path.display()))?;

        // Acquire shared lock for reading (multiple readers allowed)
        file.lock_shared()
            .with_context(|| format!("Failed to acquire shared lock on: {}", path.display()))?;

        let rebuilt = |why: String| {
            anyhow::anyhow!("{why} in {}; the index will be rebuilt.", path.display())
        };

        // Header first, from a plain read: a foreign or truncated file is
        // rejected before it is mapped or anything is allocated for it.
        let mut header = [0u8; HEADER_LEN];
        {
            use std::io::Read;
            let mut r = &file;
            if r.read_exact(&mut header).is_err() {
                return Err(rebuilt(
                    "Index file too short (corrupt or old format)".into(),
                ));
            }
        }
        if header[..8] != *INDEX_MAGIC {
            return Err(rebuilt(
                "Index header mismatch (corrupt or old format)".into(),
            ));
        }
        let u32_at = |i: usize| u32::from_le_bytes(header[i..i + 4].try_into().unwrap());
        let u64_at = |i: usize| u64::from_le_bytes(header[i..i + 8].try_into().unwrap());
        let version = u32_at(8);
        if version != Self::CURRENT_VERSION {
            return Err(rebuilt(format!(
                "Index version mismatch: found {version}, expected {}",
                Self::CURRENT_VERSION
            )));
        }
        let crc = u32_at(12);
        let meta_len = u64_at(16) as usize;
        let dir_count = u32_at(24) as usize;
        let bitmaps_len = u64_at(28) as usize;
        let file_len = file.metadata().map(|m| m.len()).unwrap_or(0) as usize;
        let body_len = meta_len
            .checked_add(dir_count.saturating_mul(DIR_ENTRY_LEN))
            .and_then(|n| n.checked_add(bitmaps_len))
            .unwrap_or(usize::MAX);
        if body_len == usize::MAX || HEADER_LEN + body_len != file_len {
            return Err(rebuilt(
                "Index section lengths do not match the file size".into(),
            ));
        }

        // SAFETY: the file is only ever replaced by rename, never truncated
        // or rewritten in place, so the mapping stays valid for its lifetime.
        let mmap = unsafe { memmap2::Mmap::map(&file) }
            .with_context(|| format!("Failed to map index file: {}", path.display()))?;
        let body = &mmap[HEADER_LEN..];
        if crc32_parallel(body) != crc {
            return Err(rebuilt("Index checksum mismatch".into()));
        }

        let meta_bytes = &body[..meta_len];
        let dir_bytes = &body[meta_len..meta_len + dir_count * DIR_ENTRY_LEN];
        let parse_dir = || -> std::result::Result<(Vec<DirEntry>, [u32; 257]), ()> {
            let mut dir = Vec::with_capacity(dir_count);
            let mut first_byte_offsets = [0u32; 257];
            let mut fbo_byte = 0usize;
            let mut prev_ord = 0u32;
            let mut has_prev = false;
            let bitmaps_len_u64 = bitmaps_len as u64;
            for (idx, rec) in dir_bytes.as_chunks::<DIR_ENTRY_LEN>().0.iter().enumerate() {
                let b0 = rec[0];
                let b1 = rec[1];
                let b2 = rec[2];
                let ord = u32::from_be_bytes([0, b0, b1, b2]);
                let offset = u64::from_le_bytes(rec[4..12].try_into().unwrap());
                let len = u32::from_le_bytes(rec[12..16].try_into().unwrap());
                let end = offset.saturating_add(len as u64);
                if end > bitmaps_len_u64 || (has_prev && prev_ord >= ord) {
                    return Err(());
                }
                prev_ord = ord;
                has_prev = true;
                let b0_idx = b0 as usize;
                while fbo_byte <= b0_idx {
                    first_byte_offsets[fbo_byte] = idx as u32;
                    fbo_byte += 1;
                }
                dir.push(DirEntry {
                    trigram: Trigram::new([b0, b1, b2]),
                    offset,
                    len,
                });
            }
            let total = dir.len() as u32;
            while fbo_byte <= 256 {
                first_byte_offsets[fbo_byte] = total;
                fbo_byte += 1;
            }
            Ok((dir, first_byte_offsets))
        };

        let (meta_res, dir_res) =
            if meta_len >= 512 * 1024 && dir_count >= 16_384 && rayon::current_num_threads() > 1 {
                rayon::join(|| super::meta::read(meta_bytes), parse_dir)
            } else {
                (super::meta::read(meta_bytes), parse_dir())
            };
        let mut index =
            meta_res.map_err(|e| rebuilt(format!("Index metadata is corrupt ({e})")))?;
        if index.version != version {
            return Err(rebuilt(
                "Index version mismatch between header and body".into(),
            ));
        }
        if !index.symbols.validate() {
            return Err(rebuilt("Index symbols are corrupt".into()));
        }
        let (dir, first_byte_offsets) =
            dir_res.map_err(|()| rebuilt("Index trigram directory is corrupt".into()))?;
        index.trigram_index = PersistedTrigramIndex::from_parts_with_offsets(
            dir,
            first_byte_offsets,
            Some(Arc::new(mmap)),
            HEADER_LEN + meta_len + dir_count * DIR_ENTRY_LEN,
        );

        // The mapping outlives `file` and would keep the lock with it (the
        // posting lists stay mapped while the server runs): release it.
        let _ = FileExt::unlock(&file);
        Ok(index)
    }

    /// Try to load an index, returning None on any error (graceful degradation)
    pub fn try_load(path: &Path) -> Option<Self> {
        match Self::load(path) {
            Ok(index) => Some(index),
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "Failed to load persisted index, will rebuild"
                );
                None
            }
        }
    }

    /// Check if the config has changed since the index was built
    pub fn is_config_compatible(&self, current_fingerprint: &str) -> bool {
        self.config_fingerprint == current_fingerprint
    }

    /// Get paths that were in the old config but not in the new config (need removal)
    pub fn paths_to_remove(&self, current_paths: &[String]) -> Vec<String> {
        let current_set: std::collections::HashSet<_> =
            current_paths.iter().map(|p| root_key(p)).collect();
        self.indexed_paths
            .iter()
            .filter(|p| !current_set.contains(&root_key(p)))
            .cloned()
            .collect()
    }

    /// Get paths that are in the new config but weren't in the old config (need indexing)
    pub fn paths_to_add(&self, current_paths: &[String]) -> Vec<String> {
        let indexed_set: std::collections::HashSet<_> =
            self.indexed_paths.iter().map(|p| root_key(p)).collect();
        current_paths
            .iter()
            .filter(|p| !indexed_set.contains(&root_key(p)))
            .cloned()
            .collect()
    }

    /// Deserialize the posting lists straight out of the mapped bitmap
    /// region (in parallel for large indexes) into a live map.
    pub fn restore_trigram_index(&self) -> Result<FxHashMap<Trigram, RoaringBitmap>> {
        let ti = &self.trigram_index;
        if ti.dir.len() < 1024 {
            let mut map = FxHashMap::with_capacity_and_hasher(ti.dir.len(), Default::default());
            for e in &ti.dir {
                let bitmap = RoaringBitmap::deserialize_from(ti.bitmap_bytes(e))
                    .with_context(|| format!("corrupt posting list for {:?}", e.trigram))?;
                map.insert(e.trigram, bitmap);
            }
            return Ok(map);
        }
        Ok(self.restore_posting_lists()?.into_iter().collect())
    }

    /// [`Self::restore_trigram_index`] as a list, in directory order, so a
    /// caller that distributes the lists itself does not hash them twice.
    pub fn restore_posting_lists(&self) -> Result<Vec<(Trigram, RoaringBitmap)>> {
        use rayon::prelude::*;
        let ti = &self.trigram_index;
        if ti.dir.len() < 1024 {
            let mut results = Vec::with_capacity(ti.dir.len());
            for e in &ti.dir {
                let bitmap = RoaringBitmap::deserialize_from(ti.bitmap_bytes(e))
                    .with_context(|| format!("corrupt posting list for {:?}", e.trigram))?;
                results.push((e.trigram, bitmap));
            }
            return Ok(results);
        }
        let results: Result<Vec<_>> = ti
            .dir
            .par_iter()
            .map(|e| {
                let bitmap = RoaringBitmap::deserialize_from(ti.bitmap_bytes(e))
                    .with_context(|| format!("corrupt posting list for {:?}", e.trigram))?;
                Ok((e.trigram, bitmap))
            })
            .collect();
        results
    }
}

/// Get the modification time of a file in seconds since UNIX epoch
pub fn get_mtime(path: &Path) -> Result<u64> {
    let metadata = std::fs::metadata(path)
        .with_context(|| format!("Failed to get metadata for: {}", path.display()))?;
    Ok(mtime_secs_of(&metadata))
}

/// Modification time in nanoseconds since the Unix epoch, as stored in the
/// persisted index (0 if unavailable). Use this on metadata obtained *at read
/// time* so the persisted value describes the content that was actually
/// indexed, not whatever is on disk when the index is saved.
pub fn mtime_secs_of(metadata: &std::fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

/// Check if a file is stale (modified since indexing)
pub fn is_file_stale(path: &Path, stored_mtime: u64, stored_size: u64) -> bool {
    match std::fs::metadata(path) {
        Ok(metadata) => {
            let current_mtime = mtime_secs_of(&metadata);
            let current_size = metadata.len();

            current_mtime != stored_mtime || current_size != stored_size
        }
        Err(_) => true, // File doesn't exist or can't be read
    }
}

/// File classification result after checking staleness
#[derive(Debug)]
pub enum FileStatus {
    Valid,
    Stale,
    Removed,
}

/// Batch check file staleness in parallel for better performance
pub fn batch_check_files(
    files: &[PersistedFileMetadata],
    removed_paths: &[String],
) -> Vec<(usize, FileStatus)> {
    use rayon::prelude::*;

    // Normalize removed paths once for comparison
    let removed_normalized: Vec<String> = removed_paths
        .iter()
        .map(|p| p.replace('\\', "/").to_lowercase())
        .collect();

    files
        .par_iter()
        .enumerate()
        .map(|(idx, file_meta)| {
            // Check if file is from a removed path
            if !removed_normalized.is_empty() {
                if let Some(ref base) = file_meta.source_base_path {
                    let base_normalized = base.replace('\\', "/").to_lowercase();
                    if removed_normalized.contains(&base_normalized) {
                        return (idx, FileStatus::Removed);
                    }
                }
            }

            // One stat answers both "still there?" and "changed?". Only a
            // definite "not there" counts as removed: a permission error, an
            // I/O error or an unmounted share must not wipe the file (and,
            // through the forced save, the whole root) from the index.
            match std::fs::metadata(&file_meta.path) {
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    (idx, FileStatus::Removed)
                }
                Err(e) => {
                    tracing::debug!(
                        path = %file_meta.path.display(),
                        error = %e,
                        "Could not stat indexed file; keeping its entry"
                    );
                    (idx, FileStatus::Valid)
                }
                Ok(meta)
                    if mtime_secs_of(&meta) != file_meta.mtime || meta.len() != file_meta.size =>
                {
                    (idx, FileStatus::Stale)
                }
                Ok(_) => (idx, FileStatus::Valid),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn serialized_contains_matches_decoding() {
        use roaring::RoaringBitmap;
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut shapes: Vec<RoaringBitmap> = vec![
            RoaringBitmap::new(),
            (0..3).collect(),
            (65_530..65_545).collect(),
            (0..200_000).step_by(3).collect(),
            (1_000..90_000).collect(),
            [5u32, 70_000, 140_000, 210_000, 280_000, 350_000]
                .into_iter()
                .collect(),
        ];
        for n in [10usize, 5_000, 60_000] {
            shapes.push((0..n).map(|_| (next() % 400_000) as u32).collect());
        }
        // Run containers, in both header forms (fewer than four
        // containers: no offsets; four or more: offsets).
        for bm in shapes.clone() {
            let mut runs = bm;
            runs.insert_range(66_000..66_500);
            runs.optimize();
            shapes.push(runs);
        }
        let mut few_runs: RoaringBitmap = (10..900).collect();
        few_runs.insert_range(70_000..71_000);
        few_runs.insert(140_001);
        few_runs.optimize();
        shapes.push(few_runs);
        for bm in &shapes {
            let mut bytes = Vec::new();
            bm.serialize_into(&mut bytes).unwrap();
            let mut probes: Vec<u32> = bm.iter().step_by(97).collect();
            probes.extend((0..500).map(|_| (next() % 420_000) as u32));
            probes.extend([0, 1, 65_535, 65_536, 66_499, 66_500, u32::MAX]);
            for v in probes {
                assert_eq!(
                    super::serialized_contains(&bytes, v),
                    Some(bm.contains(v)),
                    "value {v} in a bitmap of {} values",
                    bm.len()
                );
            }
        }
        assert_eq!(super::serialized_contains(&[1, 2, 3], 1), None);
    }

    use super::*;

    #[test]
    fn test_crc32_parallel_matches_serial() {
        for &len in &[0usize, 17, 1024, 4 * 1024 * 1024 + 137, 9 * 1024 * 1024 + 3] {
            let data: Vec<u8> = (0..len)
                .map(|i| ((i.wrapping_mul(2654435761) >> 24) as u8) ^ (i as u8))
                .collect();
            assert_eq!(crc32_parallel(&data), crc32(&data), "len={len}");
        }
    }

    /// The standard CRC-32, the same whether a writer folds the bytes in
    /// in pieces or all at once.
    #[test]
    fn test_crc32_is_standard() {
        use std::io::Write;
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
        let bytewise = |bytes: &[u8]| {
            let mut crc = !0u32;
            for &b in bytes {
                crc ^= b as u32;
                for _ in 0..8 {
                    crc = if crc & 1 != 0 {
                        0xEDB8_8320 ^ (crc >> 1)
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        };
        let data: Vec<u8> = (0..200u32).map(|i| (i * 131 + 7) as u8).collect();
        for len in 0..data.len() {
            let want = bytewise(&data[..len]);
            assert_eq!(crc32(&data[..len]), want, "len {len}");
            for split in [0, 1, 3, 8, 13] {
                let split = split.min(len);
                let mut w = CrcWriter::new(Vec::new());
                w.write_all(&data[..split]).unwrap();
                w.write_all(&data[split..len]).unwrap();
                assert_eq!(w.crc(), want, "len {len} split {split}");
            }
        }
    }

    /// The book's file-format page names the version and magic this code
    /// writes (it said v7 for a release after v8 shipped).
    #[test]
    fn test_format_page_names_current_version() {
        let page = include_str!("../../docs/book/src/reference/index-format.md");
        let magic = std::str::from_utf8(INDEX_MAGIC).unwrap();
        assert!(
            page.contains(&format!(
                "format **v{}**, magic\n`{magic}`",
                PersistedIndex::CURRENT_VERSION
            )),
            "docs/book/src/reference/index-format.md must say format **v{}**, magic `{magic}`",
            PersistedIndex::CURRENT_VERSION
        );
    }

    /// Roadmap 6.1: files written by earlier formats (older magic) are
    /// rejected up front with a clear message, never decoded.
    #[test]
    fn test_load_rejects_older_magic() {
        let temp = tempfile::TempDir::new().unwrap();
        for old_magic in [
            b"FCSIDX01",
            b"FCSIDX02",
            b"FCSIDX03",
            b"FCSIDX04",
            b"FCSIDX10",
            b"FCSIDX11",
            b"FCSIDX12",
        ] {
            let p = temp
                .path()
                .join(format!("{}.bin", String::from_utf8_lossy(old_magic)));
            let mut bytes = old_magic.to_vec();
            bytes.extend_from_slice(&[0u8; 64]);
            std::fs::write(&p, bytes).unwrap();
            let err = match PersistedIndex::load(&p) {
                Ok(_) => panic!("old magic must be rejected"),
                Err(e) => e,
            };
            assert!(err.to_string().contains("rebuilt"), "{err}");
        }
    }

    /// Roadmap 6.1: a non-UTF-8 path no longer makes save fail, and
    /// round-trips exactly; mtimes are nanosecond-precise.
    #[cfg(unix)]
    #[test]
    fn test_non_utf8_path_round_trips_and_nanosecond_mtime() {
        use std::os::unix::ffi::OsStringExt;
        let temp = tempfile::TempDir::new().unwrap();
        let weird = PathBuf::from(std::ffi::OsString::from_vec(b"latin1_\xe9.rs".to_vec()));
        let persisted = PersistedIndex::new(
            "fp".to_string(),
            vec![],
            vec![PersistedFileMetadata {
                path: weird.clone(),
                mtime: 1_700_000_000_123_456_789,
                size: 3,
                source_base_path: None,
            }],
            PersistedSymbols::from_files(&[vec![]]),
            vec![],
            vec![],
            Vec::new(),
            Vec::new(),
        )
        .unwrap();
        let p = temp.path().join("idx.bin");
        persisted
            .save(&p, &FxHashMap::default())
            .expect("non-UTF-8 path must be saveable");
        let loaded = PersistedIndex::load(&p).unwrap();
        assert_eq!(loaded.files[0].path, weird);
        assert_eq!(loaded.files[0].mtime, 1_700_000_000_123_456_789);
    }
    use tempfile::TempDir;

    #[test]
    fn test_persisted_index_save_and_load() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let index_path = temp_dir.path().join("test_index.bin");

        // Create a simple index
        let mut trigram_to_docs: FxHashMap<Trigram, RoaringBitmap> = FxHashMap::default();
        let mut bitmap = RoaringBitmap::new();
        bitmap.insert(0);
        bitmap.insert(1);
        trigram_to_docs.insert(Trigram::new(*b"hel"), bitmap);

        let files = vec![PersistedFileMetadata {
            path: PathBuf::from("/test/file.rs"),
            mtime: 12345,
            size: 100,
            source_base_path: Some("/test".to_string()),
        }];

        let persisted = PersistedIndex::new(
            "test_fingerprint".to_string(),
            vec!["/test".to_string()],
            files,
            PersistedSymbols::default(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .expect("Failed to create persisted index");

        // Save
        persisted
            .save(&index_path, &trigram_to_docs)
            .expect("Failed to save index");

        // Load
        let loaded = PersistedIndex::load(&index_path).expect("Failed to load index");

        assert_eq!(loaded.version, PersistedIndex::CURRENT_VERSION);
        assert_eq!(loaded.files.len(), 1);
        assert_eq!(loaded.files[0].path, PathBuf::from("/test/file.rs"));

        // Restore trigram index
        let restored = loaded
            .restore_trigram_index()
            .expect("Failed to restore trigram index");
        let bitmap = restored
            .get(&Trigram::new(*b"hel"))
            .expect("Trigram not found");
        assert!(bitmap.contains(0));
        assert!(bitmap.contains(1));
    }

    #[test]
    fn test_posting_bytes_reads_each_list_in_place() {
        let temp_dir = TempDir::new().unwrap();
        let index_path = temp_dir.path().join("index.bin");
        let mut trigram_to_docs: FxHashMap<Trigram, RoaringBitmap> = FxHashMap::default();
        for (i, t) in [*b"abc", *b"zzz", *b"hel", *b"aaa"].into_iter().enumerate() {
            trigram_to_docs.insert(Trigram::new(t), (0..=i as u32 * 3).collect());
        }
        let persisted = PersistedIndex::new(
            "fp".to_string(),
            vec!["/test".to_string()],
            Vec::new(),
            PersistedSymbols::default(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .unwrap();
        persisted.save(&index_path, &trigram_to_docs).unwrap();
        let loaded = PersistedIndex::load(&index_path).unwrap();
        for (t, want) in &trigram_to_docs {
            let raw = loaded.trigram_index.posting_bytes(*t).expect("listed");
            assert_eq!(&RoaringBitmap::deserialize_from(raw).unwrap(), want);
        }
        assert!(loaded
            .trigram_index
            .posting_bytes(Trigram::new(*b"abd"))
            .is_none());
    }

    fn sample_index() -> (PersistedIndex, FxHashMap<Trigram, RoaringBitmap>) {
        let mut trigram_to_docs: FxHashMap<Trigram, RoaringBitmap> = FxHashMap::default();
        let mut bitmap = RoaringBitmap::new();
        bitmap.insert(0);
        trigram_to_docs.insert(Trigram::new(*b"hel"), bitmap);
        let idx = PersistedIndex::new(
            "fp".to_string(),
            vec!["/test".to_string()],
            vec![PersistedFileMetadata {
                path: PathBuf::from("/test/file.rs"),
                mtime: 1,
                size: 1,
                source_base_path: Some("/test".to_string()),
            }],
            PersistedSymbols::default(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .expect("create persisted index");
        (idx, trigram_to_docs)
    }

    fn save_sample(path: &Path) {
        let (idx, map) = sample_index();
        idx.save(path, &map).expect("save sample index");
    }

    /// A fixed index used for the golden-file tests: every field populated,
    /// nothing environment-dependent.
    fn golden_index() -> (PersistedIndex, FxHashMap<Trigram, RoaringBitmap>) {
        use crate::symbols::extractor::SymbolType;
        let mut map: FxHashMap<Trigram, RoaringBitmap> = FxHashMap::default();
        map.insert(Trigram::new(*b"fn "), [0u32, 1].into_iter().collect());
        map.insert(Trigram::new(*b"hel"), [0u32].into_iter().collect());
        map.insert(Trigram::new(*b"wor"), (1u32..40).collect());
        let files = vec![
            PersistedFileMetadata {
                path: PathBuf::from("/fixture/src/lib.rs"),
                mtime: 1_700_000_000_000_000_001,
                size: 42,
                source_base_path: Some("/fixture".to_string()),
            },
            PersistedFileMetadata {
                path: PathBuf::from("/fixture/src/main.rs"),
                mtime: 1_700_000_000_000_000_002,
                size: 7,
                source_base_path: Some("/fixture".to_string()),
            },
        ];
        let symbols = PersistedSymbols::from_files(&[
            vec![crate::symbols::Symbol {
                name: "hello".into(),
                symbol_type: SymbolType::Function,
                line: 3,
                column: 3,
                is_definition: true,
                container: Some("greeter".into()),
                span: None,
            }],
            vec![],
        ]);
        let references = vec![
            vec![],
            vec![PackedRef::new(
                0,
                5,
                4,
                crate::symbols::extractor::RefKind::Call,
            )],
        ];
        let idx = PersistedIndex::new(
            "golden-fingerprint".to_string(),
            vec!["/fixture".to_string()],
            files,
            symbols,
            vec![(1, 0)],
            vec![(
                1,
                PathBuf::from("/fixture/src/main.rs"),
                vec!["missing".into()],
            )],
            vec!["hello".to_string()],
            references,
        )
        .unwrap();
        let mut idx = idx;
        idx.symbol_names = Some(golden_symbol_names());
        idx.dir_stamps = Some(golden_dir_stamps());
        idx.dead_slots = vec![5, 9];
        (idx, map)
    }

    fn golden_dir_stamps() -> DirStamps {
        DirStamps {
            global: 7,
            dirs: vec![DirStamp {
                path: PathBuf::from("/golden/src"),
                mtime_ns: 1_700_000_000_000_000_000,
                ignores: 42,
                files: 3,
            }],
        }
    }

    fn golden_symbol_names() -> PersistedSymbolNames {
        PersistedSymbolNames {
            text: "hello\nmain.rs\n".into(),
            starts: vec![0, 6],
            file_ranges: vec![0, 1, 2],
            files: vec![0, 1],
            kinds: vec![1, 4],
            stale: vec![1],
        }
    }

    fn golden_path() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/index-v16.fcsidx")
    }

    /// Roadmap 6.1: the on-disk format is pinned by a committed fixture.
    /// Saving the fixed index must produce the fixture byte for byte; a
    /// format change must bump the version and regenerate the fixture
    /// (`FCS_WRITE_GOLDEN=1 cargo test golden`).
    #[test]
    fn test_golden_fixture_is_bit_identical() {
        let temp = TempDir::new().unwrap();
        let p = temp.path().join("golden.fcsidx");
        let (idx, map) = golden_index();
        idx.save(&p, &map).unwrap();
        let bytes = std::fs::read(&p).unwrap();
        if std::env::var_os("FCS_WRITE_GOLDEN").is_some() {
            std::fs::write(golden_path(), &bytes).unwrap();
        }
        let golden = std::fs::read(golden_path()).expect("fixture tests/fixtures/index-v16.fcsidx");
        assert_eq!(&bytes[..8], INDEX_MAGIC);
        assert!(
            bytes == golden,
            "on-disk format drifted from the fixture (bump the version and regenerate)"
        );
    }

    /// The committed fixture loads with every section intact.
    #[test]
    fn test_golden_fixture_loads() {
        let loaded = PersistedIndex::load(&golden_path()).unwrap();
        assert_eq!(loaded.version, PersistedIndex::CURRENT_VERSION);
        assert_eq!(loaded.config_fingerprint, "golden-fingerprint");
        assert_eq!(loaded.indexed_paths, vec!["/fixture".to_string()]);
        assert_eq!(loaded.files.len(), 2);
        assert_eq!(loaded.files[1].path, PathBuf::from("/fixture/src/main.rs"));
        assert_eq!(loaded.files[0].mtime, 1_700_000_000_000_000_001);
        assert_eq!(loaded.symbols.file(0)[0].name, "hello");
        assert_eq!(
            loaded.symbols.file(0)[0].container.as_deref(),
            Some("greeter")
        );
        assert!(loaded.symbols.file(1).is_empty());
        assert_eq!(loaded.dependency_edges, vec![(1, 0)]);
        assert_eq!(loaded.pending_imports.len(), 1);
        assert_eq!(loaded.reference_names, vec!["hello".to_string()]);
        assert_eq!(loaded.references[1][0].line, 5);
        assert_eq!(loaded.symbol_names, Some(golden_symbol_names()));
        assert_eq!(loaded.dir_stamps, Some(golden_dir_stamps()));
        assert_eq!(loaded.dead_slots, vec![5, 9]);
        let dir = loaded.trigram_index.entries();
        assert_eq!(dir.len(), 3);
        assert!(dir
            .windows(2)
            .all(|w| w[0].trigram.as_bytes() < w[1].trigram.as_bytes()));
        let map = loaded.restore_trigram_index().unwrap();
        assert_eq!(map[&Trigram::new(*b"wor")].len(), 39);
        assert_eq!(
            map[&Trigram::new(*b"fn ")].iter().collect::<Vec<_>>(),
            vec![0, 1]
        );
    }

    /// A flipped byte anywhere in the body fails the checksum; a wrong
    /// section length fails the bounds check; both are reported as rebuild.
    #[test]
    fn test_load_rejects_corruption() {
        let temp = TempDir::new().unwrap();
        let p = temp.path().join("c.fcsidx");
        let good = std::fs::read(golden_path()).unwrap();
        for pos in [HEADER_LEN + 3, good.len() - 2] {
            let mut bad = good.clone();
            bad[pos] ^= 0x55;
            std::fs::write(&p, &bad).unwrap();
            let err = match PersistedIndex::load(&p) {
                Ok(_) => panic!("corrupt body must be rejected"),
                Err(e) => e.to_string(),
            };
            assert!(err.contains("checksum") && err.contains("rebuilt"), "{err}");
        }
        let mut bad = good.clone();
        bad[24] = bad[24].wrapping_add(1); // dir_count
        std::fs::write(&p, &bad).unwrap();
        let err = match PersistedIndex::load(&p) {
            Ok(_) => panic!("bad section length must be rejected"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("section lengths"), "{err}");
    }

    /// A damaged metadata section whose checksum was recomputed (a bug,
    /// or a file edited by hand) is refused by the section reader with a
    /// message naming the section, and never panics, whichever byte is hit.
    #[test]
    fn test_load_rejects_damaged_metadata_with_valid_checksum() {
        let temp = TempDir::new().unwrap();
        let p = temp.path().join("m.fcsidx");
        let good = std::fs::read(golden_path()).unwrap();
        let meta_len = u64::from_le_bytes(good[16..24].try_into().unwrap()) as usize;
        let reseal = |bytes: &mut Vec<u8>| {
            let crc = crc32(&bytes[HEADER_LEN..]);
            bytes[12..16].copy_from_slice(&crc.to_le_bytes());
        };
        // The files count (just after the head section) set absurdly high.
        let mut bad = good.clone();
        let files_at = HEADER_LEN + 4 + 8 + "golden-fingerprint".len() + 8 + 8 + "/fixture".len();
        bad[files_at..files_at + 8].copy_from_slice(&u64::MAX.to_le_bytes());
        reseal(&mut bad);
        std::fs::write(&p, &bad).unwrap();
        let err = match PersistedIndex::load(&p) {
            Ok(_) => panic!("damaged metadata must be rejected"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("metadata is corrupt")
                && err.contains("`files`")
                && err.contains("rebuilt"),
            "{err}"
        );
        // Every byte of the section, flipped.
        for pos in HEADER_LEN..HEADER_LEN + meta_len {
            let mut bad = good.clone();
            bad[pos] ^= 0xff;
            reseal(&mut bad);
            std::fs::write(&p, &bad).unwrap();
            let _ = PersistedIndex::load(&p);
        }
    }

    #[test]
    fn test_load_rejects_truncated_file() {
        let temp_dir = TempDir::new().expect("temp dir");
        let index_path = temp_dir.path().join("index.bin");
        save_sample(&index_path);

        // Truncate the file to a few bytes — header partial / body missing.
        let full = std::fs::read(&index_path).expect("read");
        std::fs::write(&index_path, &full[..3.min(full.len())]).expect("truncate");

        // Must return Err (not panic / abort), and try_load degrades to None.
        assert!(PersistedIndex::load(&index_path).is_err());
        assert!(PersistedIndex::try_load(&index_path).is_none());
    }

    #[test]
    fn test_load_rejects_random_bytes() {
        let temp_dir = TempDir::new().expect("temp dir");
        let index_path = temp_dir.path().join("index.bin");

        // Random/garbage bytes with no valid magic header.
        std::fs::write(&index_path, vec![0xABu8; 4096]).expect("write garbage");

        assert!(PersistedIndex::load(&index_path).is_err());
        assert!(PersistedIndex::try_load(&index_path).is_none());
    }

    #[test]
    fn test_load_rejects_bogus_length_prefix() {
        let temp_dir = TempDir::new().expect("temp dir");
        let index_path = temp_dir.path().join("index.bin");

        // Valid magic header followed by a giant length prefix and nothing else.
        // The byte limit must turn this into an Err rather than a huge allocation.
        let mut bytes = INDEX_MAGIC.to_vec();
        bytes.extend_from_slice(&u64::MAX.to_le_bytes());
        std::fs::write(&index_path, &bytes).expect("write");

        assert!(PersistedIndex::load(&index_path).is_err());
    }

    #[test]
    fn test_save_is_atomic_leaves_previous_on_failure() {
        let temp_dir = TempDir::new().expect("temp dir");
        let index_path = temp_dir.path().join("index.bin");

        // First save succeeds and is loadable.
        save_sample(&index_path);
        assert!(PersistedIndex::load(&index_path).is_ok());

        // A temp file must not be left behind after a successful save.
        assert!(
            leftover_temp_files(temp_dir.path()).is_empty(),
            "temp file should be cleaned up by rename: {:?}",
            leftover_temp_files(temp_dir.path())
        );

        // Re-saving over an existing index works (covers Windows rename-over path).
        save_sample(&index_path);
        assert!(PersistedIndex::load(&index_path).is_ok());
    }

    /// A save killed half way leaves its temp file; the next start removes
    /// it (and only it: other files next to the index stay).
    #[test]
    fn test_stale_temp_files_are_removed() {
        let temp_dir = TempDir::new().expect("temp dir");
        let index_path = temp_dir.path().join("index.bin");
        save_sample(&index_path);
        let dead = temp_dir.path().join("index.bin.tmp.4242.0");
        let aside = temp_dir.path().join("index.bin.tmp.4242.old");
        std::fs::write(&dead, vec![0u8; 1000]).unwrap();
        std::fs::write(&aside, vec![0u8; 24]).unwrap();
        let other = temp_dir.path().join("index.bin.lock");
        std::fs::write(&other, b"").unwrap();
        let other_index = temp_dir.path().join("other.bin.tmp.1.0");
        std::fs::write(&other_index, b"x").unwrap();

        assert_eq!(remove_stale_temp_files(&index_path), (2, 1024));
        assert!(!dead.exists() && !aside.exists());
        assert!(other.exists() && other_index.exists() && index_path.exists());
        assert!(PersistedIndex::load(&index_path).is_ok());
        assert_eq!(remove_stale_temp_files(&index_path), (0, 0));
    }

    fn leftover_temp_files(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().contains(".tmp"))
                    .unwrap_or(false)
            })
            .collect()
    }

    /// Regression: the watcher's shutdown save, the indexer's final save and
    /// checkpoint saves can all run at once. With a shared temp name the
    /// losers truncated each other's file and the rename fallback deleted
    /// the index; now saves are serialized and use unique temp names.
    #[test]
    fn test_concurrent_saves_never_lose_the_index() {
        let temp_dir = TempDir::new().expect("temp dir");
        let index_path = temp_dir.path().join("index.bin");
        save_sample(&index_path);

        let threads: Vec<_> = (0..4)
            .map(|_| {
                let path = index_path.clone();
                std::thread::spawn(move || {
                    for _ in 0..6 {
                        save_sample(&path);
                        assert!(
                            PersistedIndex::load(&path).is_ok(),
                            "index must stay loadable between concurrent saves"
                        );
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().expect("save thread panicked");
        }

        assert!(
            index_path.exists(),
            "index file was deleted by a racing save"
        );
        assert!(PersistedIndex::load(&index_path).is_ok());
        assert!(
            leftover_temp_files(temp_dir.path()).is_empty(),
            "no temp files may remain after concurrent saves: {:?}",
            leftover_temp_files(temp_dir.path())
        );
    }

    /// A root spelled differently but naming the same directory (a symlinked
    /// temp dir on macOS, a short name on Windows, `./sub` on any OS) is the
    /// same root, not one to remove and one to add.
    #[test]
    fn test_root_reconciliation_compares_canonical_paths() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let spelled = temp.path().join(".").join("root");
        let (mut idx, _) = sample_index();
        idx.indexed_paths = vec![root.to_string_lossy().to_string()];
        let current = vec![spelled.to_string_lossy().to_string()];
        assert!(idx.paths_to_remove(&current).is_empty());
        assert!(idx.paths_to_add(&current).is_empty());
        let gone = vec![temp.path().join("other").to_string_lossy().to_string()];
        assert_eq!(idx.paths_to_remove(&gone).len(), 1);
        assert_eq!(idx.paths_to_add(&gone).len(), 1);
    }

    #[test]
    fn test_is_file_stale() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let file_path = temp_dir.path().join("test.txt");
        std::fs::write(&file_path, "hello").expect("Failed to write file");

        let mtime = get_mtime(&file_path).expect("Failed to get mtime");
        let size = std::fs::metadata(&file_path)
            .expect("Failed to get metadata")
            .len();

        // File should not be stale
        assert!(!is_file_stale(&file_path, mtime, size));

        // Different size should be stale
        assert!(is_file_stale(&file_path, mtime, size + 1));

        // Non-existent file should be stale
        assert!(is_file_stale(
            &temp_dir.path().join("nonexistent.txt"),
            0,
            0
        ));
    }
}

#[cfg(all(test, unix))]
mod stat_error_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Only a definite "not found" marks a file removed; a permission error
    /// (or an unmounted share) keeps the entry, so a bad boot cannot wipe a
    /// whole root from the checkpoint.
    #[test]
    fn test_unreadable_directory_does_not_remove_files() {
        let temp = tempfile::TempDir::new().unwrap();
        let locked = temp.path().join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        let file = locked.join("a.rs");
        std::fs::write(&file, "fn a() {}").unwrap();
        let mtime = get_mtime(&file).unwrap();
        let files = vec![
            PersistedFileMetadata {
                path: file.clone(),
                mtime,
                size: 9,
                source_base_path: None,
            },
            PersistedFileMetadata {
                path: temp.path().join("gone.rs"),
                mtime,
                size: 1,
                source_base_path: None,
            },
        ];

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let statuses = batch_check_files(&files, &[]);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Root can stat anything; the assertion is only meaningful otherwise.
        let is_root = std::fs::metadata(&file).is_ok() && unsafe_is_root();
        if !is_root {
            assert!(
                matches!(statuses[0].1, FileStatus::Valid),
                "{:?}",
                statuses[0].1
            );
        }
        assert!(matches!(statuses[1].1, FileStatus::Removed));
    }

    fn unsafe_is_root() -> bool {
        std::fs::read_to_string("/proc/self/status")
            .map(|s| s.lines().any(|l| l.starts_with("Uid:\t0\t")))
            .unwrap_or(false)
    }

    #[test]
    fn test_serialized_is_disjoint_grouped_matches_roaring() {
        use roaring::RoaringBitmap;

        let mut bitmaps: Vec<RoaringBitmap> = Vec::new();
        // Empty
        bitmaps.push(RoaringBitmap::new());
        // Single element
        let mut b = RoaringBitmap::new();
        b.insert(42);
        bitmaps.push(b);
        // Array container across multiple high keys
        let mut b = RoaringBitmap::new();
        for x in [0u32, 7, 1000, 65_536, 65_540, 131_072 + 5] {
            b.insert(x);
        }
        bitmaps.push(b);
        // Dense bitmap container (> 4096 even numbers -> stays bitmap, not run)
        let mut b = RoaringBitmap::new();
        for i in 0..6000u32 {
            b.insert(i * 2);
        }
        b.optimize();
        bitmaps.push(b);
        // Run container (contiguous ranges)
        let mut b = RoaringBitmap::new();
        b.insert_range(100..500);
        b.insert_range(70_000..75_000);
        b.optimize();
        bitmaps.push(b);

        let probes: &[&[(u16, &[u16])]] = &[
            &[],
            &[(0, &[1, 3, 5])],
            &[(0, &[42])],
            &[(0, &[200])],
            &[(0, &[12_000])],
            &[(1, &[0, 4])],
            &[(1, &[5000])],
            &[(2, &[5])],
            &[(0, &[1, 99]), (1, &[4464])],
        ];

        for bm in &bitmaps {
            let mut bytes = Vec::new();
            bm.serialize_into(&mut bytes).unwrap();
            for &groups in probes {
                let mut probe_bm = RoaringBitmap::new();
                for &(hi, los) in groups {
                    for &lo in los {
                        probe_bm.insert(((hi as u32) << 16) | (lo as u32));
                    }
                }
                let grouped: Vec<(u16, Vec<u16>)> =
                    groups.iter().map(|&(hi, los)| (hi, los.to_vec())).collect();
                let expected = bm.is_disjoint(&probe_bm);
                let got = super::serialized_is_disjoint_grouped(&bytes, &grouped).unwrap();
                assert_eq!(got, expected, "mismatch for groups={groups:?}");
            }
        }
    }

    #[test]
    fn test_serialized_unchanged_after_update_matches_roaring() {
        use roaring::RoaringBitmap;

        let mut bases: Vec<RoaringBitmap> = Vec::new();
        bases.push(RoaringBitmap::new());
        let mut small = RoaringBitmap::new();
        for x in [1u32, 5, 17, 42] {
            small.insert(x);
        }
        bases.push(small);
        let mut multi = RoaringBitmap::new();
        for x in [0u32, 7, 1000, 65_536, 65_540, 131_072 + 5] {
            multi.insert(x);
        }
        bases.push(multi);
        let mut dense = RoaringBitmap::new();
        for i in 0..5000u32 {
            dense.insert(i * 2);
        }
        dense.optimize();
        bases.push(dense);
        let mut runs = RoaringBitmap::new();
        runs.insert_range(100..500);
        runs.insert_range(70_000..75_000);
        runs.optimize();
        bases.push(runs);

        let voids: &[&[u32]] = &[
            &[],
            &[5],
            &[5, 999],
            &[100, 250, 70_010],
            &[2, 65_536, 131_072 + 5],
        ];
        let heaps: &[&[u32]] = &[
            &[],
            &[5],
            &[5, 42],
            &[5, 999],
            &[100, 250, 70_010],
            &[100, 70_010],
            &[65_536, 131_072 + 5],
        ];

        for base in &bases {
            let mut bytes = Vec::new();
            base.serialize_into(&mut bytes).unwrap();
            for &v_ids in voids {
                let mut void_bm = RoaringBitmap::new();
                for &id in v_ids {
                    void_bm.insert(id);
                }
                let mut groups: Vec<(u16, Vec<u16>)> = Vec::new();
                for id in void_bm.iter() {
                    let hi = (id >> 16) as u16;
                    let lo = id as u16;
                    match groups.last_mut() {
                        Some((h, lows)) if *h == hi => lows.push(lo),
                        _ => groups.push((hi, vec![lo])),
                    }
                }
                for &h_ids in heaps {
                    let mut heap_bm = RoaringBitmap::new();
                    for &id in h_ids {
                        heap_bm.insert(id);
                    }
                    let updated = (base - &void_bm) | &heap_bm;
                    let expected = updated == *base;
                    let got = super::serialized_unchanged_after_update(&bytes, &groups, &heap_bm)
                        .unwrap();
                    assert_eq!(got, expected, "mismatch for void={v_ids:?}, heap={h_ids:?}");
                }
            }
            // Heap exceeding MAX_STACK_HEAP returns None so caller falls back.
            let mut big_heap = RoaringBitmap::new();
            for id in 0..70u32 {
                big_heap.insert(id);
            }
            assert_eq!(
                super::serialized_unchanged_after_update(&bytes, &[], &big_heap),
                None
            );
        }
    }

    #[test]
    fn posting_inline_matches_roaring_serialization() {
        let cases: &[&[u32]] = &[
            &[],
            &[0],
            &[42],
            &[65_535],
            &[65_536],
            &[1, 500],
            &[5, 65_536],
            &[1, 100, 65_535],
            &[1, 100, 65_536],
            &[1, 65_536, 65_537],
            &[1, 65_536, 131_072 + 9],
        ];
        for &ids in cases {
            let mut bm = RoaringBitmap::new();
            for &id in ids {
                bm.insert(id);
            }
            let mut expected = Vec::new();
            bm.serialize_into(&mut expected).unwrap();

            let mut arr = [0u32; 3];
            arr[..ids.len()].copy_from_slice(ids);
            let posting = super::Posting::Inline {
                ids: arr,
                len: ids.len() as u8,
            };
            assert_eq!(
                posting.serialized_size(),
                expected.len(),
                "serialized_size mismatch for {ids:?}"
            );
            let mut got = Vec::new();
            posting.write_to(&mut got).unwrap();
            assert_eq!(got, expected, "wire bytes mismatch for {ids:?}");
            let decoded = RoaringBitmap::deserialize_from(&got[..]).unwrap();
            assert_eq!(decoded, bm);
        }
    }

    #[test]
    fn test_save_and_map_postings_coalesced_and_unsorted_tail_bit_identical() {
        let dir = tempfile::TempDir::new().unwrap();
        let base_path = dir.path().join("base.idx");
        let fast_path = dir.path().join("fast.idx");
        let ref_path = dir.path().join("ref.idx");

        let meta = super::PersistedIndex::new(
            "fp".to_string(),
            vec![],
            vec![],
            crate::symbols::PersistedSymbols::default(),
            vec![],
            vec![],
            vec![],
            vec![],
        )
        .unwrap();

        // Build ~600 sorted base trigrams whose combined bitmap payload exceeds
        // 8 KiB. Both the direct-write and the staged path run only with
        // smaller limits: see `tests/lifecycle_model.rs`, `small_limits`.
        let mut base_entries: Vec<(Trigram, RoaringBitmap)> = Vec::new();
        for i in 0u32..600 {
            let b0 = b'a' + ((i / 25) % 25) as u8;
            let b1 = b'a' + (i % 25) as u8;
            let t = Trigram::new([b0, b1, b'0']);
            let mut bm = RoaringBitmap::new();
            for j in 0..20u32 {
                bm.insert(i * 3 + j);
            }
            base_entries.push((t, bm));
        }

        let Some(mapped) = meta
            .save_and_map(&base_path, base_entries.iter().map(|(t, bm)| (*t, bm)))
            .unwrap()
        else {
            return;
        };

        // Construct a mixed save:
        // - long contiguous run of mapped `Posting::Bytes`
        // - modified `Posting::List` in the middle
        // - short contiguous run of mapped `Posting::Bytes`
        // - non-mapped `Posting::Bytes` slice (different buffer)
        // - `Posting::Inline` entry
        // - small unsorted tail of brand-new trigrams
        let region = mapped.region_bytes();
        let mut owned_copy_410 = Vec::new();
        mapped
            .decode(&mapped.entries()[410])
            .serialize_into(&mut owned_copy_410)
            .unwrap();
        let mut fast_postings: Vec<(Trigram, super::Posting<'_>)> = Vec::new();
        let mut ref_postings: Vec<(Trigram, RoaringBitmap)> = Vec::new();

        for (idx, e) in mapped.entries().iter().enumerate() {
            if idx == 400 {
                let mut bm = mapped.decode(e);
                bm.insert(99_999);
                ref_postings.push((e.trigram, bm.clone()));
                fast_postings.push((e.trigram, super::Posting::from(bm)));
            } else if idx == 410 {
                ref_postings.push((e.trigram, mapped.decode(e)));
                fast_postings.push((e.trigram, super::Posting::Bytes(&owned_copy_410)));
            } else if idx == 415 {
                let mut bm = RoaringBitmap::new();
                bm.insert(7);
                bm.insert(70_000);
                ref_postings.push((e.trigram, bm));
                fast_postings.push((
                    e.trigram,
                    super::Posting::Inline {
                        ids: [7, 70_000, 0],
                        len: 2,
                    },
                ));
            } else {
                let bytes = &region[e.offset as usize..e.offset as usize + e.len as usize];
                ref_postings.push((e.trigram, mapped.decode(e)));
                fast_postings.push((e.trigram, super::Posting::Bytes(bytes)));
            }
        }
        // Small unsorted tail (exercises the O(N) tail-merge path in write_then_rename)
        for &(t, id) in &[
            (Trigram::new(*b"zz9"), 500u32),
            (Trigram::new(*b"aa1"), 501u32),
            (Trigram::new(*b"mm5"), 502u32),
        ] {
            let mut bm = RoaringBitmap::new();
            bm.insert(id);
            ref_postings.push((t, bm));
            fast_postings.push((
                t,
                super::Posting::Inline {
                    ids: [id, 0, 0],
                    len: 1,
                },
            ));
        }

        meta.save_and_map_postings(&fast_path, fast_postings, Some(region))
            .unwrap();
        meta.save(&ref_path, ref_postings.iter().map(|(t, bm)| (*t, bm)))
            .unwrap();

        let fast_bytes = std::fs::read(&fast_path).unwrap();
        let ref_bytes = std::fs::read(&ref_path).unwrap();
        assert_eq!(
            fast_bytes, ref_bytes,
            "coalesced mapped save must be bit-identical to standard save"
        );
    }
}
