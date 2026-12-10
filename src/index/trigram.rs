use roaring::RoaringBitmap;
use rustc_hash::{FxHashMap, FxHashSet};
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use super::persistence::{DirEntry, PersistedTrigramIndex, Posting};

/// Maximum initial capacity for trigram sets.
/// Limits memory pre-allocation for very large files.
const MAX_INITIAL_TRIGRAM_CAPACITY: usize = 1024;

/// A trigram is a sequence of 3 characters
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Trigram([u8; 3]);

impl std::hash::Hash for Trigram {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u32(self.as_u32());
    }
}

impl Trigram {
    #[inline]
    pub fn new(bytes: [u8; 3]) -> Self {
        Trigram(bytes)
    }

    /// Get the underlying bytes
    #[inline]
    pub fn as_bytes(&self) -> [u8; 3] {
        self.0
    }

    /// Pack the 3 bytes into the low 24 bits of a `u32`.
    #[inline]
    pub(crate) fn as_u32(&self) -> u32 {
        u32::from_le_bytes([self.0[0], self.0[1], self.0[2], 0])
    }
}

/// Extract trigrams from text
pub fn extract_trigrams(text: &str) -> Vec<Trigram> {
    let bytes = text.as_bytes();
    let len = bytes.len().saturating_sub(2);
    let mut trigrams = Vec::with_capacity(len);

    for i in 0..len {
        // Direct construction is safe since we know we have at least 3 bytes
        trigrams.push(Trigram([bytes[i], bytes[i + 1], bytes[i + 2]]));
    }

    trigrams
}

/// Extract unique trigrams from text directly into a FxHashSet.
/// More efficient than extracting to Vec and then deduplicating.
#[inline]
pub fn extract_unique_trigrams(text: &str) -> FxHashSet<Trigram> {
    let unique = extract_unique_trigrams_vec(text);
    let mut set = FxHashSet::with_capacity_and_hasher(unique.len(), Default::default());
    set.extend(unique);
    set
}

/// Extract unique trigrams from `text` into a `Vec` (without constructing a hash set).
#[inline]
pub fn extract_unique_trigrams_vec(text: &str) -> Vec<Trigram> {
    let bytes = text.as_bytes();
    let all_ascii = crate::index::lazy_file_store::is_ascii_fast(bytes);
    unique_trigrams_vec_slices(&[(bytes, false)], all_ascii)
}

/// Unique trigrams of `text` **case-folded the way the index expects**
/// (`search::fold::fold_str`, Unicode simple case folding), without
/// materializing a folded copy of the whole buffer when the text is ASCII
/// (the overwhelmingly common case: the fold happens per byte during
/// extraction). Non-ASCII text goes through `fold_str` so it matches the
/// query side exactly.
pub fn extract_unique_trigrams_lowercase(text: &str) -> FxHashSet<Trigram> {
    let unique = extract_unique_trigrams_lowercase_vec(&[text]);
    let mut set = FxHashSet::with_capacity_and_hasher(unique.len(), Default::default());
    set.extend(unique);
    set
}

/// Unique case-folded trigrams for a `(stem, content)` pair when the caller
/// already verified whether `content` is pure ASCII (avoids re-scanning
/// `content` during indexing).
#[inline]
pub(crate) fn extract_unique_trigrams_lowercase_pair(
    stem: &str,
    content: &str,
    content_is_ascii: bool,
) -> Vec<Trigram> {
    let stem_ascii =
        stem.len() < 3 || crate::index::lazy_file_store::is_ascii_fast(stem.as_bytes());
    if stem_ascii && content_is_ascii {
        return unique_trigrams_vec_slices(
            &[(stem.as_bytes(), true), (content.as_bytes(), true)],
            true,
        );
    }
    let stem_folded = if stem.len() < 3 || stem_ascii {
        Cow::Borrowed(stem)
    } else {
        crate::search::fold::fold_str(stem)
    };
    let content_folded = if content.len() < 3 || content_is_ascii {
        Cow::Borrowed(content)
    } else {
        crate::search::fold::fold_str(content)
    };
    let all_ascii = (stem.len() < 3 || stem_ascii) && (content.len() < 3 || content_is_ascii);
    unique_trigrams_vec_slices(
        &[
            (stem_folded.as_bytes(), stem_ascii),
            (content_folded.as_bytes(), content_is_ascii),
        ],
        all_ascii,
    )
}

/// Unique case-folded trigrams across one or more texts (e.g. filename stem
/// and file content) deduplicated in a single bitset pass, returned directly
/// as a dense `Vec` without allocating an intermediate `FxHashSet`.
pub fn extract_unique_trigrams_lowercase_vec(texts: &[&str]) -> Vec<Trigram> {
    match texts {
        [] => Vec::new(),
        [t] => {
            if t.len() < 3 {
                return Vec::new();
            }
            if crate::index::lazy_file_store::is_ascii_fast(t.as_bytes()) {
                unique_trigrams_vec_slices(&[(t.as_bytes(), true)], true)
            } else {
                let folded = crate::search::fold::fold_str(t);
                unique_trigrams_vec_slices(&[(folded.as_bytes(), false)], false)
            }
        }
        [a, b] => {
            let b_ascii = b.len() < 3 || crate::index::lazy_file_store::is_ascii_fast(b.as_bytes());
            extract_unique_trigrams_lowercase_pair(a, b, b_ascii)
        }
        _ => {
            let mut owned: Vec<(Cow<'_, str>, bool)> = Vec::with_capacity(texts.len());
            let mut all_ascii = true;
            for &t in texts {
                if t.len() < 3 {
                    continue;
                }
                if crate::index::lazy_file_store::is_ascii_fast(t.as_bytes()) {
                    owned.push((Cow::Borrowed(t), true));
                } else {
                    all_ascii = false;
                    owned.push((crate::search::fold::fold_str(t), false));
                }
            }
            let slices: Vec<(&[u8], bool)> = owned
                .iter()
                .map(|(cow, ascii)| (cow.as_bytes(), *ascii))
                .collect();
            unique_trigrams_vec_slices(&slices, all_ascii)
        }
    }
}

/// ASCII lowercase lookup table: 1 `movzx` instead of range-check + conditional add.
const ASCII_LOWER: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        t[i] = if i >= b'A' as usize && i <= b'Z' as usize {
            (i as u8) | 0x20
        } else {
            i as u8
        };
        i += 1;
    }
    t
};

const ASCII_BITSET_WORDS: usize = (1usize << 21) / 64;
const BITSET_WORDS: usize = (1usize << 24) / 64;

// 2^21 bits (256 KiB) per thread for pure-ASCII inputs (7 bits per byte):
// fits inside L2 cache, avoiding L2/L3 random-access misses on every byte.
// 2^24 bits (2 MiB) per thread is only touched for non-ASCII inputs.
thread_local! {
    static ASCII_TRIGRAM_BITSET: std::cell::RefCell<Box<[u64; ASCII_BITSET_WORDS]>> =
        std::cell::RefCell::new(vec![0u64; ASCII_BITSET_WORDS].into_boxed_slice().try_into().unwrap());
    static TRIGRAM_BITSET: std::cell::RefCell<Box<[u64; BITSET_WORDS]>> =
        std::cell::RefCell::new(vec![0u64; BITSET_WORDS].into_boxed_slice().try_into().unwrap());
}

#[cold]
#[inline(never)]
fn push_trigram_cold(unique: &mut Vec<Trigram>, t: Trigram) {
    unique.push(t);
}

