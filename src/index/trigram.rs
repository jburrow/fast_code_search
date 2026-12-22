use roaring::RoaringBitmap;
use rustc_hash::{FxHashMap, FxHashSet};
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use super::persistence::{DirEntry, PersistedTrigramIndex, Posting};
use crate::faults::{self, Limit};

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

const ASCII_LOWER_CHUNK: usize = 4096;
const ASCII_LOWER_BUF_LEN: usize = ASCII_LOWER_CHUNK + 2 + 32;

struct AsciiTrigramScratch {
    bits: [u64; ASCII_BITSET_WORDS],
    buf: [u8; ASCII_LOWER_BUF_LEN],
}

// 2^21 bits (256 KiB) per thread for pure-ASCII inputs (7 bits per byte):
// fits inside L2 cache, avoiding L2/L3 random-access misses on every byte.
// 2^24 bits (2 MiB) per thread is only touched for non-ASCII inputs.
thread_local! {
    static ASCII_TRIGRAM_BITSET: std::cell::RefCell<Box<AsciiTrigramScratch>> =
        std::cell::RefCell::new(Box::new(AsciiTrigramScratch {
            bits: [0u64; ASCII_BITSET_WORDS],
            buf: [0u8; ASCII_LOWER_BUF_LEN],
        }));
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

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "bmi2")]
unsafe fn scan_ascii_trigrams_fold_avx2_bmi2(
    bytes: &[u8],
    bits: &mut [u64; ASCII_BITSET_WORDS],
    buf: &mut [u8; ASCII_LOWER_BUF_LEN],
    unique: &mut Vec<Trigram>,
) {
    use std::arch::x86_64::*;

    const CHUNK: usize = ASCII_LOWER_CHUNK;
    let v_bias = _mm256_set1_epi8((b'A'.wrapping_add(0x80)) as i8);
    let v_thresh = _mm256_set1_epi8((26u8.wrapping_sub(0x80)) as i8);
    let v_0x20 = _mm256_set1_epi8(0x20i8);

    let len = bytes.len();
    let src = bytes.as_ptr();
    let bits_ptr = bits.as_mut_ptr();
    let buf_ptr = buf.as_mut_ptr();
    let mut off = 0usize;
    let mut prev0 = 0u8;
    let mut prev1 = 0u8;
    let mut have_prev = false;

    while off < len {
        let take = (len - off).min(CHUNK);
        let dst_start = if have_prev {
            *buf_ptr = prev0;
            *buf_ptr.add(1) = prev1;
            2usize
        } else {
            0usize
        };
        let mut i = 0usize;
        let s = src.add(off);
        let d = buf_ptr.add(dst_start);
        while i + 32 <= take {
            let v = _mm256_loadu_si256(s.add(i) as *const __m256i);
            let is_up = _mm256_cmpgt_epi8(v_thresh, _mm256_sub_epi8(v, v_bias));
            let lo = _mm256_or_si256(v, _mm256_and_si256(is_up, v_0x20));
            _mm256_storeu_si256(d.add(i) as *mut __m256i, lo);
            i += 32;
        }
        while i < take {
            *d.add(i) = *ASCII_LOWER.get_unchecked(*s.add(i) as usize);
            i += 1;
        }
        let total = dst_start + take;
        if total >= 3 {
            let mut p = buf_ptr as *const u8;
            let end = p.add(total - 2);
            // `buf` is zero-initialized once and has +32 trailing bytes, so unaligned u32 reads stay in bounds.
            while p < end {
                let raw = u32::from_le((p as *const u32).read_unaligned());
                p = p.add(1);
                let key = _pext_u32(raw, 0x007F_7F7F) as usize;
                let slot = bits_ptr.add(key >> 6);
                let old = *slot;
                let mask = 1u64 << (key & 63);
                if (old & mask) == 0 {
                    *slot = old | mask;
                    push_trigram_fast(
                        unique,
                        Trigram([raw as u8, (raw >> 8) as u8, (raw >> 16) as u8]),
                    );
                }
            }
        }
        if take == CHUNK && off + take < len {
            prev0 = *buf_ptr.add(total - 2);
            prev1 = *buf_ptr.add(total - 1);
            have_prev = true;
        }
        off += take;
    }
}

/// Whether `pext` (BMI2) is fast on this CPU. AMD processors before Zen 3
/// (family 0x19) report BMI2 but run `pext` in microcode, taking up to a few
/// hundred cycles where Intel and Zen 3 take one to three; the AVX2 + BMI2
/// trigram scanner calls it once per byte of text, so on those CPUs the
/// scalar scanner is the fast one.
#[cfg(target_arch = "x86_64")]
// `__cpuid` is a safe function on newer toolchains; the MSRV needs `unsafe`.
#[allow(unused_unsafe)]
fn fast_pext() -> bool {
    static FAST: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FAST.get_or_init(|| {
        if !std::arch::is_x86_feature_detected!("bmi2") {
            return false;
        }
        // SAFETY: `cpuid` is available on every x86_64 CPU.
        let vendor = unsafe { std::arch::x86_64::__cpuid(0) };
        let is_amd = vendor.ebx == u32::from_le_bytes(*b"Auth")
            && vendor.edx == u32::from_le_bytes(*b"enti")
            && vendor.ecx == u32::from_le_bytes(*b"cAMD");
        if !is_amd {
            return true;
        }
        // SAFETY: as above; leaf 1 exists on every x86_64 CPU.
        let eax = unsafe { std::arch::x86_64::__cpuid(1) }.eax;
        let base = (eax >> 8) & 0xF;
        let family = if base == 0xF {
            base + ((eax >> 20) & 0xFF)
        } else {
            base
        };
        family >= 0x19
    })
}