#[inline(always)]
fn push_trigram_fast(unique: &mut Vec<Trigram>, t: Trigram) {
    let len = unique.len();
    if len < unique.capacity() {
        // SAFETY: `len < unique.capacity()`.
        unsafe {
            unique.as_mut_ptr().add(len).write(t);
            unique.set_len(len + 1);
        }
    } else {
        push_trigram_cold(unique, t);
    }
}

#[inline(never)]
fn scan_ascii_trigrams_fold(
    bytes: &[u8],
    bits: &mut [u64; ASCII_BITSET_WORDS],
    unique: &mut Vec<Trigram>,
) {
    if bytes.len() < 3 {
        return;
    }
    let tbl = &ASCII_LOWER;
    let b0 = tbl[bytes[0] as usize] as usize;
    let b1 = tbl[bytes[1] as usize] as usize;
    let mut key = (b0 << 7) | b1;
    let mut p = bytes.as_ptr();
    // SAFETY: `bytes.len() >= 3`.
    let end = unsafe { p.add(bytes.len()) };
    p = unsafe { p.add(2) };
    let bits_ptr = bits.as_mut_ptr();
    while p < end {
        // SAFETY: `p < end`, all bytes `< 128`, so `key <= 0x1F_FFFF` and `word < ASCII_BITSET_WORDS`.
        unsafe {
            let b2 = *tbl.get_unchecked(*p as usize) as usize;
            p = p.add(1);
            key = ((key << 7) & 0x1F_FF80) | b2;
            let word = key >> 6;
            let slot = bits_ptr.add(word);
            let old = *slot;
            if (old >> (b2 & 63)) & 1 == 0 {
                *slot = old | (1u64 << (b2 & 63));
                push_trigram_fast(
                    unique,
                    Trigram([(key >> 14) as u8, ((key >> 7) & 0x7F) as u8, b2 as u8]),
                );
            }
        }
    }
}

#[inline(never)]
fn scan_ascii_trigrams_raw(
    bytes: &[u8],
    bits: &mut [u64; ASCII_BITSET_WORDS],
    unique: &mut Vec<Trigram>,
) {
    if bytes.len() < 3 {
        return;
    }
    let mut key = ((bytes[0] as usize) << 7) | (bytes[1] as usize);
    let mut p = bytes.as_ptr();
    // SAFETY: `bytes.len() >= 3`.
    let end = unsafe { p.add(bytes.len()) };
    p = unsafe { p.add(2) };
    let bits_ptr = bits.as_mut_ptr();
    while p < end {
        // SAFETY: `p < end`, all bytes `< 128`, so `key <= 0x1F_FFFF` and `word < ASCII_BITSET_WORDS`.
        unsafe {
            let b2 = *p as usize;
            p = p.add(1);
            key = ((key << 7) & 0x1F_FF80) | b2;
            let word = key >> 6;
            let slot = bits_ptr.add(word);
            let old = *slot;
            if (old >> (b2 & 63)) & 1 == 0 {
                *slot = old | (1u64 << (b2 & 63));
                push_trigram_fast(
                    unique,
                    Trigram([(key >> 14) as u8, ((key >> 7) & 0x7F) as u8, b2 as u8]),
                );
            }
        }
    }
}

#[inline]
fn unique_trigrams_vec_slices(slices: &[(&[u8], bool)], all_ascii: bool) -> Vec<Trigram> {
    let total_len: usize = slices.iter().map(|(b, _)| b.len().saturating_sub(2)).sum();
    if total_len == 0 {
        return Vec::new();
    }
    // Small inputs (e.g., search queries and tiny files): avoid touching cold
    // pages of the thread-local bitset.
    if total_len <= 32 {
        let mut unique = Vec::with_capacity(total_len);
        for &(bytes, ascii_fold) in slices {
            if bytes.len() < 3 {
                continue;
            }
            if ascii_fold {
                let mut b0 = ASCII_LOWER[bytes[0] as usize];
                let mut b1 = ASCII_LOWER[bytes[1] as usize];
                for &raw in &bytes[2..] {
                    let b2 = ASCII_LOWER[raw as usize];
                    let t = Trigram([b0, b1, b2]);
                    if !unique.contains(&t) {
                        unique.push(t);
                    }
                    b0 = b1;
                    b1 = b2;
                }
            } else {
                let mut b0 = bytes[0];
                let mut b1 = bytes[1];
                for &b2 in &bytes[2..] {
                    let t = Trigram([b0, b1, b2]);
                    if !unique.contains(&t) {
                        unique.push(t);
                    }
                    b0 = b1;
                    b1 = b2;
                }
            }
        }
        return unique;
    }
    if all_ascii {
        return ASCII_TRIGRAM_BITSET.with(|cell| {
            let mut bits = cell.borrow_mut();
            let bits: &mut [u64; ASCII_BITSET_WORDS] = &mut bits;
            let mut unique: Vec<Trigram> =
                Vec::with_capacity(total_len.min(MAX_INITIAL_TRIGRAM_CAPACITY));
            for &(bytes, ascii_fold) in slices {
                if ascii_fold {
                    scan_ascii_trigrams_fold(bytes, bits, &mut unique);
                } else {
                    scan_ascii_trigrams_raw(bytes, bits, &mut unique);
                }
            }
            // Zero every touched 64-bit word directly (all bits in `bits` start
            // at 0, so clearing the whole word avoids read-modify-write + shifts).
            for t in &unique {
                let word =
                    (((t.0[0] as usize) << 14) | ((t.0[1] as usize) << 7) | (t.0[2] as usize)) >> 6;
                // SAFETY: `all_ascii` guarantees bytes `< 128`, so `word < ASCII_BITSET_WORDS`.
                unsafe {
                    *bits.get_unchecked_mut(word) = 0;
                }
            }
            unique
        });
    }
    TRIGRAM_BITSET.with(|cell| {
        let mut bits = cell.borrow_mut();
        let bits: &mut [u64; BITSET_WORDS] = &mut bits;
        let mut unique: Vec<Trigram> =
            Vec::with_capacity(total_len.min(MAX_INITIAL_TRIGRAM_CAPACITY));
        for &(bytes, ascii_fold) in slices {
            if ascii_fold {
                scan_bytes_trigrams_fold(bytes, bits, &mut unique);
            } else {
                scan_bytes_trigrams_raw(bytes, bits, &mut unique);
            }
        }
        // Reset only touched words.
        for t in &unique {
            let word =
                (((t.0[0] as usize) << 16) | ((t.0[1] as usize) << 8) | (t.0[2] as usize)) >> 6;
            // SAFETY: 24-bit key, so `word < BITSET_WORDS`.
            unsafe {
                *bits.get_unchecked_mut(word) = 0;
            }
        }
        unique
    })
}

#[inline(never)]
fn scan_bytes_trigrams_fold(
    bytes: &[u8],
    bits: &mut [u64; BITSET_WORDS],
    unique: &mut Vec<Trigram>,
) {
    if bytes.len() < 3 {
        return;
    }
    let tbl = &ASCII_LOWER;
    let b0 = tbl[bytes[0] as usize] as usize;
    let b1 = tbl[bytes[1] as usize] as usize;
    let mut key = (b0 << 8) | b1;
    let mut p = bytes.as_ptr();
    // SAFETY: `bytes.len() >= 3`.
    let end = unsafe { p.add(bytes.len()) };
    p = unsafe { p.add(2) };
    let bits_ptr = bits.as_mut_ptr();
    while p < end {
        // SAFETY: `p < end`, `key <= 0xFF_FFFF`, so `word < BITSET_WORDS`.
        unsafe {
            let b2 = *tbl.get_unchecked(*p as usize) as usize;
            p = p.add(1);
            key = ((key << 8) & 0xFF_FF00) | b2;
            let word = key >> 6;
            let slot = bits_ptr.add(word);
            let old = *slot;
            if (old >> (b2 & 63)) & 1 == 0 {
                *slot = old | (1u64 << (b2 & 63));
                push_trigram_fast(
                    unique,
                    Trigram([(key >> 16) as u8, (key >> 8) as u8, b2 as u8]),
                );
            }
        }
    }
}

#[inline(never)]
fn scan_bytes_trigrams_raw(
    bytes: &[u8],
    bits: &mut [u64; BITSET_WORDS],
    unique: &mut Vec<Trigram>,
) {
    if bytes.len() < 3 {
        return;
    }
    let mut key = ((bytes[0] as usize) << 8) | (bytes[1] as usize);
    let mut p = bytes.as_ptr();
    // SAFETY: `bytes.len() >= 3`.
    let end = unsafe { p.add(bytes.len()) };
    p = unsafe { p.add(2) };
    let bits_ptr = bits.as_mut_ptr();
    while p < end {
        // SAFETY: `p < end`, `key <= 0xFF_FFFF`, so `word < BITSET_WORDS`.
        unsafe {
            let b2 = *p as usize;
            p = p.add(1);
            key = ((key << 8) & 0xFF_FF00) | b2;
            let word = key >> 6;
            let slot = bits_ptr.add(word);
            let old = *slot;
            if (old >> (b2 & 63)) & 1 == 0 {
                *slot = old | (1u64 << (b2 & 63));
                push_trigram_fast(
                    unique,
                    Trigram([(key >> 16) as u8, (key >> 8) as u8, b2 as u8]),
                );
            }
        }
    }
}

/// Posting lists are split across this many maps by trigram, so a batch is
/// merged by one thread per shard ([`TrigramIndex::add_documents`]). The
/// merge used to run on one thread and was half of a build's time on the
/// real corpus (229 of 430 s at 302,000 files on 4 cores), four fifths of it
/// in posting-list inserts. 64 gives every core several shards to balance
/// over, and the shards stay large (about 5,500 lists each on that corpus).
const SHARDS: usize = 64;

/// Which shard holds `trigram`: the top bits of a multiplicative hash, so
/// shards are even however skewed the trigrams are.
#[inline]
fn shard_of(trigram: &Trigram) -> usize {
    (trigram.as_u32().wrapping_mul(0x9E37_79B9) >> 26) as usize
}

/// Inverted index mapping trigrams to document IDs using roaring bitmaps.
///
/// After a load or a checkpoint the posting lists live in the index file,
/// mapped (the base), and a query decodes only the lists it needs: they are
/// page cache the OS can evict, not heap (C1 of the scale plan). Lists for
/// documents indexed since are held on the heap (`shards`) and united with
/// the mapped ones. A document removed or re-indexed since the file was
/// written goes into the base's `void` set, and every mapped list is read
/// without it, so removing a document costs one bit, not a pass over every
/// list.
pub struct TrigramIndex {
    // Trigram -> documents containing it, split by `shard_of`. FxHashMap is
    // faster than std HashMap for small keys like Trigram. With a base,
    // only the documents indexed since it was written.
    shards: Vec<FxHashMap<Trigram, RoaringBitmap>>,
    // Superset of document IDs currently present in `shards`. Lets incremental
    // `remove_document` / `remove_documents` skip scanning heap shards in O(1)
    // when a modified file only lives in the mapped `base`.
    shard_docs: RoaringBitmap,
    // Every document added and not removed, whether or not it has any
    // trigram: the candidates for a query with no trigram of its own (a
    // short query, a regex with no literal). It used to be the union of the
    // posting lists, so a file shorter than three bytes with a short name
    // (`x.py` holding `ab`) was never searched by such a query.
    all_docs: RoaringBitmap,
    // The posting lists in the mapped index file. Behind a lock only so a
    // checkpoint, which runs under the engine's read lock, can move it to
    // the file it just wrote (`rebase`); a query clones the `Arc` and
    // releases the lock at once.
    base: RwLock<Option<Arc<Base>>>,
    // Set by `rebase`: every list in `shards` is also in the new base, so
    // the shards are dropped at the next change (`settle`).
    shards_in_base: AtomicBool,
}

/// The mapped posting lists and what no longer holds of them.
#[derive(Clone)]
struct Base {
    postings: Arc<PersistedTrigramIndex>,
    /// Ids the file knows (every id below this was assigned when it was
    /// written). Only these can be voided.
    ids: u32,
    /// Documents removed or re-indexed since the file was written: their
    /// entries in the mapped lists are stale.
    void: RoaringBitmap,
}

impl Base {
    /// `entry`'s documents, without the void ones.
    fn decode(&self, entry: &DirEntry) -> RoaringBitmap {
        let mut docs = self.postings.decode(entry);
        if !self.void.is_empty() {
            docs -= &self.void;
        }
        docs
    }
}

impl Default for TrigramIndex {
    fn default() -> Self {
        Self {
            shards: (0..SHARDS).map(|_| FxHashMap::default()).collect(),
            shard_docs: RoaringBitmap::new(),
            all_docs: RoaringBitmap::new(),
            base: RwLock::new(None),
            shards_in_base: AtomicBool::new(false),
        }
    }
}

impl TrigramIndex {
    /// Estimated heap bytes of the posting lists, the tables included. See
    /// [`crate::heap_size`].
    pub fn heap_bytes(&self) -> u64 {
        use crate::heap_size as h;
        self.shards
            .iter()
            .map(|m| h::map(m) + m.values().map(h::bitmap).sum::<u64>())
            .sum::<u64>()
            + h::vec(&self.shards)
            + h::bitmap(&self.shard_docs)
            + h::bitmap(&self.all_docs)
            + self
                .base()
                .map_or(0, |b| b.postings.heap_bytes() + h::bitmap(&b.void))
    }

    /// Bytes of posting lists read in place from the mapped index file:
    /// page cache, not heap. 0 when there is no mapped file.
    pub fn mapped_bytes(&self) -> u64 {
        self.base().map_or(0, |b| b.postings.mapped_bytes())
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// An index whose posting lists are read in place from a loaded index
    /// file that assigned ids below `ids`. Call [`Self::set_documents`]
    /// with the live documents, and [`Self::remove_documents`] with those
    /// that did not survive.
    pub fn with_base(postings: PersistedTrigramIndex, ids: u32) -> Self {
        let index = Self::default();
        index.set_base(postings, ids);
        index
    }

    /// Read the posting lists in place from `postings`, a file just
    /// written from this index with the same document ids, below `ids`,
    /// and with no stale entries ([`Self::with_postings_to_save`]). The lists
    /// held on the heap are all in it, and are dropped at the next change
    /// or [`Self::settle`]. Takes `&self` because the checkpoint runs under
    /// the engine's read lock, while queries run: a query reads either
    /// version, and both give the same answers.
    pub fn rebase(&self, postings: PersistedTrigramIndex, ids: u32) {
        self.set_base(postings, ids);
        self.shards_in_base.store(true, Ordering::Release);
    }

    fn set_base(&self, postings: PersistedTrigramIndex, ids: u32) {
        *self.base.write().unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(Base {
            postings: Arc::new(postings),
            ids,
            void: RoaringBitmap::new(),
        }));
    }

    /// Whether posting lists are read from a mapped file.
    pub fn has_base(&self) -> bool {
        self.base().is_some()
    }