#[inline(never)]
fn scan_ascii_trigrams_fold(
    bytes: &[u8],
    bits: &mut [u64; ASCII_BITSET_WORDS],
    buf: &mut [u8; ASCII_LOWER_BUF_LEN],
    unique: &mut Vec<Trigram>,
) {
    if bytes.len() < 3 {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 64 && std::arch::is_x86_feature_detected!("avx2") && fast_pext() {
            // SAFETY: AVX2 + BMI2 verified above.
            unsafe { scan_ascii_trigrams_fold_avx2_bmi2(bytes, bits, buf, unique) };
            return;
        }
    }
    let tbl = &ASCII_LOWER;
    let b0 = tbl[bytes[0] as usize] as usize;
    let b1 = tbl[bytes[1] as usize] as usize;
    let mut key = (b0 << 7) | (b1 << 14);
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
            key = (key >> 7) | (b2 << 14);
            let slot = bits_ptr.add(key >> 6);
            let old = *slot;
            let mask = 1u64 << (key & 63);
            if (old & mask) == 0 {
                *slot = old | mask;
                push_trigram_fast(
                    unique,
                    Trigram([(key & 0x7F) as u8, ((key >> 7) & 0x7F) as u8, b2 as u8]),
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
    let mut key = ((bytes[0] as usize) << 7) | ((bytes[1] as usize) << 14);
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
            key = (key >> 7) | (b2 << 14);
            let slot = bits_ptr.add(key >> 6);
            let old = *slot;
            let mask = 1u64 << (key & 63);
            if (old & mask) == 0 {
                *slot = old | mask;
                push_trigram_fast(
                    unique,
                    Trigram([(key & 0x7F) as u8, ((key >> 7) & 0x7F) as u8, b2 as u8]),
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
            let mut scratch = cell.borrow_mut();
            let scratch: &mut AsciiTrigramScratch = &mut scratch;
            let bits = &mut scratch.bits;
            let buf = &mut scratch.buf;
            let mut unique: Vec<Trigram> =
                Vec::with_capacity(total_len.min(MAX_INITIAL_TRIGRAM_CAPACITY));
            for &(bytes, ascii_fold) in slices {
                if ascii_fold {
                    scan_ascii_trigrams_fold(bytes, bits, buf, &mut unique);
                } else {
                    scan_ascii_trigrams_raw(bytes, bits, &mut unique);
                }
            }
            // Zero every touched 64-bit word directly (all bits in `bits` start
            // at 0, so clearing the whole word avoids read-modify-write + shifts).
            for t in &unique {
                let word =
                    ((t.0[0] as usize) | ((t.0[1] as usize) << 7) | ((t.0[2] as usize) << 14)) >> 6;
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
                ((t.0[0] as usize) | ((t.0[1] as usize) << 8) | ((t.0[2] as usize) << 16)) >> 6;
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
    let mut key = (b0 << 8) | (b1 << 16);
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
            key = (key >> 8) | (b2 << 16);
            let slot = bits_ptr.add(key >> 6);
            let old = *slot;
            let mask = 1u64 << (key & 63);
            if (old & mask) == 0 {
                *slot = old | mask;
                push_trigram_fast(unique, Trigram([key as u8, (key >> 8) as u8, b2 as u8]));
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
    let len = bytes.len();
    if len < 3 {
        return;
    }
    let bits_ptr = bits.as_mut_ptr();
    if len >= 4 {
        let mut p = bytes.as_ptr();
        // SAFETY: for `p < end`, `p + 4 <= bytes.as_ptr() + len`.
        let end = unsafe { p.add(len - 3) };
        while p < end {
            unsafe {
                let k = (u32::from_le((p as *const u32).read_unaligned()) & 0x00FF_FFFF) as usize;
                p = p.add(1);
                let slot = bits_ptr.add(k >> 6);
                let old = *slot;
                let mask = 1u64 << (k & 63);
                if (old & mask) == 0 {
                    *slot = old | mask;
                    push_trigram_fast(unique, Trigram([k as u8, (k >> 8) as u8, (k >> 16) as u8]));
                }
            }
        }
    }
    // Final trigram at `len - 3..len`.
    let b0 = bytes[len - 3];
    let b1 = bytes[len - 2];
    let b2 = bytes[len - 1];
    let k = (b0 as usize) | ((b1 as usize) << 8) | ((b2 as usize) << 16);
    unsafe {
        let slot = bits_ptr.add(k >> 6);
        let old = *slot;
        let mask = 1u64 << (k & 63);
        if (old & mask) == 0 {
            *slot = old | mask;
            push_trigram_fast(unique, Trigram([b0, b1, b2]));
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

/// Build a `RoaringBitmap` from an optional strictly-ascending `prefix` of `u32`
/// doc IDs followed by a strictly-ascending slice of packed `(trigram << 32) | doc_id`
/// entries where every doc ID in `run` is strictly greater than `prefix`'s last ID.
///
/// Constructs the standard Roaring binary representation (`COOKIE_NO_RUN`) in a
/// reusable thread-local byte buffer and invokes `deserialize_unchecked_from`,
/// bypassing per-element `Container::push_unchecked` / `ensure_correct_store`
/// and repeated `Vec<u16>` over-allocations.
fn bitmap_from_strict_sorted_run_with_prefix(prefix: &[u32], run: &[u64]) -> RoaringBitmap {
    const COOKIE_NO_RUN: u32 = 12346;
    thread_local! {
        static ROARING_BUILD_BUF: std::cell::RefCell<Vec<u8>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    let total_n = prefix.len() + run.len();
    debug_assert!(total_n >= 4);
    let first_id = if !prefix.is_empty() {
        prefix[0]
    } else {
        run[0] as u32
    };
    let last_id = if !run.is_empty() {
        run[run.len() - 1] as u32
    } else {
        prefix[prefix.len() - 1]
    };
    let first_hi = (first_id >> 16) as u16;
    let last_hi = (last_id >> 16) as u16;

    ROARING_BUILD_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        buf.clear();

        if first_hi == last_hi {
            // Single-container fast path (covers all repos < 65,536 docs).
            let card = total_n;
            if card <= 4096 {
                let total = 16 + 2 * card;
                buf.reserve(total);
                let ptr = buf.as_mut_ptr();
                // SAFETY: `buf` has capacity >= `total`, all bytes written before `set_len`.
                unsafe {
                    (ptr as *mut u32).write_unaligned(COOKIE_NO_RUN.to_le());
                    (ptr.add(4) as *mut u32).write_unaligned(1u32.to_le());
                    (ptr.add(8) as *mut u16).write_unaligned(first_hi.to_le());
                    (ptr.add(10) as *mut u16).write_unaligned(((card - 1) as u16).to_le());
                    (ptr.add(12) as *mut u32).write_unaligned(16u32.to_le());
                    let mut dst = ptr.add(16) as *mut u16;
                    for &id in prefix {
                        dst.write_unaligned((id as u16).to_le());
                        dst = dst.add(1);
                    }
                    for &p in run {
                        dst.write_unaligned((p as u16).to_le());
                        dst = dst.add(1);
                    }
                    buf.set_len(total);
                }
            } else {
                let total = 16 + 8192;
                buf.reserve(total);
                let mut words = [0u64; 1024];
                for &id in prefix {
                    let lo = (id as u16) as usize;
                    words[lo >> 6] |= 1u64 << (lo & 63);
                }
                for &p in run {
                    let lo = (p as u16) as usize;
                    words[lo >> 6] |= 1u64 << (lo & 63);
                }
                let ptr = buf.as_mut_ptr();
                // SAFETY: `buf` has capacity >= `total`.
                unsafe {
                    (ptr as *mut u32).write_unaligned(COOKIE_NO_RUN.to_le());
                    (ptr.add(4) as *mut u32).write_unaligned(1u32.to_le());
                    (ptr.add(8) as *mut u16).write_unaligned(first_hi.to_le());
                    (ptr.add(10) as *mut u16).write_unaligned(((card - 1) as u16).to_le());
                    (ptr.add(12) as *mut u32).write_unaligned(16u32.to_le());
                    #[cfg(target_endian = "little")]
                    std::ptr::copy_nonoverlapping(words.as_ptr().cast::<u8>(), ptr.add(16), 8192);
                    #[cfg(not(target_endian = "little"))]
                    {
                        let mut dst = ptr.add(16) as *mut u64;
                        for w in words {
                            dst.write_unaligned(w.to_le());
                            dst = dst.add(1);
                        }
                    }
                    buf.set_len(total);
                }
            }
            let bm = RoaringBitmap::deserialize_unchecked_from(&buf[..])
                .expect("valid single-container roaring buffer");
            if buf.capacity() > 65_536 {
                buf.clear();
                buf.shrink_to(65_536);
            }
            return bm;
        }

        // Multi-container path (> 65,536 docs): collect all IDs by container key.
        let id_at = |idx: usize| -> u32 {
            if idx < prefix.len() {
                prefix[idx]
            } else {
                run[idx - prefix.len()] as u32
            }
        };
        let mut ranges: Vec<(u16, usize, usize)> = Vec::new();
        let mut i = 0usize;
        while i < total_n {
            let hi = (id_at(i) >> 16) as u16;
            let start = i;
            i += 1;
            while i < total_n && ((id_at(i) >> 16) as u16) == hi {
                i += 1;
            }
            ranges.push((hi, start, i));
        }
        let c = ranges.len();
        let header_len = 8 + 8 * c;
        let body_len: usize = ranges
            .iter()
            .map(|&(_, s, e)| {
                let card = e - s;
                if card > 4096 {
                    8192
                } else {
                    2 * card
                }
            })
            .sum();
        buf.reserve(header_len + body_len);
        buf.extend_from_slice(&COOKIE_NO_RUN.to_le_bytes());
        buf.extend_from_slice(&(c as u32).to_le_bytes());
        for &(hi, s, e) in &ranges {
            buf.extend_from_slice(&hi.to_le_bytes());
            buf.extend_from_slice(&((e - s - 1) as u16).to_le_bytes());
        }
        let mut off = header_len as u32;
        for &(_, s, e) in &ranges {
            buf.extend_from_slice(&off.to_le_bytes());
            let card = e - s;
            off += if card > 4096 { 8192 } else { (2 * card) as u32 };
        }
        for &(_, s, e) in &ranges {
            let card = e - s;
            if card <= 4096 {
                let cur = buf.len();
                let ptr = unsafe { buf.as_mut_ptr().add(cur) as *mut u16 };
                for j in 0..card {
                    unsafe {
                        ptr.add(j).write_unaligned((id_at(s + j) as u16).to_le());
                    }
                }
                unsafe {
                    buf.set_len(cur + 2 * card);
                }
            } else {
                let mut words = [0u64; 1024];
                for j in s..e {
                    let lo = (id_at(j) as u16) as usize;
                    words[lo >> 6] |= 1u64 << (lo & 63);
                }
                let cur = buf.len();
                unsafe {
                    #[cfg(target_endian = "little")]
                    std::ptr::copy_nonoverlapping(
                        words.as_ptr().cast::<u8>(),
                        buf.as_mut_ptr().add(cur),
                        8192,
                    );
                    #[cfg(not(target_endian = "little"))]
                    {
                        let mut dst = buf.as_mut_ptr().add(cur) as *mut u64;
                        for w in words {
                            dst.write_unaligned(w.to_le());
                            dst = dst.add(1);
                        }
                    }
                    buf.set_len(cur + 8192);
                }
            }
        }
        let bm = RoaringBitmap::deserialize_unchecked_from(&buf[..])
            .expect("valid multi-container roaring buffer");
        if buf.capacity() > 65_536 {
            buf.clear();
            buf.shrink_to(65_536);
        }
        bm
    })
}

/// Compact posting list stored in heap shards.
///
/// Over half of all trigrams in a codebase (and virtually every trigram touched
/// by an incremental edit on a loaded mmap index) appear in at most 3 documents.
/// Storing up to 3 sorted unique document IDs inline eliminates 2 heap
/// allocations (`Vec<Container>` + `Vec<u16>`) per trigram and shrinks each
/// shard map slot from 32 bytes to 24 bytes.
enum PostingEntry {
    /// `0..=3` sorted unique document IDs stored inline.
    Inline { ids: [u32; 3], len: u8 },
    /// `4+` document IDs stored in a boxed `RoaringBitmap`.
    Bitmap(Box<RoaringBitmap>),
}

const _: () = assert!(std::mem::size_of::<PostingEntry>() == 16);

impl Default for PostingEntry {
    #[inline]
    fn default() -> Self {
        Self::Inline {
            ids: [0; 3],
            len: 0,
        }
    }
}

impl PostingEntry {
    #[inline]
    fn from_one(id: u32) -> Self {
        Self::Inline {
            ids: [id, 0, 0],
            len: 1,
        }
    }

    #[inline]
    fn from_bitmap(bm: RoaringBitmap) -> Self {
        let len = bm.len();
        if len <= 3 {
            let mut ids = [0u32; 3];
            for (i, id) in bm.iter().enumerate() {
                ids[i] = id;
            }
            Self::Inline {
                ids,
                len: len as u8,
            }
        } else {
            Self::Bitmap(Box::new(bm))
        }
    }

    #[inline]
    fn from_sorted_run_ex(run: &[u64], strictly_ascending: bool) -> Self {
        match run.len() {
            0 => Self::default(),
            1 => Self::from_one(run[0] as u32),
            2 => {
                let a = run[0] as u32;
                let b = run[1] as u32;
                if a < b {
                    Self::Inline {
                        ids: [a, b, 0],
                        len: 2,
                    }
                } else if a == b {
                    Self::from_one(a)
                } else {
                    Self::Inline {
                        ids: [b, a, 0],
                        len: 2,
                    }
                }
            }
            3 => {
                let a = run[0] as u32;
                let b = run[1] as u32;
                let c = run[2] as u32;
                if a < b && b < c {
                    Self::Inline {
                        ids: [a, b, c],
                        len: 3,
                    }
                } else {
                    let mut entry = Self::default();
                    entry.insert(a);
                    entry.insert(b);
                    entry.insert(c);
                    entry
                }
            }
            _ => {
                let strict =
                    strictly_ascending || run.windows(2).all(|w| (w[0] as u32) < (w[1] as u32));
                if strict {
                    Self::Bitmap(Box::new(bitmap_from_strict_sorted_run_with_prefix(
                        &[],
                        run,
                    )))
                } else {
                    let mut bm = RoaringBitmap::new();
                    bm.extend(run.iter().map(|&p| p as u32));
                    Self::from_bitmap(bm)
                }
            }
        }
    }

    #[cfg(test)]
    #[inline]
    fn from_sorted_run(run: &[u64]) -> Self {
        Self::from_sorted_run_ex(run, false)
    }

    #[inline]
    fn len(&self) -> u64 {
        match self {
            Self::Inline { len, .. } => u64::from(*len),
            Self::Bitmap(bm) => bm.len(),
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        match self {
            Self::Inline { len, .. } => *len == 0,
            Self::Bitmap(bm) => bm.is_empty(),
        }
    }

    #[inline]
    fn contains(&self, id: u32) -> bool {
        match self {
            Self::Inline { ids, len } => ids[..*len as usize].contains(&id),
            Self::Bitmap(bm) => bm.contains(id),
        }
    }

    #[inline]
    fn insert(&mut self, id: u32) {
        match self {
            Self::Inline { ids, len } => {
                let n = *len as usize;
                let mut pos = 0usize;
                while pos < n {
                    let cur = ids[pos];
                    if cur == id {
                        return;
                    }
                    if cur > id {
                        break;
                    }
                    pos += 1;
                }
                if n < 3 {
                    let mut j = n;
                    while j > pos {
                        ids[j] = ids[j - 1];
                        j -= 1;
                    }
                    ids[pos] = id;
                    *len = (n + 1) as u8;
                } else {
                    let mut bm = RoaringBitmap::new();
                    for &existing in &ids[..3] {
                        TrigramIndex::insert_id(&mut bm, existing);
                    }
                    TrigramIndex::insert_id(&mut bm, id);
                    *self = Self::Bitmap(Box::new(bm));
                }
            }
            Self::Bitmap(bm) => TrigramIndex::insert_id(bm, id),
        }
    }

    #[inline]
    fn append_run_ex(&mut self, run: &[u64], strictly_ascending: bool) {
        match self {
            Self::Inline { len, .. } if (*len as usize) + run.len() <= 3 => {
                for &p in run {
                    self.insert(p as u32);
                }
            }
            Self::Inline { ids, len } => {
                let n = *len as usize;
                if strictly_ascending && !run.is_empty() && (n == 0 || ids[n - 1] < run[0] as u32) {
                    *self = Self::Bitmap(Box::new(bitmap_from_strict_sorted_run_with_prefix(
                        &ids[..n],
                        run,
                    )));
                    return;
                }
                let mut bm = RoaringBitmap::new();
                for &existing in &ids[..n] {
                    TrigramIndex::insert_id(&mut bm, existing);
                }
                if bm.append(run.iter().map(|&p| p as u32)).is_err() {
                    bm.extend(run.iter().map(|&p| p as u32));
                }
                *self = Self::Bitmap(Box::new(bm));
            }
            Self::Bitmap(bm) => {
                if bm.append(run.iter().map(|&p| p as u32)).is_err() {
                    bm.extend(run.iter().map(|&p| p as u32));
                }
            }
        }
    }

    #[inline]
    fn remove(&mut self, id: u32) {
        match self {
            Self::Inline { ids, len } => {
                let n = *len as usize;
                if let Some(pos) = ids[..n].iter().position(|&x| x == id) {
                    for j in pos..n - 1 {
                        ids[j] = ids[j + 1];
                    }
                    *len = (n - 1) as u8;
                }
            }
            Self::Bitmap(bm) => {
                if bm.contains(id) {
                    bm.remove(id);
                }
            }
        }
    }

    #[inline]
    fn sub_assign_bitmap(&mut self, doomed: &RoaringBitmap) {
        match self {
            Self::Inline { ids, len } => {
                let n = *len as usize;
                let mut out = 0usize;
                for i in 0..n {
                    if !doomed.contains(ids[i]) {
                        ids[out] = ids[i];
                        out += 1;
                    }
                }
                *len = out as u8;
            }
            Self::Bitmap(bm) => {
                if bm.intersection_len(doomed) > 0 {
                    **bm -= doomed;
                }
            }
        }
    }

    #[inline]
    fn optimize(&mut self) {
        if let Self::Bitmap(bm) = self {
            if bm.len() > 3 {
                bm.optimize();
            }
        }
    }

    #[inline]
    fn to_bitmap(&self) -> RoaringBitmap {
        match self {
            Self::Inline { ids, len } => {
                let mut bm = RoaringBitmap::new();
                for &id in &ids[..*len as usize] {
                    TrigramIndex::insert_id(&mut bm, id);
                }
                bm
            }
            Self::Bitmap(bm) => (**bm).clone(),
        }
    }

    #[inline]
    fn to_cow(&self) -> Cow<'_, RoaringBitmap> {
        match self {
            Self::Inline { .. } => Cow::Owned(self.to_bitmap()),
            Self::Bitmap(bm) => Cow::Borrowed(bm),
        }
    }

    #[inline]
    fn to_posting(&self) -> Posting<'_> {
        match self {
            Self::Inline { ids, len } => Posting::Inline {
                ids: *ids,
                len: *len,
            },
            Self::Bitmap(bm) => Posting::from(bm.as_ref()),
        }
    }

    #[inline]
    fn union_into(&self, dst: &mut RoaringBitmap) {
        match self {
            Self::Inline { ids, len } => {
                for &id in &ids[..*len as usize] {
                    dst.insert(id);
                }
            }
            Self::Bitmap(bm) => {
                *dst |= bm.as_ref();
            }
        }
    }

    #[inline]
    fn intersect_into(&self, dst: &mut RoaringBitmap) {
        match self {
            Self::Inline { ids, len } => {
                let mut kept = [0u32; 3];
                let mut k = 0usize;
                for &id in &ids[..*len as usize] {
                    if dst.contains(id) {
                        kept[k] = id;
                        k += 1;
                    }
                }
                dst.clear();
                for &id in &kept[..k] {
                    TrigramIndex::insert_id(dst, id);
                }
            }
            Self::Bitmap(bm) => {
                *dst &= bm.as_ref();
            }
        }
    }

    #[cfg(test)]
    fn as_bitmap_mut(&mut self) -> &mut RoaringBitmap {
        if let Self::Inline { .. } = self {
            let bm = self.to_bitmap();
            *self = Self::Bitmap(Box::new(bm));
        }
        match self {
            Self::Bitmap(bm) => bm,
            Self::Inline { .. } => unreachable!(),
        }
    }

    #[inline]
    fn heap_bytes(&self) -> u64 {
        match self {
            Self::Inline { .. } => 0,
            Self::Bitmap(bm) => {
                std::mem::size_of::<RoaringBitmap>() as u64 + crate::heap_size::bitmap(bm)
            }
        }
    }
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
    shards: Vec<FxHashMap<Trigram, PostingEntry>>,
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
    // How many heap trigrams the base lacks (`num_trigrams`), or
    // `UNCOUNTED`. Counting walks every heap list, and with saves off the
    // heap only grows; `/api/status` and MCP `index_status` ask on every
    // call. Every method that changes the heap or the base clears it.
    heap_only: AtomicUsize,
}

const UNCOUNTED: usize = usize::MAX;

/// A trigram's three bytes as one 24-bit number.
#[inline]
fn trigram_key(t: &Trigram) -> usize {
    let [a, b, c] = t.0;
    (usize::from(a) << 16) | (usize::from(b) << 8) | usize::from(c)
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
    /// One bit per possible trigram (2^24, 2 MB), set for the base's:
    /// built on first use, shared by the clones `void` makes.
    trigram_bits: Arc<std::sync::OnceLock<Box<[u64]>>>,
}

impl Base {
    /// Whether the base has a list for `trigram`.
    fn has_trigram(&self, trigram: &Trigram) -> bool {
        let bits = self.trigram_bits.get_or_init(|| {
            let mut bits = vec![0u64; (1 << 24) / 64].into_boxed_slice();
            for e in self.postings.entries() {
                let k = trigram_key(&e.trigram);
                bits[k >> 6] |= 1 << (k & 63);
            }
            bits
        });
        let k = trigram_key(trigram);
        bits[k >> 6] & (1 << (k & 63)) != 0
    }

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
            heap_only: AtomicUsize::new(UNCOUNTED),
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
            .map(|m| h::map(m) + m.values().map(PostingEntry::heap_bytes).sum::<u64>())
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
        self.heap_only.store(UNCOUNTED, Ordering::Release);
        *self.base.write().unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(Base {
            postings: Arc::new(postings),
            ids,
            void: RoaringBitmap::new(),
            trigram_bits: Default::default(),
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
        *self.heap_only.get_mut() = UNCOUNTED;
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

    fn list_mut(&mut self, trigram: Trigram) -> &mut PostingEntry {
        *self.heap_only.get_mut() = UNCOUNTED;
        self.shards[shard_of(&trigram)].entry(trigram).or_default()
    }

    /// Add a document to the index
    pub fn add_document(&mut self, doc_id: u32, content: &str) {
        *self.heap_only.get_mut() = UNCOUNTED;
        self.settle();
        self.void([doc_id]);
        let trigrams = extract_unique_trigrams_vec(content);
        if !trigrams.is_empty() {
            for trigram in trigrams {
                self.list_mut(trigram).insert(doc_id);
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
        if lower >= 64 {
            let per_shard = (lower / SHARDS).saturating_add(4);
            for map in &mut self.shards {
                if map.capacity() < map.len() + per_shard {
                    map.reserve(per_shard);
                }
            }
        }
        let mut any = false;
        for trigram in iter {
            any = true;
            self.list_mut(trigram).insert(doc_id);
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
    ///
    /// Callers name `C` (`add_documents::<Vec<Trigram>>(&docs)`): left to
    /// inference, the `for<'a> &'a C: IntoIterator` bound overflows on macOS,
    /// where objc2 (via notify and sysinfo) adds a recursive
    /// `IntoIterator for &Retained<T>` impl.
    pub fn add_documents<C>(&mut self, docs: &[(u32, C)])
    where
        C: Sync,
        for<'a> &'a C: IntoIterator<Item = &'a Trigram>,
    {
        use rayon::prelude::*;
        if docs.is_empty() {
            return;
        }
        *self.heap_only.get_mut() = UNCOUNTED;
        self.settle();
        self.void(docs.iter().map(|(id, _)| *id));
        // Direct sequential path for small batches (single-file `index_file`,
        // incremental watcher updates): avoids two Rayon barriers and
        // allocating/dropping 64 per-shard scratch Vecs per file.
        if docs.len() <= 4 {
            let est_total: usize = docs
                .iter()
                .map(|(_, trigrams)| trigrams.into_iter().size_hint().0)
                .sum();
            if est_total < 8192 {
                for (id, trigrams) in docs {
                    let doc_id = *id;
                    for &t in trigrams {
                        self.shards[shard_of(&t)]
                            .entry(t)
                            .or_default()
                            .insert(doc_id);
                    }
                    Self::insert_id(&mut self.shard_docs, doc_id);
                    Self::insert_id(&mut self.all_docs, doc_id);
                }
                return;
            }
        }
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
                            map.entry(t).or_default().insert(packed as u32);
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
                        let run = &buf[start..i];
                        match map.entry(t) {
                            std::collections::hash_map::Entry::Vacant(e) => {
                                e.insert(PostingEntry::from_sorted_run_ex(run, docs_ascending));
                            }
                            std::collections::hash_map::Entry::Occupied(mut e) => {
                                e.get_mut().append_run_ex(run, docs_ascending);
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
        *self.heap_only.get_mut() = UNCOUNTED;
        use rayon::prelude::*;
        self.settle();
        self.void([doc_id]);
        if self.shard_docs.remove(doc_id) && !self.shards_empty() {
            let total_lists: usize = self.shards.iter().map(FxHashMap::len).sum();
            if total_lists < 16_384 {
                for map in &mut self.shards {
                    for docs in map.values_mut() {
                        docs.remove(doc_id);
                    }
                }
            } else {
                self.shards.par_iter_mut().for_each(|map| {
                    for docs in map.values_mut() {
                        docs.remove(doc_id);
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
        *self.heap_only.get_mut() = UNCOUNTED;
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
                        docs.sub_assign_bitmap(doomed);
                    }
                }
            } else {
                self.shards.par_iter_mut().for_each(|map| {
                    for docs in map.values_mut() {
                        docs.sub_assign_bitmap(doomed);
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
        *self.heap_only.get_mut() = UNCOUNTED;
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
                if docs.is_empty() {
                    return false;
                }
                docs.optimize();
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
                        mapped.map_or(0, |e| u64::from(e.len)) + heap.map_or(0, PostingEntry::len);
                    seen[count] = t;
                    lookups[count] = (est, mapped, heap);
                    count += 1;
                }
                return Self::intersect_mapped(base_ref, &mut lookups[..count]);
            } else {
                let mut entries: [Option<&PostingEntry>; 32] = [None; 32];
                for w in bytes.windows(3) {
                    let t = Trigram([w[0], w[1], w[2]]);
                    if seen[..count].contains(&t) {
                        continue;
                    }
                    let Some(docs) = self.shards[shard_of(&t)].get(&t) else {
                        return RoaringBitmap::new();
                    };
                    seen[count] = t;
                    entries[count] = Some(docs);
                    count += 1;
                }
                let slice = &mut entries[..count];
                slice.sort_unstable_by_key(|b| b.unwrap().len());
                let mut result = slice[0].unwrap().to_bitmap();
                for b in &slice[1..] {
                    b.unwrap().intersect_into(&mut result);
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
            let mut entries: Vec<&PostingEntry> = Vec::with_capacity(unique_trigrams.len());
            for trigram in &unique_trigrams {
                match self.shards[shard_of(trigram)].get(trigram) {
                    Some(docs) => entries.push(docs),
                    None => return RoaringBitmap::new(),
                }
            }
            entries.sort_unstable_by_key(|b| b.len());
            let mut result = entries[0].to_bitmap();
            for &entry in &entries[1..] {
                entry.intersect_into(&mut result);
                if result.is_empty() {
                    return result;
                }
            }
            return result;
        };

        // Mapped base present: look up every trigram's directory entry and heap
        // list BEFORE decoding any bitmap, so a missing trigram returns at once
        // without decoding anything, and smallest lists are decoded first.
        let mut lookups: Vec<(u64, Option<&DirEntry>, Option<&PostingEntry>)> =
            Vec::with_capacity(unique_trigrams.len());
        for trigram in &unique_trigrams {
            let heap = self.shards[shard_of(trigram)].get(trigram);
            let mapped = base_ref.postings.find(*trigram);
            if heap.is_none() && mapped.is_none() {
                return RoaringBitmap::new();
            }
            // Estimate size for ordering: mapped serialized byte length plus
            // heap cardinality (small lists first for early empty exit).
            let est = mapped.map_or(0, |e| u64::from(e.len)) + heap.map_or(0, PostingEntry::len);
            lookups.push((est, mapped, heap));
        }
        Self::intersect_mapped(base_ref, &mut lookups)
    }

    /// The documents in every list of `lookups`. Each document is read
    /// from one side: the mapped base (when it is not void there) or the
    /// heap (a document added since the file was written is voided in the
    /// base as it is added; after a [`Self::rebase`] the heap lists are in
    /// the base too, with the same documents). So the answer is the base
    /// lists' intersection without the void documents, united with the heap
    /// lists' intersection, and the void set is taken out once rather than
    /// from every list: it grows with every change since the file was
    /// written, and taking it out of every list made searches slower the
    /// longer a server ran between saves.
    fn intersect_mapped(
        base_ref: &Base,
        lookups: &mut [(u64, Option<&DirEntry>, Option<&PostingEntry>)],
    ) -> RoaringBitmap {
        lookups.sort_unstable_by_key(|&(est, _, _)| est);

        // `None`: no list read yet on that side; a side that comes up
        // empty (or misses a trigram) stops being read.
        let mut mapped_acc: Option<RoaringBitmap> = None;
        let mut mapped_done = false;
        let mut heap_acc: Option<RoaringBitmap> = None;
        let mut heap_done = false;
        for &(_, mapped, heap) in lookups.iter() {
            if !mapped_done {
                match mapped {
                    None => mapped_done = true,
                    Some(e) => {
                        let docs = base_ref.postings.decode(e);
                        let acc = match mapped_acc.take() {
                            None => docs,
                            Some(mut acc) => {
                                acc &= &docs;
                                acc
                            }
                        };
                        if acc.is_empty() {
                            mapped_done = true;
                        } else {
                            mapped_acc = Some(acc);
                        }
                    }
                }
                if mapped_done {
                    mapped_acc = None;
                }
            }
            if !heap_done {
                match heap {
                    None => heap_done = true,
                    Some(docs) => {
                        let acc = match heap_acc.take() {
                            None => docs.to_bitmap(),
                            Some(mut acc) => {
                                docs.intersect_into(&mut acc);
                                acc
                            }
                        };
                        if acc.is_empty() {
                            heap_done = true;
                        } else {
                            heap_acc = Some(acc);
                        }
                    }
                }
                if heap_done {
                    heap_acc = None;
                }
            }
            if mapped_done && heap_done {
                return RoaringBitmap::new();
            }
        }
        let mut result = mapped_acc.unwrap_or_default();
        if !result.is_empty() && !base_ref.void.is_empty() {
            result -= &base_ref.void;
        }
        if let Some(heap) = heap_acc {
            result |= heap;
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
                    docs.union_into(&mut result);
                }
                let t2 = Trigram([c, a, b]);
                if t2 != t1 {
                    if let Some(docs) = self.shards[shard_of(&t2)].get(&t2) {
                        docs.union_into(&mut result);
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
            (None, Some(docs)) => Some(docs.to_cow()),
            (Some(mut docs), heap) => {
                if let Some(heap) = heap {
                    heap.union_into(&mut docs);
                }
                Some(Cow::Owned(docs))
            }
        }
    }

    /// Get total number of trigrams in the index
    ///
    /// With a mapped base, the heap's trigrams that the base lacks are
    /// counted by a bit test each (`Base::has_trigram`), not a search of
    /// the base's directory: `/api/status` and MCP `index_status` read this
    /// count, and the heap grows with every change until the next save.
    /// The heap's share is counted once per change, not once per call.
    pub fn num_trigrams(&self) -> usize {
        match self.base() {
            None => self.shards.iter().map(|m| m.len()).sum(),
            // Every heap list is in the base (see `rebase`).
            Some(base) if self.shards_in_base.load(Ordering::Acquire) => base.postings.len(),
            Some(base) => {
                let mut extra = self.heap_only.load(Ordering::Acquire);
                if extra == UNCOUNTED {
                    extra = self
                        .shards
                        .iter()
                        .flat_map(|m| m.keys())
                        .filter(|t| !base.has_trigram(t))
                        .count();
                    self.heap_only.store(extra, Ordering::Release);
                }
                base.postings.len() + extra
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
            return Box::new(heap.map(|(t, docs)| (*t, docs.to_cow())));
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
                    .map(|(t, docs)| (*t, docs.to_cow())),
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
            return heap.filter_map(|(t, docs)| f(*t, docs.to_cow())).collect();
        };
        let mapped = base.postings.entries().par_iter().map(|e| {
            let docs = self.list(Some(&base), &e.trigram).expect("listed");
            (e.trigram, docs)
        });
        mapped
            .chain(
                heap.filter(|(t, _)| base.postings.find(**t).is_none())
                    .map(|(t, docs)| (*t, docs.to_cow())),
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
        self.with_postings_to_save_with_region(|postings, _| save(postings))
    }

    /// Like [`Self::with_postings_to_save`], also passing the backing mapped
    /// bitmaps region (when a mapped base exists) so the writer can coalesce
    /// adjacent unchanged `Posting::Bytes` runs without copying.
    pub fn with_postings_to_save_with_region<R>(
        &self,
        save: impl FnOnce(Vec<(Trigram, Posting<'_>)>, Option<&[u8]>) -> R,
    ) -> R {
        use rayon::prelude::*;
        let heap = self.shards.par_iter().flat_map(|m| m.par_iter());
        let Some(base) = self.base() else {
            return save(
                heap.map(|(t, docs)| (*t, docs.to_posting())).collect(),
                None,
            );
        };
        // Pre-group small void sets by high 16-bit container key so unchanged
        // mapped lists can be verified disjoint directly in the mmap without
        // decoding a `RoaringBitmap` onto the heap.
        let void_groups: Option<Vec<(u16, Vec<u16>)>> = if !base.void.is_empty()
            && base.void.len() <= faults::limit(Limit::SaveVoidGroups, 4096) as u64
        {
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
        let total_heap: usize = self.shards.iter().map(FxHashMap::len).sum();
        // When only a small delta sits on the heap (the normal incremental save
        // case: hundreds of heap trigrams vs 350k+ mapped entries), a 4 KB
        // L1-resident bitset filters out >98% of mapped entries in 2
        // instructions instead of probing `FxHashMap` 350k times.
        let heap_bloom: Option<Box<[u64; 512]>> =
            if total_heap > 0 && total_heap <= faults::limit(Limit::SaveHeapBloom, 8192) {
                let mut bloom = Box::new([0u64; 512]);
                for m in self.shards.iter() {
                    for t in m.keys() {
                        let h = t.as_u32().wrapping_mul(0x9E37_79B9);
                        let bit = (h >> 17) as usize; // 15 bits -> 0..32768
                        bloom[bit >> 6] |= 1u64 << (bit & 63);
                    }
                }
                Some(bloom)
            } else {
                None
            };
        let bloom_ref = heap_bloom.as_deref();
        let region = base.postings.region_bytes();
        let mapped = base.postings.entries().par_iter().map(|e| {
            let heap = if total_heap == 0 {
                None
            } else if let Some(bloom) = bloom_ref {
                let h = e.trigram.as_u32().wrapping_mul(0x9E37_79B9);
                let bit = (h >> 17) as usize;
                if (bloom[bit >> 6] & (1u64 << (bit & 63))) == 0 {
                    None
                } else {
                    self.shards[shard_of(&e.trigram)].get(&e.trigram)
                }
            } else {
                self.shards[shard_of(&e.trigram)].get(&e.trigram)
            };
            let entry_bytes = &region[e.offset as usize..e.offset as usize + e.len as usize];
            let unchanged = match heap {
                None => {
                    base.void.is_empty()
                        || void_groups.as_deref().is_some_and(|g| {
                            super::persistence::serialized_is_disjoint_grouped(entry_bytes, g)
                                == Some(true)
                        })
                }
                Some(PostingEntry::Inline { ids, len }) => {
                    let vg = void_groups.as_deref().unwrap_or(&[]);
                    (base.void.is_empty() || void_groups.is_some())
                        && super::persistence::serialized_unchanged_after_update_ids(
                            entry_bytes,
                            vg,
                            &ids[..*len as usize],
                        ) == Some(true)
                }
                Some(PostingEntry::Bitmap(h)) => {
                    let vg = void_groups.as_deref().unwrap_or(&[]);
                    (base.void.is_empty() || void_groups.is_some())
                        && super::persistence::serialized_unchanged_after_update(entry_bytes, vg, h)
                            == Some(true)
                }
            };
            let posting = if unchanged {
                Posting::Bytes(entry_bytes)
            } else {
                // One `is_disjoint` against the void costs less than looking
                // each void id up in the list, even for a handful of ids: a
                // per-id `remove` made `index_save` 8% dearer after 20 watcher
                // updates on tokio + Django (callgrind, 2026-12-09).
                let mut raw = base.postings.decode(e);
                if heap.is_none() && raw.is_disjoint(&base.void) {
                    Posting::Bytes(entry_bytes)
                } else {
                    raw -= &base.void;
                    if let Some(heap) = heap {
                        heap.union_into(&mut raw);
                    }
                    Posting::from(raw)
                }
            };
            (e.trigram, posting)
        });
        let postings = if total_heap == 0 {
            mapped.collect()
        } else {
            mapped
                .chain(
                    heap.filter(|(t, _)| base.postings.find(**t).is_none())
                        .map(|(t, docs)| (*t, docs.to_posting())),
                )
                .collect()
        };
        save(postings, Some(region))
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
    pub fn lists(&self) -> impl Iterator<Item = (&Trigram, Cow<'_, RoaringBitmap>)> {
        self.shards
            .iter()
            .flat_map(|m| m.iter().map(|(t, docs)| (t, docs.to_cow())))
    }

    /// One posting list as queries see it, for tests.
    #[cfg(test)]
    pub(crate) fn posting(&self, trigram: &Trigram) -> Option<Cow<'_, RoaringBitmap>> {
        self.list(self.base().as_deref(), trigram)
    }

    /// [`Self::search`] the simple way, for tests: every trigram's list as
    /// queries see it (the void taken out of each), intersected.
    #[cfg(test)]
    pub(crate) fn search_reference(&self, query: &str) -> RoaringBitmap {
        let base = self.base();
        let mut out: Option<RoaringBitmap> = None;
        for t in extract_unique_trigrams_vec(query) {
            let Some(docs) = self.list(base.as_deref(), &t) else {
                return RoaringBitmap::new();
            };
            match &mut out {
                None => out = Some(docs.into_owned()),
                Some(acc) => *acc &= &*docs,
            }
        }
        out.unwrap_or_default()
    }

    /// [`Self::num_trigrams`] the simple way, for tests: a search of the
    /// base's directory per heap list.
    #[cfg(test)]
    pub(crate) fn num_trigrams_reference(&self) -> usize {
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

    /// One posting list, to corrupt on purpose in tests of the self-check.
    #[cfg(test)]
    pub(crate) fn posting_mut(&mut self, trigram: &Trigram) -> Option<&mut RoaringBitmap> {
        *self.heap_only.get_mut() = UNCOUNTED;
        self.shards[shard_of(trigram)]
            .get_mut(trigram)
            .map(PostingEntry::as_bitmap_mut)
    }

    /// Restore the index from persisted posting lists.
    /// The documents are taken from the posting lists; call
    /// [`Self::set_documents`] when some may have no trigram.
    pub fn from_trigram_map(lists: impl IntoIterator<Item = (Trigram, RoaringBitmap)>) -> Self {
        use rayon::prelude::*;
        // Sort into shards by moving (no hashing), then build every shard's
        // table and the union of all lists in parallel: on load this runs
        // over every posting list.
        let mut buckets: Vec<Vec<(Trigram, PostingEntry)>> =
            (0..SHARDS).map(|_| Vec::new()).collect();
        for (trigram, docs) in lists {
            buckets[shard_of(&trigram)].push((trigram, PostingEntry::from_bitmap(docs)));
        }
        let shards: Vec<FxHashMap<Trigram, PostingEntry>> = buckets
            .into_par_iter()
            .map(|bucket| bucket.into_iter().collect())
            .collect();
        let all_docs = shards
            .par_iter()
            .map(|map| {
                let mut all = RoaringBitmap::new();
                for docs in map.values() {
                    docs.union_into(&mut all);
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
        batch.add_documents::<FxHashSet<Trigram>>(&docs[..250]);
        batch.add_documents::<FxHashSet<Trigram>>(&docs[250..]);
        assert_eq!(one.num_trigrams(), batch.num_trigrams());
        for (t, docs) in one.lists() {
            assert_eq!(batch.posting(t).as_deref(), Some(docs.as_ref()), "{t:?}");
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
        index.add_documents::<Vec<Trigram>>(&batch1);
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
        index.add_documents::<Vec<Trigram>>(&batch2);
        assert!(index.search("updated_marker_10").contains(10));
        assert_eq!(index.search("common_prefix_alpha").len(), 350);

        // Remove doc and confirm shard_docs tracking
        index.remove_document(10);
        assert!(!index.search("updated_marker_10").contains(10));
        // Second removal of same doc is a clean no-op
        index.remove_document(10);
        assert!(!index.search("common_prefix_alpha").contains(10));
    }

    #[test]
    fn test_posting_entry_inline_and_promotion() {
        let mut e = PostingEntry::default();
        assert!(e.is_empty());
        assert_eq!(e.len(), 0);

        // Out-of-order and duplicate inserts stay sorted & inline up to 3.
        e.insert(20);
        e.insert(20);
        e.insert(5);
        e.insert(12);
        assert_eq!(e.len(), 3);
        assert!(matches!(
            e,
            PostingEntry::Inline {
                ids: [5, 12, 20],
                len: 3
            }
        ));
        assert!(e.contains(5) && e.contains(12) && e.contains(20) && !e.contains(7));

        // 4th distinct ID promotes to Bitmap.
        e.insert(1);
        assert_eq!(e.len(), 4);
        assert!(matches!(e, PostingEntry::Bitmap(_)));
        assert!(e.contains(1) && e.contains(20));

        // Removal on Inline and Bitmap.
        let mut inline = PostingEntry::from_sorted_run(&[3, 3, 9, 15]);
        assert!(matches!(
            inline,
            PostingEntry::Inline {
                ids: [3, 9, 15],
                len: 3
            }
        ));
        inline.remove(9);
        inline.remove(9);
        assert!(matches!(
            inline,
            PostingEntry::Inline {
                ids: [3, 15, _],
                len: 2
            }
        ));

        // Intersection and union with RoaringBitmap.
        let mut other = RoaringBitmap::from_iter([1u32, 3, 15, 99]);
        inline.intersect_into(&mut other);
        assert_eq!(other.iter().collect::<Vec<_>>(), vec![3, 15]);
        let mut dest = RoaringBitmap::from_iter([100u32]);
        inline.union_into(&mut dest);
        assert_eq!(dest.iter().collect::<Vec<_>>(), vec![3, 15, 100]);

        // Bulk sorted run > 3 promotes directly to Bitmap.
        let big = PostingEntry::from_sorted_run(&[1, 2, 2, 3, 4, 5, 5, 9]);
        assert!(matches!(big, PostingEntry::Bitmap(_)));
        assert_eq!(big.len(), 6);
    }

    #[test]
    fn test_trigram_avx2_chunk_boundary_parity() {
        for len in [63, 64, 65, 4094, 4095, 4096, 4097, 4098, 8200] {
            let mut s = String::with_capacity(len);
            for i in 0..len {
                let c = match i % 7 {
                    0 => b'A' + ((i / 7) % 26) as u8,
                    1 => b'a' + ((i * 3) % 26) as u8,
                    2 => b'0' + (i % 10) as u8,
                    3 => b'_',
                    4 => b' ',
                    5 => b'Z' - ((i / 5) % 26) as u8,
                    _ => b'\n',
                };
                s.push(c as char);
            }
            let mut fast = extract_unique_trigrams_lowercase_pair("Stem", &s, true);
            let mut slow = extract_unique_trigrams_lowercase_pair("Stem", &s, false);
            fast.sort_unstable_by_key(|t| t.0);
            slow.sort_unstable_by_key(|t| t.0);
            assert_eq!(fast, slow, "trigram parity mismatch at len={len}");
        }
    }

    #[test]
    fn test_bitmap_from_strict_sorted_run_parity() {
        let trig = Trigram(*b"abc").as_u32() as u64;
        let pack =
            |ids: &[u32]| -> Vec<u64> { ids.iter().map(|&id| (trig << 32) | id as u64).collect() };

        // Array containers (4, 100, exact 4096 boundary)
        let small: Vec<u32> = vec![0, 5, 19, 42];
        let medium: Vec<u32> = (0..100u32).map(|i| i * 3 + 1).collect();
        let exact_4096: Vec<u32> = (0..4096u32).map(|i| i * 2).collect();
        // Bitmap container (> 4096 in one container)
        let dense_4097: Vec<u32> = (0..4097u32).map(|i| i * 2).collect();
        let dense_10k: Vec<u32> = (0..10_000u32).map(|i| i * 3).collect();
        // Multi-container mix: array + bitmap + array across high keys 0, 1, 2
        let mut multi: Vec<u32> = vec![1, 7, 13, 29];
        multi.extend((0..5000u32).map(|i| 65_536 + i * 2));
        multi.extend([131_072 + 4, 131_072 + 99, 131_072 + 500, 131_072 + 999]);

        for (name, ids) in [
            ("small_4", small),
            ("medium_100", medium),
            ("exact_4096", exact_4096),
            ("dense_4097", dense_4097),
            ("dense_10k", dense_10k),
            ("multi_container", multi),
        ] {
            let run = pack(&ids);
            let got = bitmap_from_strict_sorted_run_with_prefix(&[], &run);
            let expected: RoaringBitmap = ids.iter().copied().collect();
            assert_eq!(got, expected, "bitmap mismatch for {name}");

            // Also test Inline->Bitmap promotion with 2-element prefix.
            let prefix = &ids[..2];
            let tail = pack(&ids[2..]);
            let got_prefixed = bitmap_from_strict_sorted_run_with_prefix(prefix, &tail);
            assert_eq!(
                got_prefixed, expected,
                "prefixed bitmap mismatch for {name}"
            );
        }
    }

    #[test]
    fn test_with_postings_to_save_bloom_and_mapped_parity() {
        let dir = tempfile::TempDir::new().unwrap();
        let path1 = dir.path().join("idx1.bin");
        let path2 = dir.path().join("idx2.bin");

        let mut live = TrigramIndex::new();
        let mut reference = TrigramIndex::new();
        let batch: Vec<(u32, Vec<Trigram>)> = (0..64u32)
            .map(|id| {
                let s = format!(
                    "pub fn alpha_{id}() {{ shared_token_xyz; group_{}; }}",
                    id % 8
                );
                reference.add_document(id, &s.to_lowercase());
                (id, extract_unique_trigrams_lowercase_pair("", &s, true))
            })
            .collect();
        live.add_documents::<Vec<Trigram>>(&batch);
        live.finalize();

        let meta = crate::index::PersistedIndex::new(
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

        let mapped = live
            .with_postings_to_save_with_region(|postings, region| {
                meta.save_and_map_postings(&path1, postings, region)
            })
            .unwrap();
        if let Some(mapped) = mapped {
            live.rebase(mapped, 64);
        }

        // Incremental mutation on top of mapped base: remove 1 doc, update 1 doc, add 1 new doc.
        live.remove_document(5);
        reference.remove_document(5);
        live.remove_document(10);
        reference.remove_document(10);
        live.add_document(
            10,
            "pub fn alpha_10() { shared_token_xyz; brand_new_delta; }",
        );
        reference.add_document(
            10,
            "pub fn alpha_10() { shared_token_xyz; brand_new_delta; }",
        );
        live.add_document(64, "fn added_after_rebase() { brand_new_delta; }");
        reference.add_document(64, "fn added_after_rebase() { brand_new_delta; }");

        // Save again (exercises Bloom filter + coalesced mapped bytes + new heap tail).
        let mapped2 = live
            .with_postings_to_save_with_region(|postings, region| {
                meta.save_and_map_postings(&path2, postings, region)
            })
            .unwrap();
        if let Some(mapped2) = mapped2 {
            live.rebase(mapped2, 65);
        }

        for q in [
            "shared_token_xyz",
            "alpha_5",
            "alpha_10",
            "brand_new_delta",
            "added_after_rebase",
            "group_2",
        ] {
            assert_eq!(live.search(q), reference.search(q), "mismatch for {q:?}");
        }
    }
}