    fn base(&self) -> Option<Arc<Base>> {
        self.base.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Mark the mapped entries of `docs` stale (removed or re-indexed).
    fn void(&mut self, docs: impl IntoIterator<Item = u32>) {
        let base = self.base.get_mut().unwrap_or_else(|p| p.into_inner());
        if let Some(base) = base {
            let ids = base.ids;
            let mut known = docs.into_iter().filter(|&d| d < ids).peekable();
            if known.peek().is_some() {
                Arc::make_mut(base).void.extend(known);
            }
        }
    }

    /// Drop the heap lists that a [`Self::rebase`] made redundant.
    pub fn settle(&mut self) {
        if std::mem::take(self.shards_in_base.get_mut()) {
            use rayon::prelude::*;
            let old: Vec<_> = self
                .shards
                .iter_mut()
                .map(std::mem::take)
                .filter(|m| !m.is_empty())
                .collect();
            self.shard_docs.clear();
            if old.len() > 1 {
                old.into_par_iter().for_each(drop);
            }
        }
    }

    #[inline]
    fn shards_empty(&self) -> bool {
        self.shards.iter().all(FxHashMap::is_empty)
    }

    #[inline]
    fn insert_id(bm: &mut RoaringBitmap, id: u32) {
        if bm.try_push(id).is_err() {
            bm.insert(id);
        }
    }

    fn list_mut(&mut self, trigram: Trigram) -> &mut RoaringBitmap {
        self.shards[shard_of(&trigram)].entry(trigram).or_default()
    }

    /// Add a document to the index
    pub fn add_document(&mut self, doc_id: u32, content: &str) {
        self.settle();
        self.void([doc_id]);
        let trigrams = extract_unique_trigrams_vec(content);
        if !trigrams.is_empty() {
            for trigram in trigrams {
                let bm = self.list_mut(trigram);
                Self::insert_id(bm, doc_id);
            }
            Self::insert_id(&mut self.shard_docs, doc_id);
        }
        Self::insert_id(&mut self.all_docs, doc_id);
    }

    /// Add a document using pre-computed trigrams (for parallel indexing)
    pub fn add_document_trigrams(
        &mut self,
        doc_id: u32,
        trigrams: impl IntoIterator<Item = Trigram>,
    ) {
        self.settle();
        self.void([doc_id]);
        let iter = trigrams.into_iter();
        let (lower, _) = iter.size_hint();
        if lower >= 64 && self.shards_empty() {
            let per_shard = (lower / SHARDS).saturating_add(4);
            for map in &mut self.shards {
                map.reserve(per_shard);
            }
        }
        let mut any = false;
        for trigram in iter {
            any = true;
            let bm = self.list_mut(trigram);
            Self::insert_id(bm, doc_id);
        }
        if any {
            Self::insert_id(&mut self.shard_docs, doc_id);
        }
        Self::insert_id(&mut self.all_docs, doc_id);
    }

    /// Add many documents at once, in parallel: each document's trigrams
    /// are sorted into shards (in parallel over the documents), then each
    /// shard takes its share of every document (in parallel over the
    /// shards). The result is the same as [`Self::add_document_trigrams`]
    /// for each document in turn. Each id must appear once.
    pub fn add_documents<C>(&mut self, docs: &[(u32, C)])
    where
        C: Sync,
        for<'a> &'a C: IntoIterator<Item = &'a Trigram>,
    {
        use rayon::prelude::*;
        if docs.is_empty() {
            return;
        }
        self.settle();
        self.void(docs.iter().map(|(id, _)| *id));
        // A few chunks per thread, so a chunk of large files doesn't hold
        // up the rest. Chunks keep documents in order, so each list gets
        // its ids in the order given (ascending for new files: the fast
        // append path of `RoaringBitmap::push`).
        let chunk = docs.len().div_ceil(rayon::current_num_threads() * 4).max(1);
        let buckets: Vec<Vec<Vec<u64>>> = docs
            .par_chunks(chunk)
            .map(|chunk| {
                let est_total: usize = chunk
                    .iter()
                    .map(|(_, trigrams)| trigrams.into_iter().size_hint().0)
                    .sum();
                let per_shard = (est_total / SHARDS).saturating_add(16).max(64);
                let mut buckets: Vec<Vec<u64>> =
                    (0..SHARDS).map(|_| Vec::with_capacity(per_shard)).collect();
                for (id, trigrams) in chunk {
                    let id = *id as u64;
                    for &t in trigrams {
                        let b = t.0;
                        let packed = ((b[0] as u64) << 48)
                            | ((b[1] as u64) << 40)
                            | ((b[2] as u64) << 32)
                            | id;
                        buckets[shard_of(&t)].push(packed);
                    }
                }
                buckets
            })
            .collect();
        let docs_ascending = docs.windows(2).all(|w| w[0].0 < w[1].0);
        self.shards
            .par_iter_mut()
            .enumerate()
            .for_each(|(shard, map)| {
                let total: usize = buckets.iter().map(|c| c[shard].len()).sum();
                if total == 0 {
                    return;
                }
                if total < 128 {
                    for chunk in &buckets {
                        for &packed in &chunk[shard] {
                            let key = packed >> 32;
                            let t = Trigram([(key >> 16) as u8, (key >> 8) as u8, key as u8]);
                            let bm = map.entry(t).or_default();
                            Self::insert_id(bm, packed as u32);
                        }
                    }
                    return;
                }
                thread_local! {
                    static SORT_BUF: std::cell::RefCell<Vec<u64>> =
                        const { std::cell::RefCell::new(Vec::new()) };
                    static RADIX_TMP: std::cell::RefCell<Vec<u64>> =
                        const { std::cell::RefCell::new(Vec::new()) };
                }
                SORT_BUF.with(|cell| {
                    let mut buf = cell.borrow_mut();
                    buf.clear();
                    buf.reserve(total);
                    if docs_ascending && total >= 1024 {
                        // Stable 2-pass 12-bit LSD radix sort on the 24-bit
                        // trigram key (`packed >> 32`): because `buckets` are
                        // already in strictly ascending `doc_id` order, stability
                        // preserves ascending `doc_id` within every trigram run
                        // without touching the low 32 bits, in O(N) time with
                        // fused histogram computation during copy-in.
                        let mut c0 = [0u32; 4096];
                        let mut c1 = [0u32; 4096];
                        for chunk in &buckets {
                            let s = &chunk[shard];
                            buf.extend_from_slice(s);
                            for &p in s {
                                let k = (p >> 32) as usize;
                                c0[k & 0xFFF] += 1;
                                c1[(k >> 12) & 0xFFF] += 1;
                            }
                        }
                        let mut s0 = 0u32;
                        let mut s1 = 0u32;
                        for b in 0..4096 {
                            let v0 = c0[b];
                            c0[b] = s0;
                            s0 += v0;
                            let v1 = c1[b];
                            c1[b] = s1;
                            s1 += v1;
                        }
                        RADIX_TMP.with(|tmp_cell| {
                            let mut tmp = tmp_cell.borrow_mut();
                            tmp.clear();
                            tmp.reserve(total);
                            let tmp_ptr = tmp.as_mut_ptr();
                            // Pass 1: low 12 bits of trigram key (buf -> tmp).
                            for &p in buf.iter() {
                                let b = ((p >> 32) as usize) & 0xFFF;
                                let dst = c0[b] as usize;
                                c0[b] = (dst + 1) as u32;
                                // SAFETY: `tmp` has capacity >= `total`, and prefix
                                // sums partition `0..total` into a bijection.
                                unsafe {
                                    tmp_ptr.add(dst).write(p);
                                }
                            }
                            // Pass 2: high 12 bits of trigram key (tmp -> buf).
                            // SAFETY: Pass 1 initialized every slot in `0..total`.
                            let tmp_slice = unsafe { std::slice::from_raw_parts(tmp_ptr, total) };
                            let buf_ptr = buf.as_mut_ptr();
                            for &p in tmp_slice {
                                let b = ((p >> 44) as usize) & 0xFFF;
                                let dst = c1[b] as usize;
                                c1[b] = (dst + 1) as u32;
                                // SAFETY: prefix sums partition `0..total` into a bijection.
                                unsafe {
                                    *buf_ptr.add(dst) = p;
                                }
                            }
                            if tmp.capacity() > 16_384 {
                                tmp.shrink_to(16_384);
                            }
                        });
                    } else {
                        for chunk in &buckets {
                            buf.extend_from_slice(&chunk[shard]);
                        }
                        buf.sort_unstable();
                    }
                    if map.is_empty() {
                        map.reserve((total / 8).clamp(64, 4096));
                    }
                    let n = buf.len();
                    let mut i = 0;
                    while i < n {
                        let key = buf[i] >> 32;
                        let t = Trigram([(key >> 16) as u8, (key >> 8) as u8, key as u8]);
                        let start = i;
                        i += 1;
                        while i < n && (buf[i] >> 32) == key {
                            i += 1;
                        }
                        if i - start == 1 {
                            let bm = map.entry(t).or_default();
                            Self::insert_id(bm, buf[start] as u32);
                        } else {
                            let run = &buf[start..i];
                            match map.entry(t) {
                                std::collections::hash_map::Entry::Vacant(e) => {
                                    if let Ok(bm) = RoaringBitmap::from_sorted_iter(
                                        run.iter().map(|&p| p as u32),
                                    ) {
                                        e.insert(bm);
                                    } else {
                                        let mut bm = RoaringBitmap::new();
                                        bm.extend(run.iter().map(|&p| p as u32));
                                        e.insert(bm);
                                    }
                                }
                                std::collections::hash_map::Entry::Occupied(mut e) => {
                                    let bm = e.get_mut();
                                    if bm.append(run.iter().map(|&p| p as u32)).is_err() {
                                        bm.extend(run.iter().map(|&p| p as u32));
                                    }
                                }
                            }
                        }
                    }
                    if buf.capacity() > 16_384 {
                        buf.clear();
                        buf.shrink_to(16_384);
                    }
                });
            });
        for (id, _) in docs {
            Self::insert_id(&mut self.shard_docs, *id);
            Self::insert_id(&mut self.all_docs, *id);
        }
    }

    /// Remove a document from the index (for incremental updates / deletions).
    ///
    /// Strips `doc_id` from every posting list and updates the all-documents
    /// cache so a removed file can never reappear as a candidate. There is no
    /// per-document trigram list, so this is one pass over every posting
    /// list; the pass is parallel and each list only pays a membership test
    /// (the update path of one 7 KB file went from 13 ms to well under 1 ms
    /// on a 134k-trigram index). With a mapped base only the lists indexed
    /// since are scanned: the document is voided in the base's.
    pub fn remove_document(&mut self, doc_id: u32) {
        use rayon::prelude::*;
        self.settle();
        self.void([doc_id]);
        if self.shard_docs.remove(doc_id) && !self.shards_empty() {
            let total_lists: usize = self.shards.iter().map(FxHashMap::len).sum();
            if total_lists < 16_384 {
                for map in &mut self.shards {
                    for docs in map.values_mut() {
                        if docs.contains(doc_id) {
                            docs.remove(doc_id);
                        }
                    }
                }
            } else {
                self.shards.par_iter_mut().for_each(|map| {
                    for docs in map.values_mut() {
                        if docs.contains(doc_id) {
                            docs.remove(doc_id);
                        }
                    }
                });
            }
        }
        self.all_docs.remove(doc_id);
    }

    /// Remove many documents in a single pass over the posting lists.
    ///
    /// A watcher burst (branch switch, formatter run) used to cost one full
    /// map scan *per file*; this costs one (parallel) scan per batch. The
    /// all-documents cache is updated in place rather than invalidated.
    /// Posting lists left empty stay in the map until [`Self::finalize`]
    /// prunes them: an empty list can never produce a candidate.
    pub fn remove_documents(&mut self, doomed: &RoaringBitmap) {
        use rayon::prelude::*;
        if doomed.is_empty() {
            return;
        }
        self.settle();
        self.void(doomed.iter());
        if doomed.len() == 1 {
            if let Some(id) = doomed.min() {
                self.remove_document(id);
            }
            return;
        }
        if !self.shard_docs.is_disjoint(doomed) && !self.shards_empty() {
            self.shard_docs -= doomed;
            let total_lists: usize = self.shards.iter().map(FxHashMap::len).sum();
            if total_lists < 16_384 {
                for map in &mut self.shards {
                    for docs in map.values_mut() {
                        if docs.intersection_len(doomed) > 0 {
                            *docs -= doomed;
                        }
                    }
                }
            } else {
                self.shards.par_iter_mut().for_each(|map| {
                    for docs in map.values_mut() {
                        if docs.intersection_len(doomed) > 0 {
                            *docs -= doomed;
                        }
                    }
                });
            }
        }
        self.all_docs -= doomed;
    }

    /// Release over-allocated bucket memory from incremental inserts.
    /// Complements `finalize()` — safe to call at any time between batches.
    pub fn shrink_to_fit(&mut self) {
        self.settle();
        for map in &mut self.shards {
            map.shrink_to_fit();
        }
    }

    /// Finalize the index after bulk loading. Call this after indexing is complete
    /// to pre-compute the all_documents bitmap for faster regex fallback queries.
    /// Also shrinks the internal HashMap to release over-allocated bucket memory.
    pub fn finalize(&mut self) {
        use rayon::prelude::*;
        self.settle();
        self.all_docs.optimize();
        // Run-length encode dense posting lists: ubiquitous trigrams (spaces,
        // "the", newline+indent) cover nearly every document and shrink from
        // an 8 KB bitmap container per 65k docs to a few bytes, on disk and
        // in memory. Cheap; a no-op for lists that are already optimal.
        // Posting lists emptied by removals are dropped here rather than on
        // every removal.
        self.shards.par_iter_mut().for_each(|map| {
            map.retain(|_, docs| {
                let len = docs.len();
                if len == 0 {
                    return false;
                }
                // A run container takes at least 2 + 4 = 6 bytes, so an array
                // container of <= 3 elements (<= 6 bytes) can never shrink.
                if len > 3 {
                    docs.optimize();
                }
                true
            });
            // Release over-allocated hash-map bucket slots accumulated during
            // incremental inserts. FxHashMap doubles capacity on rehash; after
            // bulk load the table may be ~50% empty.
            map.shrink_to_fit();
        });
    }

    /// Search for documents containing all trigrams from the query
    pub fn search(&self, query: &str) -> RoaringBitmap {
        let bytes = query.as_bytes();
        if bytes.len() < 3 {
            return RoaringBitmap::new();
        }

        let base = self.base();
        let base_ref = base.as_deref();

        // Zero-allocation fast path for queries up to 34 bytes (<= 32 trigrams):
        // probe shards directly on the stack and exit on the first missing trigram
        // without touching the trigram dedup bitset or allocating any `Vec`.
        if bytes.len() <= 34 {
            let mut seen = [Trigram([0, 0, 0]); 32];
            let mut count = 0usize;
            if let Some(base_ref) = base_ref {
                let mut lookups = [(0u64, None, None); 32];
                for w in bytes.windows(3) {
                    let t = Trigram([w[0], w[1], w[2]]);
                    if seen[..count].contains(&t) {
                        continue;
                    }
                    let heap = self.shards[shard_of(&t)].get(&t);
                    let mapped = base_ref.postings.find(t);
                    if heap.is_none() && mapped.is_none() {
                        return RoaringBitmap::new();
                    }
                    let est =
                        mapped.map_or(0, |e| u64::from(e.len)) + heap.map_or(0, RoaringBitmap::len);
                    seen[count] = t;
                    lookups[count] = (est, mapped, heap);
                    count += 1;
                }
                return Self::intersect_mapped(base_ref, &mut lookups[..count]);
            } else {
                let mut bitmaps: [Option<&RoaringBitmap>; 32] = [None; 32];
                for w in bytes.windows(3) {
                    let t = Trigram([w[0], w[1], w[2]]);
                    if seen[..count].contains(&t) {
                        continue;
                    }
                    let Some(docs) = self.shards[shard_of(&t)].get(&t) else {
                        return RoaringBitmap::new();
                    };
                    seen[count] = t;
                    bitmaps[count] = Some(docs);
                    count += 1;
                }
                let slice = &mut bitmaps[..count];
                slice.sort_unstable_by_key(|b| b.unwrap().len());
                let mut result = slice[0].unwrap().clone();
                for b in &slice[1..] {
                    result &= b.unwrap();
                    if result.is_empty() {
                        return result;
                    }
                }
                return result;
            }
        }

        let unique_trigrams = extract_unique_trigrams_vec(query);

        if unique_trigrams.is_empty() {
            return RoaringBitmap::new();
        }

        // Fast path when there is no mapped base: borrow directly from heap shards.
        let Some(base_ref) = base_ref else {
            let mut bitmaps: Vec<&RoaringBitmap> = Vec::with_capacity(unique_trigrams.len());
            for trigram in &unique_trigrams {
                match self.shards[shard_of(trigram)].get(trigram) {
                    Some(docs) => bitmaps.push(docs),
                    None => return RoaringBitmap::new(),
                }
            }
            bitmaps.sort_unstable_by_key(|b| b.len());
            let mut result = bitmaps[0].clone();
            for &bitmap in &bitmaps[1..] {
                result &= bitmap;
                if result.is_empty() {
                    return result;
                }
            }
            return result;
        };

        // Mapped base present: look up every trigram's directory entry and heap
        // list BEFORE decoding any bitmap, so a missing trigram returns at once
        // without decoding anything, and smallest lists are decoded first.
        let mut lookups: Vec<(u64, Option<&DirEntry>, Option<&RoaringBitmap>)> =
            Vec::with_capacity(unique_trigrams.len());
        for trigram in &unique_trigrams {
            let heap = self.shards[shard_of(trigram)].get(trigram);
            let mapped = base_ref.postings.find(*trigram);
            if heap.is_none() && mapped.is_none() {
                return RoaringBitmap::new();
            }
            // Estimate size for ordering: mapped serialized byte length plus
            // heap cardinality (small lists first for early empty exit).
            let est = mapped.map_or(0, |e| u64::from(e.len)) + heap.map_or(0, RoaringBitmap::len);
            lookups.push((est, mapped, heap));
        }
        Self::intersect_mapped(base_ref, &mut lookups)
    }

    fn intersect_mapped(
        base_ref: &Base,
        lookups: &mut [(u64, Option<&DirEntry>, Option<&RoaringBitmap>)],
    ) -> RoaringBitmap {
        lookups.sort_unstable_by_key(|&(est, _, _)| est);

        let mut iter = lookups.iter().copied();
        let (_, m0, h0) = iter.next().unwrap();
        let mut result = match (m0.map(|e| base_ref.decode(e)), h0) {
            (None, Some(docs)) => docs.clone(),
            (Some(mut docs), heap) => {
                if let Some(heap) = heap {
                    docs |= heap;
                }
                docs
            }
            (None, None) => unreachable!(),
        };
        if result.is_empty() {
            return result;
        }
        for (_, mapped, heap) in iter {
            match (mapped.map(|e| base_ref.decode(e)), heap) {
                (None, Some(docs)) => result &= docs,
                (Some(mut docs), heap) => {
                    if let Some(heap) = heap {
                        docs |= heap;
                    }
                    result &= &docs;
                }
                (None, None) => unreachable!(),
            }
            if result.is_empty() {
                return result;
            }
        }

        result
    }

    /// Candidate documents that may contain the 2-byte folded sequence `[a, b]`
    /// (union of all `[a, b, *]` and `[*, a, b]` posting lists).
    ///
    /// Note: documents whose content AND filename stem are both `< 3` bytes have
    /// no trigrams and must be unioned separately by the caller (`short_docs`).
    pub fn search_bigram(&self, a: u8, b: u8) -> RoaringBitmap {
        let base = self.base();
        let mut result = match base.as_deref() {
            Some(base_ref) => base_ref.postings.search_bigram(a, b, &base_ref.void),
            None => RoaringBitmap::new(),
        };
        if !self.shards_empty() {
            for c in 0u8..=255 {
                let t1 = Trigram([a, b, c]);
                if let Some(docs) = self.shards[shard_of(&t1)].get(&t1) {
                    result |= docs;
                }
                let t2 = Trigram([c, a, b]);
                if t2 != t1 {
                    if let Some(docs) = self.shards[shard_of(&t2)].get(&t2) {
                        result |= docs;
                    }
                }
            }
        }
        result
    }

    /// `trigram`'s documents: the mapped list (decoded, without the void
    /// documents) united with the heap list. `None` when neither has it.
    fn list<'s>(
        &'s self,
        base: Option<&Base>,
        trigram: &Trigram,
    ) -> Option<Cow<'s, RoaringBitmap>> {
        let heap = self.shards[shard_of(trigram)].get(trigram);
        let mapped = base.and_then(|b| b.postings.find(*trigram).map(|e| b.decode(e)));
        match (mapped, heap) {
            (None, None) => None,
            (None, Some(docs)) => Some(Cow::Borrowed(docs)),
            (Some(mut docs), heap) => {
                if let Some(heap) = heap {
                    docs |= heap;
                }
                Some(Cow::Owned(docs))
            }
        }
    }

    /// Get total number of trigrams in the index
    pub fn num_trigrams(&self) -> usize {
        match self.base() {
            None => self.shards.iter().map(|m| m.len()).sum(),
            Some(base) => {
                base.postings.len()
                    + self
                        .shards
                        .iter()
                        .flat_map(|m| m.keys())
                        .filter(|t| base.postings.find(**t).is_none())
                        .count()
            }
        }
    }

    /// All document IDs in the index, with or without trigrams.
    pub fn all_documents(&self) -> Cow<'_, RoaringBitmap> {
        Cow::Borrowed(&self.all_docs)
    }

    /// Set the documents the index holds (after [`Self::from_trigram_map`],
    /// whose posting lists do not name documents without trigrams).
    pub fn set_documents(&mut self, docs: RoaringBitmap) {
        self.all_docs = docs;
    }

    /// Every posting list, in no particular order, as queries see it
    /// (mapped lists are decoded, `Cow::Owned`; callers must not assume a
    /// borrow).
    pub fn postings(&self) -> Box<dyn Iterator<Item = (Trigram, Cow<'_, RoaringBitmap>)> + '_> {
        let heap = self.shards.iter().flat_map(|m| m.iter());
        let Some(base) = self.base() else {
            return Box::new(heap.map(|(t, docs)| (*t, Cow::Borrowed(docs))));
        };
        let in_base = {
            let base = base.clone();
            move |t: &Trigram| base.postings.find(*t).is_some()
        };
        let mapped = (0..base.postings.len()).map(move |i| {
            let t = base.postings.entries()[i].trigram;
            (t, self.list(Some(&base), &t).expect("listed"))
        });
        Box::new(
            mapped.chain(
                heap.filter(move |(t, _)| !in_base(t))
                    .map(|(t, docs)| (*t, Cow::Borrowed(docs))),
            ),
        )
    }

    /// Run `f` on every posting list in parallel, as queries see it. For
    /// a save that renumbers.
    pub fn map_postings<R, C>(
        &self,
        f: impl Fn(Trigram, Cow<'_, RoaringBitmap>) -> Option<R> + Sync,
    ) -> C
    where
        R: Send,
        C: rayon::iter::FromParallelIterator<R>,
    {
        use rayon::prelude::*;
        let heap = self.shards.par_iter().flat_map(|m| m.par_iter());
        let Some(base) = self.base() else {
            return heap
                .filter_map(|(t, docs)| f(*t, Cow::Borrowed(docs)))
                .collect();
        };
        let mapped = base.postings.entries().par_iter().map(|e| {
            let docs = self.list(Some(&base), &e.trigram).expect("listed");
            (e.trigram, docs)
        });
        mapped
            .chain(
                heap.filter(|(t, _)| base.postings.find(**t).is_none())
                    .map(|(t, docs)| (*t, Cow::Borrowed(docs))),
            )
            .filter_map(|(t, docs)| f(t, docs))
            .collect()
    }

    /// Call `save` with the posting lists to write to a file that keeps
    /// every document id (a checkpoint), as queries see them. A mapped list
    /// that neither a void document nor a heap list changes is passed as
    /// its bytes, without being written out again.
    pub fn with_postings_to_save<R>(
        &self,
        save: impl FnOnce(Vec<(Trigram, Posting<'_>)>) -> R,
    ) -> R {
        use rayon::prelude::*;
        let heap = self.shards.par_iter().flat_map(|m| m.par_iter());
        let Some(base) = self.base() else {
            return save(heap.map(|(t, docs)| (*t, Posting::from(docs))).collect());
        };
        // Pre-group small void sets by high 16-bit container key so unchanged
        // mapped lists can be verified disjoint directly in the mmap without
        // decoding a `RoaringBitmap` onto the heap.
        let void_groups: Option<Vec<(u16, Vec<u16>)>> =
            if !base.void.is_empty() && base.void.len() <= 4096 {
                let mut groups: Vec<(u16, Vec<u16>)> = Vec::new();
                for id in &base.void {
                    let hi = (id >> 16) as u16;
                    let lo = id as u16;
                    match groups.last_mut() {
                        Some((h, lows)) if *h == hi => lows.push(lo),
                        _ => groups.push((hi, vec![lo])),
                    }
                }
                Some(groups)
            } else {
                None
            };
        let mapped = base.postings.entries().par_iter().map(|e| {
            let heap = self.shards[shard_of(&e.trigram)].get(&e.trigram);
            let unchanged = match heap {
                None => {
                    base.void.is_empty()
                        || void_groups.as_deref().is_some_and(|g| {
                            base.postings.list_is_disjoint_grouped(e, g) == Some(true)
                        })
                }
                Some(h) => {
                    let vg = void_groups.as_deref().unwrap_or(&[]);
                    (base.void.is_empty() || void_groups.is_some())
                        && base.postings.list_unchanged_after_update(e, vg, h) == Some(true)
                }
            };
            let posting = if unchanged {
                Posting::Bytes(base.postings.bitmap_bytes(e))
            } else {
                // One `is_disjoint` against the void costs less than looking
                // each void id up in the list, even for a handful of ids: a
                // per-id `remove` made `index_save` 8% dearer after 20 watcher
                // updates on tokio + Django (callgrind, 2026-12-09).
                let mut raw = base.postings.decode(e);
                if heap.is_none() && raw.is_disjoint(&base.void) {
                    Posting::Bytes(base.postings.bitmap_bytes(e))
                } else {
                    raw -= &base.void;
                    if let Some(heap) = heap {
                        raw |= heap;
                    }
                    Posting::from(raw)
                }
            };
            (e.trigram, posting)
        });
        let postings = mapped
            .chain(
                heap.filter(|(t, _)| base.postings.find(**t).is_none())
                    .map(|(t, docs)| (*t, Posting::from(docs))),
            )
            .collect();
        save(postings)
    }

    /// Whether `trigram`'s posting list names `doc_id`.
    pub fn contains(&self, trigram: &Trigram, doc_id: u32) -> bool {
        if self.shards[shard_of(trigram)]
            .get(trigram)
            .is_some_and(|docs| docs.contains(doc_id))
        {
            return true;
        }
        self.base().is_some_and(|b| {
            !b.void.contains(doc_id)
                && b.postings
                    .find(*trigram)
                    .is_some_and(|e| b.postings.list_contains(e, doc_id))
        })
    }

    /// The posting lists held on the heap (all of them when there is no
    /// mapped file).
    pub fn lists(&self) -> impl Iterator<Item = (&Trigram, &RoaringBitmap)> {
        self.shards.iter().flat_map(|m| m.iter())
    }

    /// One posting list as queries see it, for tests.
    #[cfg(test)]
    pub(crate) fn posting(&self, trigram: &Trigram) -> Option<Cow<'_, RoaringBitmap>> {
        self.list(self.base().as_deref(), trigram)
    }

    /// One posting list, to corrupt on purpose in tests of the self-check.
    #[cfg(test)]
    pub(crate) fn posting_mut(&mut self, trigram: &Trigram) -> Option<&mut RoaringBitmap> {
        self.shards[shard_of(trigram)].get_mut(trigram)
    }

    /// Restore the index from persisted posting lists.
    /// The documents are taken from the posting lists; call
    /// [`Self::set_documents`] when some may have no trigram.
    pub fn from_trigram_map(lists: impl IntoIterator<Item = (Trigram, RoaringBitmap)>) -> Self {
        use rayon::prelude::*;
        // Sort into shards by moving (no hashing), then build every shard's
        // table and the union of all lists in parallel: on load this runs
        // over every posting list.
        let mut buckets: Vec<Vec<(Trigram, RoaringBitmap)>> =
            (0..SHARDS).map(|_| Vec::new()).collect();
        for (trigram, docs) in lists {
            buckets[shard_of(&trigram)].push((trigram, docs));
        }
        let shards: Vec<FxHashMap<Trigram, RoaringBitmap>> = buckets
            .into_par_iter()
            .map(|bucket| bucket.into_iter().collect())
            .collect();
        let all_docs = shards
            .par_iter()
            .map(|map| {
                let mut all = RoaringBitmap::new();
                for docs in map.values() {
                    all |= docs;
                }
                all
            })
            .reduce(RoaringBitmap::new, |a, b| a | b);
        let shard_docs = all_docs.clone();
        Self {
            shards,
            shard_docs,
            all_docs,
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Roadmap 6.4: the bitset/fold extractor must equal the reference
    /// (hash-set over `fold_str`), for ASCII and non-ASCII input, and
    /// leave the thread-local bitset clean between calls.
    #[test]
    fn test_lowercase_extraction_matches_reference() {
        let reference = |t: &str| -> Vec<Trigram> {
            let lower = crate::search::fold::fold_str(t);
            let mut v: Vec<Trigram> = extract_unique_trigrams(&lower).into_iter().collect();
            v.sort_by_key(|t| t.0);
            v
        };
        for text in [
            "Hello, World! HELLO again.",
            "ÜBER über Straße",
            "ſ\u{212A}µ ΟΣ",
            "ab",
            "",
            "aaaa\nAAAA",
        ] {
            let mut got: Vec<Trigram> = extract_unique_trigrams_lowercase(text)
                .into_iter()
                .collect();
            got.sort_by_key(|t| t.0);
            assert_eq!(got, reference(text), "{text:?}");
        }
        // Second call must not see stale bits from the first.
        let a = extract_unique_trigrams_lowercase("abcdef");
        let b = extract_unique_trigrams_lowercase("abcdef");
        assert_eq!(a.len(), 4);
        assert_eq!(a, b);
    }

    /// Roadmap 2.1/2.2: bulk removal strips ids in one pass and keeps the
    /// all-documents cache correct instead of invalidating it.
    #[test]
    fn test_remove_documents_bulk_keeps_cache_warm() {
        let mut idx = TrigramIndex::new();
        idx.add_document(0, "hello world");
        idx.add_document(1, "hello there");
        idx.add_document(2, "world peace");
        idx.finalize();
        assert_eq!(idx.all_documents().len(), 3);

        let mut doomed = RoaringBitmap::new();
        doomed.insert(0);
        doomed.insert(2);
        idx.remove_documents(&doomed);

        let all: Vec<u32> = idx.all_documents().iter().collect();
        assert_eq!(all, vec![1]);
        // "wor" only appeared in removed docs -> pruned; "hel" survives with doc 1.
        // The emptied list is pruned by finalize, not by the removal itself.
        assert!(idx
            .posting(&Trigram::new(*b"wor"))
            .is_some_and(|d| d.is_empty()));
        idx.finalize();
        assert!(idx.posting(&Trigram::new(*b"wor")).is_none());
        let hel: Vec<u32> = idx
            .posting(&Trigram::new(*b"hel"))
            .unwrap()
            .iter()
            .collect();
        assert_eq!(hel, vec![1]);

        // Adding keeps it current too, even for a document too short to
        // have a trigram.
        idx.add_document(3, "hello again");
        idx.add_document(4, "ab");
        assert_eq!(
            idx.all_documents().iter().collect::<Vec<_>>(),
            vec![1, 3, 4]
        );
    }

    /// The parallel batch merge gives the same posting lists as adding
    /// documents one at a time, ids out of order included (a re-indexed
    /// file keeps its older id).
    #[test]
    fn test_add_documents_matches_one_at_a_time() {
        let texts: Vec<String> = (0..500)
            .map(|i| {
                format!(
                    "fn task_{i}() {{ return value_{} + {i}; }} // {}",
                    i % 7,
                    i * 31
                )
            })
            .collect();
        let ids: Vec<u32> = (0..500u32)
            .map(|i| if i % 50 == 0 { i / 50 } else { i + 1000 })
            .collect();
        let mut one = TrigramIndex::new();
        let mut docs = Vec::new();
        for (id, text) in ids.iter().zip(&texts) {
            one.add_document_trigrams(*id, extract_unique_trigrams(text));
            docs.push((*id, extract_unique_trigrams(text)));
        }
        let mut batch = TrigramIndex::new();
        batch.add_documents(&docs[..250]);
        batch.add_documents(&docs[250..]);
        assert_eq!(one.num_trigrams(), batch.num_trigrams());
        for (t, docs) in one.lists() {
            assert_eq!(batch.posting(t), Some(Cow::Borrowed(docs)), "{t:?}");
        }
        assert_eq!(one.all_documents(), batch.all_documents());
    }

    #[test]
    fn test_trigram_extraction() {
        let text = "hello";
        let trigrams = extract_trigrams(text);
        assert_eq!(trigrams.len(), 3); // "hel", "ell", "llo"
    }

    #[test]
    fn test_index_and_search() {
        let mut index = TrigramIndex::new();

        index.add_document(0, "hello world");
        index.add_document(1, "hello rust");
        index.add_document(2, "goodbye world");

        let results = index.search("hello");
        assert!(results.contains(0));
        assert!(results.contains(1));
        assert!(!results.contains(2));

        let results = index.search("world");
        assert!(results.contains(0));
        assert!(!results.contains(1));
        assert!(results.contains(2));
    }

    #[test]
    fn test_search_bigram_in_memory_and_removals() {
        let mut index = TrigramIndex::new();
        index.add_document(0, "fn main() {}"); // contains "fn " -> starts with "fn"
        index.add_document(1, "let x = 1; fn"); // ends with "fn" -> trigram " fn"
        index.add_document(2, "hello world"); // no "fn"
        index.add_document(3, "fn"); // 2-byte doc has no trigrams (handled via SearchEngine::short_docs)
        index.finalize();

        let hits = index.search_bigram(b'f', b'n');
        assert!(hits.contains(0), "doc 0 starts trigram with fn");
        assert!(hits.contains(1), "doc 1 ends trigram with fn");
        assert!(!hits.contains(2), "doc 2 has no fn");
        assert!(
            !hits.contains(3),
            "2-byte doc has no trigrams in TrigramIndex"
        );

        // Removing doc 0 must exclude it from bigram results.
        let mut doomed = RoaringBitmap::new();
        doomed.insert(0);
        index.remove_documents(&doomed);
        let hits = index.search_bigram(b'f', b'n');
        assert!(!hits.contains(0));
        assert!(hits.contains(1));
    }

    #[test]
    fn test_ascii_trigram_bitset_and_sorted_add_documents() {
        // ASCII vs non-ASCII extraction parity
        let ascii = "Hello WORLD hello world 0123456789 _foo_bar_baz\n\t!@#$%^&*()";
        let t1 = extract_unique_trigrams_lowercase_pair("sample", ascii, true);
        let t2 = extract_unique_trigrams_lowercase_pair("sample", ascii, false);
        let mut s1 = t1.clone();
        let mut s2 = t2.clone();
        s1.sort_unstable_by_key(|t| t.0);
        s2.sort_unstable_by_key(|t| t.0);
        assert_eq!(s1, s2);

        // Non-ASCII uppercase folding
        let unicode = "Über CAFÉ über café";
        let tu = extract_unique_trigrams_lowercase_pair("stem", unicode, false);
        assert!(!tu.is_empty());

        // Exercise sorted-run bulk merge (> 128 entries per shard), duplicates, and out-of-order IDs.
        let mut index = TrigramIndex::new();
        let batch1: Vec<(u32, Vec<Trigram>)> = (0..300u32)
            .map(|id| {
                let text = format!(
                    "common_prefix_alpha beta_{id} gamma_{} delta_shared_token",
                    id % 17
                );
                (id, extract_unique_trigrams_lowercase_pair("", &text, true))
            })
            .collect();
        index.add_documents(&batch1);
        assert_eq!(index.search("common_prefix_alpha").len(), 300);
        assert_eq!(index.search("beta_42").len(), 1);
        assert!(index.search("beta_42").contains(42));

        // Second batch with out-of-order / re-added IDs (append fallback path)
        let batch2: Vec<(u32, Vec<Trigram>)> = (0..200u32)
            .rev()
            .map(|i| {
                let id = i * 2;
                let text = format!("common_prefix_alpha updated_marker_{id}");
                (id, extract_unique_trigrams_lowercase_pair("", &text, true))
            })
            .collect();
        index.add_documents(&batch2);
        assert!(index.search("updated_marker_10").contains(10));
        assert_eq!(index.search("common_prefix_alpha").len(), 350);

        // Remove doc and confirm shard_docs tracking
        index.remove_document(10);
        assert!(!index.search("updated_marker_10").contains(10));
        // Second removal of same doc is a clean no-op
        index.remove_document(10);
        assert!(!index.search("common_prefix_alpha").contains(10));
    }
}
