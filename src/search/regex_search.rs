//! Regex search with trigram acceleration.
//!
//! This module provides regex search that uses trigram pre-filtering to avoid
//! scanning all files. It extracts literal strings from regex patterns and uses
//! them for trigram-based candidate filtering.

use anyhow::Result;
use regex::Regex;

/// Compiled-program size cap for user regexes (bytes). Patterns such as
/// `(a{1000}){1000}` would otherwise compile into hundreds of megabytes; the
/// `regex` crate rejects anything over this limit at build time, which the
/// API surfaces as a 400.
const REGEX_SIZE_LIMIT: usize = 4 * 1024 * 1024;
/// Per-thread lazy DFA cache cap (bytes).
const REGEX_DFA_SIZE_LIMIT: usize = 2 * 1024 * 1024;
use regex_syntax::hir::{Hir, HirKind, Literal};

/// Fast deterministic byte-level matchers compiled directly from the regex HIR
/// for common line-mode patterns (pure literals, case-insensitive ASCII literals,
/// and non-backtracking ASCII literal/class chains).
#[derive(Debug)]
pub enum FastRegexPath {
    /// Exact case-sensitive literal (non-empty, no `\n`/`\r`, no look-around).
    ExactSensitive {
        literal: String,
        finder: memchr::memmem::Finder<'static>,
    },
    /// Exact ASCII case-insensitive literal (lowercase ASCII, non-empty, no
    /// `\n`/`\r`, no look-around). Runs through the AVX2 raw-byte scanner.
    ExactAsciiCi { lower: String },
    /// Non-backtracking ASCII chain anchored on a leading literal (e.g. `fn\s+\w+\(`).
    /// Falls back to `regex` only if a non-ASCII byte is touched by a non-ASCII class.
    PrefixChain(AsciiChain),
    /// Non-backtracking ASCII chain anchored on a trailing literal disjoint from
    /// all earlier atoms (e.g. `[a-z]+_[a-z]+_[a-z]+\(`).
    /// Falls back to `regex` only if a non-ASCII byte is touched by a non-ASCII class.
    SuffixChain(AsciiChain),
}

impl FastRegexPath {
    /// Fast exact check whether `s` (a single line or symbol name, no `\n`) matches.
    #[inline]
    pub fn is_match_str(&self, s: &str, regex: &Regex) -> bool {
        let bytes = s.as_bytes();
        match self {
            Self::ExactSensitive { finder, .. } => finder.find(bytes).is_some(),
            Self::ExactAsciiCi { .. } => regex.is_match(s),
            Self::PrefixChain(chain) => {
                if bytes.len() < chain.min_total_len {
                    return false;
                }
                if memchr::memchr(chain.anchor_byte, bytes).is_none() {
                    return false;
                }
                match chain.is_match_prefix_line(bytes) {
                    Some(b) => b,
                    None => regex.is_match(s),
                }
            }
            Self::SuffixChain(chain) => {
                if bytes.len() < chain.min_total_len {
                    return false;
                }
                if memchr::memchr(chain.anchor_byte, bytes).is_none() {
                    return false;
                }
                match chain.is_match_suffix_line(bytes) {
                    Some(b) => b,
                    None => regex.is_match(s),
                }
            }
        }
    }
}

/// One atom of an [`AsciiChain`] during HIR flattening.
#[derive(Debug, Clone)]
pub enum ChainAtom {
    /// Non-empty pure ASCII literal bytes (never contains `\n` or `\r`).
    Literal(Vec<u8>),
    /// Greedy repetition of an ASCII byte class (`0..128`, never includes `\n` or `\r`).
    ClassRep {
        mask: [u64; 2],
        min: usize,
        max: Option<usize>,
        /// True when the original regex class matches ONLY ASCII (`<= 0x7F`)
        /// other than `\r`: no byte needs the full regex.
        ascii_only: bool,
        /// True when the class also accepts `\r`, which `mask` leaves out.
        takes_cr: bool,
    },
}

/// Precompiled matching step with a 256-byte lookup table (`0` = no match,
/// `1` = ASCII match, `2` = non-ASCII byte in a Unicode class -> fallback).
#[derive(Debug, Clone)]
pub enum ChainStep {
    Byte(u8),
    Bytes(Vec<u8>),
    /// Contiguous pure-ASCII byte range `lo..=lo+span` (`b.wrapping_sub(lo) <= span`):
    /// zero memory lookups in tight forward/backward loops (e.g. `[a-z]+`, `[0-9]+`).
    ClassPlusRange {
        lo: u8,
        span: u8,
        min: usize,
    },
    /// Pure-ASCII class (`table` only contains `0` or `1`, never `2`).
    ClassPlusAscii {
        table: Box<[u8; 256]>,
        min: usize,
    },
    /// Unicode class (`table` contains `2` for bytes `>= 0x80`).
    ClassPlusUnicode {
        table: Box<[u8; 256]>,
        min: usize,
    },
    /// Pure-ASCII bounded class (`table` only contains `0` or `1`, never `2`).
    ClassBoundedAscii {
        table: Box<[u8; 256]>,
        min: usize,
        max: usize,
    },
    /// Unicode bounded class (`table` contains `2` for bytes `>= 0x80`).
    ClassBoundedUnicode {
        table: Box<[u8; 256]>,
        min: usize,
        max: usize,
    },
}

/// Result of matching a forward tail or backward head of an [`AsciiChain`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainMatch {
    Matched(usize),
    NoMatch,
    /// Encountered a byte `>= 0x80` on a class that also accepts non-ASCII
    /// characters; caller must fall back to the full `regex::Regex`.
    NonAscii,
}

/// Non-backtracking pure-ASCII literal/class chain.
#[derive(Debug)]
pub struct AsciiChain {
    pub atoms: Vec<ChainAtom>,
    /// Prebuilt `memmem` finder for the anchor literal (first atom for
    /// `PrefixChain`, last atom for `SuffixChain`).
    pub anchor_finder: memchr::memmem::Finder<'static>,
    /// Length and first two bytes of the anchor literal.
    pub anchor_len: usize,
    pub anchor_byte: u8,
    pub anchor_byte2: u8,
    /// Whether the anchor literal can overlap itself (e.g. `"aa"` or `"aba"`).
    /// When false, non-overlapping `find_iter` visits every occurrence.
    pub anchor_self_overlaps: bool,
    /// Minimum total byte length of any match of the chain.
    pub min_total_len: usize,
    /// Minimum byte length of all atoms before the anchor (`SuffixChain`) or
    /// after the anchor (`PrefixChain`).
    pub min_other_len: usize,
    /// Precompiled steps after the anchor (for `PrefixChain`) or before the
    /// anchor in reverse order (for `SuffixChain`).
    pub steps: Vec<ChainStep>,
    /// 256-byte lookup table for the byte immediately adjacent to the anchor
    /// (last byte of `atoms[len - 2]` for `SuffixChain`, first byte of
    /// `atoms[1]` for `PrefixChain`): `0` = reject, `1` = continue, `2` = NonAscii.
    pub adj_table: Box<[u8; 256]>,
    /// When the adjacent byte condition is a contiguous pure-ASCII range
    /// `lo..=lo+span` (`span <= 126`, no non-ASCII fallback), stores `(lo, span)`
    /// for fused AVX2 anchor+adjacent scanning.
    pub adj_range: Option<(u8, u8)>,
    /// Optional mandatory ASCII byte from `steps` distinct from `anchor_byte`
    /// (e.g. `b'_'` in `[a-z]+_[a-z]+_[a-z]+\(`) for upfront whole-file skip.
    pub required_byte: Option<u8>,
}

impl AsciiChain {
    /// Whether `bytes[pos]` is the `\r` of a line ending. A class that
    /// accepts `\r` stops there; any other `\r` is text, and like a
    /// non-ASCII byte sends the file to the full regex.
    #[inline]
    pub fn cr_ends_line(bytes: &[u8], pos: usize) -> bool {
        bytes[pos] == b'\r' && bytes.get(pos + 1).is_none_or(|&next| next == b'\n')
    }

    #[inline(always)]
    pub fn mask_has(mask: [u64; 2], b: u8) -> bool {
        if b >= 128 {
            return false;
        }
        (mask[(b >> 6) as usize] & (1u64 << (b & 63))) != 0
    }

    fn contiguous_ascii_range(mask: [u64; 2]) -> Option<(u8, u8)> {
        let total = mask[0].count_ones() + mask[1].count_ones();
        if total == 0 {
            return None;
        }
        let lo = if mask[0] != 0 {
            mask[0].trailing_zeros()
        } else {
            64 + mask[1].trailing_zeros()
        };
        let hi = if mask[1] != 0 {
            127 - mask[1].leading_zeros()
        } else {
            63 - mask[0].leading_zeros()
        };
        if hi - lo + 1 == total {
            Some((lo as u8, (hi - lo) as u8))
        } else {
            None
        }
    }

    fn build_class_table(mask: [u64; 2], ascii_only: bool, takes_cr: bool) -> Box<[u8; 256]> {
        let mut table = Box::new([0u8; 256]);
        for b in 0..128u8 {
            if Self::mask_has(mask, b) {
                table[b as usize] = 1;
            }
        }
        if !ascii_only {
            for slot in &mut table[128..256] {
                *slot = 2;
            }
        }
        if takes_cr {
            table[b'\r' as usize] = 2;
        }
        table
    }

    fn build_byte_table(byte: u8) -> Box<[u8; 256]> {
        let mut table = Box::new([0u8; 256]);
        table[byte as usize] = 1;
        table
    }

    fn compile_step(atom: &ChainAtom) -> ChainStep {
        match atom {
            ChainAtom::Literal(lit) if lit.len() == 1 => ChainStep::Byte(lit[0]),
            ChainAtom::Literal(lit) => ChainStep::Bytes(lit.clone()),
            ChainAtom::ClassRep {
                mask,
                min,
                max: None,
                ascii_only: true,
                ..
            } => {
                if let Some((lo, span)) = Self::contiguous_ascii_range(*mask) {
                    ChainStep::ClassPlusRange {
                        lo,
                        span,
                        min: *min,
                    }
                } else {
                    ChainStep::ClassPlusAscii {
                        table: Self::build_class_table(*mask, true, false),
                        min: *min,
                    }
                }
            }
            ChainAtom::ClassRep {
                mask,
                min,
                max: None,
                ascii_only: false,
                takes_cr,
            } => ChainStep::ClassPlusUnicode {
                table: Self::build_class_table(*mask, false, *takes_cr),
                min: *min,
            },
            ChainAtom::ClassRep {
                mask,
                min,
                max: Some(max),
                ascii_only: true,
                ..
            } => ChainStep::ClassBoundedAscii {
                table: Self::build_class_table(*mask, true, false),
                min: *min,
                max: *max,
            },
            ChainAtom::ClassRep {
                mask,
                min,
                max: Some(max),
                ascii_only: false,
                takes_cr,
            } => ChainStep::ClassBoundedUnicode {
                table: Self::build_class_table(*mask, false, *takes_cr),
                min: *min,
                max: *max,
            },
        }
    }

    fn find_required_byte(steps: &[ChainStep], anchor_byte: u8) -> Option<u8> {
        for step in steps {
            match step {
                ChainStep::Byte(b) if *b != anchor_byte => return Some(*b),
                ChainStep::Bytes(lit) => {
                    if let Some(&b) = lit.iter().find(|&&b| b != anchor_byte) {
                        return Some(b);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn adj_table_for_first(atom: &ChainAtom) -> Box<[u8; 256]> {
        match atom {
            ChainAtom::Literal(lit) => Self::build_byte_table(lit[0]),
            ChainAtom::ClassRep {
                mask,
                ascii_only,
                takes_cr,
                ..
            } => Self::build_class_table(*mask, *ascii_only, *takes_cr),
        }
    }

    fn adj_table_for_last(atom: &ChainAtom) -> Box<[u8; 256]> {
        match atom {
            ChainAtom::Literal(lit) => Self::build_byte_table(*lit.last().expect("non-empty")),
            ChainAtom::ClassRep {
                mask,
                ascii_only,
                takes_cr,
                ..
            } => Self::build_class_table(*mask, *ascii_only, *takes_cr),
        }
    }

    fn adj_range_for_first(atom: &ChainAtom) -> Option<(u8, u8)> {
        match atom {
            ChainAtom::Literal(lit) => Some((lit[0], 0)),
            ChainAtom::ClassRep {
                mask,
                ascii_only: true,
                ..
            } => Self::contiguous_ascii_range(*mask).filter(|&(_, span)| span <= 126),
            _ => None,
        }
    }

    fn adj_range_for_last(atom: &ChainAtom) -> Option<(u8, u8)> {
        match atom {
            ChainAtom::Literal(lit) => Some((*lit.last().expect("non-empty"), 0)),
            ChainAtom::ClassRep {
                mask,
                ascii_only: true,
                ..
            } => Self::contiguous_ascii_range(*mask).filter(|&(_, span)| span <= 126),
            _ => None,
        }
    }

    /// Match `steps` (`atoms[1..]`) greedily forward starting at `pos` (right after
    /// `atoms[0]`). Returns `ChainMatch::Matched(end)` on success.
    #[inline(always)]
    pub fn match_forward_tail(&self, bytes: &[u8], pos: usize) -> ChainMatch {
        let len = bytes.len();
        if pos + self.min_other_len > len {
            return ChainMatch::NoMatch;
        }
        // SAFETY: `min_other_len >= 1` and `pos + min_other_len <= len`, so `pos < len`.
        let adj = self.adj_table[unsafe { *bytes.get_unchecked(pos) } as usize];
        if adj != 1 {
            return if adj == 2 && !Self::cr_ends_line(bytes, pos) {
                ChainMatch::NonAscii
            } else {
                ChainMatch::NoMatch
            };
        }
        self.match_forward_tail_after_adj(bytes, pos)
    }

    /// Same as [`Self::match_forward_tail`], assuming caller already verified
    /// `pos + self.min_other_len <= bytes.len()` and `self.adj_table[bytes[pos]] == 1`.
    #[inline(always)]
    pub fn match_forward_tail_after_adj(&self, bytes: &[u8], mut pos: usize) -> ChainMatch {
        let len = bytes.len();
        if pos + self.min_other_len > len || self.steps.is_empty() {
            return ChainMatch::NoMatch;
        }
        // Step 0 already passed `adj_table[bytes[pos]] == 1`, so skip re-checking `bytes[pos]`.
        match &self.steps[0] {
            ChainStep::Byte(_) => {
                pos += 1;
            }
            ChainStep::Bytes(lit) => {
                let end = pos + lit.len();
                if end > len || &bytes[pos..end] != lit.as_slice() {
                    return ChainMatch::NoMatch;
                }
                pos = end;
            }
            ChainStep::ClassPlusRange { lo, span, min } => {
                let start = pos;
                pos += 1;
                let lo = *lo;
                let span = *span;
                while pos < len {
                    let b = unsafe { *bytes.get_unchecked(pos) };
                    if b.wrapping_sub(lo) <= span {
                        pos += 1;
                    } else {
                        break;
                    }
                }
                if *min > 1 && pos - start < *min {
                    return ChainMatch::NoMatch;
                }
            }
            ChainStep::ClassPlusAscii { table, min } => {
                let start = pos;
                pos += 1;
                while pos < len {
                    // SAFETY: `pos < len` and `table.len() == 256`.
                    let b = unsafe { *bytes.get_unchecked(pos) };
                    if unsafe { *table.get_unchecked(b as usize) } != 0 {
                        pos += 1;
                    } else {
                        break;
                    }
                }
                if *min > 1 && pos - start < *min {
                    return ChainMatch::NoMatch;
                }
            }
            ChainStep::ClassPlusUnicode { table, min } => {
                let start = pos;
                pos += 1;
                while pos < len {
                    let b = unsafe { *bytes.get_unchecked(pos) };
                    let code = unsafe { *table.get_unchecked(b as usize) };
                    if code == 1 {
                        pos += 1;
                    } else if code == 2 {
                        if Self::cr_ends_line(bytes, pos) {
                            break;
                        }
                        return ChainMatch::NonAscii;
                    } else {
                        break;
                    }
                }
                if *min > 1 && pos - start < *min {
                    return ChainMatch::NoMatch;
                }
            }
            ChainStep::ClassBoundedAscii { table, min, max } => {
                let limit = pos.saturating_add(*max).min(len);
                let start = pos;
                pos += 1;
                while pos < limit {
                    let b = unsafe { *bytes.get_unchecked(pos) };
                    if unsafe { *table.get_unchecked(b as usize) } != 0 {
                        pos += 1;
                    } else {
                        break;
                    }
                }
                if *min > 1 && pos - start < *min {
                    return ChainMatch::NoMatch;
                }
            }
            ChainStep::ClassBoundedUnicode { table, min, max } => {
                let limit = pos.saturating_add(*max).min(len);
                let start = pos;
                pos += 1;
                while pos < limit {
                    let b = unsafe { *bytes.get_unchecked(pos) };
                    let code = unsafe { *table.get_unchecked(b as usize) };
                    if code == 1 {
                        pos += 1;
                    } else if code == 2 {
                        if Self::cr_ends_line(bytes, pos) {
                            break;
                        }
                        return ChainMatch::NonAscii;
                    } else {
                        break;
                    }
                }
                if *min > 1 && pos - start < *min {
                    return ChainMatch::NoMatch;
                }
            }
        }
        for step in &self.steps[1..] {
            match step {
                ChainStep::Byte(b) => {
                    if pos >= len || unsafe { *bytes.get_unchecked(pos) } != *b {
                        return ChainMatch::NoMatch;
                    }
                    pos += 1;
                }
                ChainStep::Bytes(lit) => {
                    let end = pos + lit.len();
                    if end > len || &bytes[pos..end] != lit.as_slice() {
                        return ChainMatch::NoMatch;
                    }
                    pos = end;
                }
                ChainStep::ClassPlusRange { lo, span, min } => {
                    let start = pos;
                    let lo = *lo;
                    let span = *span;
                    while pos < len {
                        let b = unsafe { *bytes.get_unchecked(pos) };
                        if b.wrapping_sub(lo) <= span {
                            pos += 1;
                        } else {
                            break;
                        }
                    }
                    if pos - start < *min {
                        return ChainMatch::NoMatch;
                    }
                }
                ChainStep::ClassPlusAscii { table, min } => {
                    let start = pos;
                    while pos < len {
                        let b = unsafe { *bytes.get_unchecked(pos) };
                        if unsafe { *table.get_unchecked(b as usize) } != 0 {
                            pos += 1;
                        } else {
                            break;
                        }
                    }
                    if pos - start < *min {
                        return ChainMatch::NoMatch;
                    }
                }
                ChainStep::ClassPlusUnicode { table, min } => {
                    let start = pos;
                    while pos < len {
                        let b = unsafe { *bytes.get_unchecked(pos) };
                        let code = unsafe { *table.get_unchecked(b as usize) };
                        if code == 1 {
                            pos += 1;
                        } else if code == 2 {
                            if Self::cr_ends_line(bytes, pos) {
                                break;
                            }
                            return ChainMatch::NonAscii;
                        } else {
                            break;
                        }
                    }
                    if pos - start < *min {
                        return ChainMatch::NoMatch;
                    }
                }
                ChainStep::ClassBoundedAscii { table, min, max } => {
                    let limit = pos.saturating_add(*max).min(len);
                    let start = pos;
                    while pos < limit {
                        let b = unsafe { *bytes.get_unchecked(pos) };
                        if unsafe { *table.get_unchecked(b as usize) } != 0 {
                            pos += 1;
                        } else {
                            break;
                        }
                    }
                    if pos - start < *min {
                        return ChainMatch::NoMatch;
                    }
                }
                ChainStep::ClassBoundedUnicode { table, min, max } => {
                    let limit = pos.saturating_add(*max).min(len);
                    let start = pos;
                    while pos < limit {
                        let b = unsafe { *bytes.get_unchecked(pos) };
                        let code = unsafe { *table.get_unchecked(b as usize) };
                        if code == 1 {
                            pos += 1;
                        } else if code == 2 {
                            if Self::cr_ends_line(bytes, pos) {
                                break;
                            }
                            return ChainMatch::NonAscii;
                        } else {
                            break;
                        }
                    }
                    if pos - start < *min {
                        return ChainMatch::NoMatch;
                    }
                }
            }
        }
        ChainMatch::Matched(pos)
    }

    /// Match `steps` (`atoms[..len - 1]` reversed) greedily backwards ending at `pos`
    /// (start of the suffix anchor), stopping at `min_pos` (or any `\n`/`\r`).
    /// Assumes caller already verified `self.adj_table[bytes[pos - 1] as usize] == 1`.
    #[inline(always)]
    pub fn match_backward_head_after_adj(
        &self,
        bytes: &[u8],
        min_pos: usize,
        mut pos: usize,
    ) -> ChainMatch {
        if pos > bytes.len() || pos < min_pos + self.min_other_len || self.steps.is_empty() {
            return ChainMatch::NoMatch;
        }
        // Step 0 already passed `adj_table[bytes[pos - 1]] == 1`, so consume that byte directly.
        match &self.steps[0] {
            ChainStep::Byte(_) => {
                pos -= 1;
            }
            ChainStep::Bytes(lit) => {
                let l = lit.len();
                if pos < min_pos + l || &bytes[pos - l..pos] != lit.as_slice() {
                    return ChainMatch::NoMatch;
                }
                pos -= l;
            }
            ChainStep::ClassPlusRange { lo, span, min } => {
                let end = pos;
                pos -= 1;
                let lo = *lo;
                let span = *span;
                while pos > min_pos {
                    let b = unsafe { *bytes.get_unchecked(pos - 1) };
                    if b.wrapping_sub(lo) <= span {
                        pos -= 1;
                    } else {
                        break;
                    }
                }
                if *min > 1 && end - pos < *min {
                    return ChainMatch::NoMatch;
                }
            }
            ChainStep::ClassPlusAscii { table, min } => {
                let end = pos;
                pos -= 1;
                while pos > min_pos {
                    // SAFETY: `min_pos < pos <= bytes.len()`, so `pos - 1 < bytes.len()`.
                    let b = unsafe { *bytes.get_unchecked(pos - 1) };
                    if unsafe { *table.get_unchecked(b as usize) } != 0 {
                        pos -= 1;
                    } else {
                        break;
                    }
                }
                if *min > 1 && end - pos < *min {
                    return ChainMatch::NoMatch;
                }
            }
            ChainStep::ClassPlusUnicode { table, min } => {
                let end = pos;
                pos -= 1;
                while pos > min_pos {
                    let b = unsafe { *bytes.get_unchecked(pos - 1) };
                    let code = unsafe { *table.get_unchecked(b as usize) };
                    if code == 1 {
                        pos -= 1;
                    } else if code == 2 {
                        return ChainMatch::NonAscii;
                    } else {
                        break;
                    }
                }
                if *min > 1 && end - pos < *min {
                    return ChainMatch::NoMatch;
                }
            }
            ChainStep::ClassBoundedAscii { table, min, max } => {
                let floor = pos.saturating_sub(*max).max(min_pos);
                let end = pos;
                pos -= 1;
                while pos > floor {
                    let b = unsafe { *bytes.get_unchecked(pos - 1) };
                    if unsafe { *table.get_unchecked(b as usize) } != 0 {
                        pos -= 1;
                    } else {
                        break;
                    }
                }
                if *min > 1 && end - pos < *min {
                    return ChainMatch::NoMatch;
                }
            }
            ChainStep::ClassBoundedUnicode { table, min, max } => {
                let floor = pos.saturating_sub(*max).max(min_pos);
                let end = pos;
                pos -= 1;
                while pos > floor {
                    let b = unsafe { *bytes.get_unchecked(pos - 1) };
                    let code = unsafe { *table.get_unchecked(b as usize) };
                    if code == 1 {
                        pos -= 1;
                    } else if code == 2 {
                        return ChainMatch::NonAscii;
                    } else {
                        break;
                    }
                }
                if *min > 1 && end - pos < *min {
                    return ChainMatch::NoMatch;
                }
            }
        }
        for step in &self.steps[1..] {
            match step {
                ChainStep::Byte(b) => {
                    if pos <= min_pos || unsafe { *bytes.get_unchecked(pos - 1) } != *b {
                        return ChainMatch::NoMatch;
                    }
                    pos -= 1;
                }
                ChainStep::Bytes(lit) => {
                    let l = lit.len();
                    if pos < min_pos + l || &bytes[pos - l..pos] != lit.as_slice() {
                        return ChainMatch::NoMatch;
                    }
                    pos -= l;
                }
                ChainStep::ClassPlusRange { lo, span, min } => {
                    let end = pos;
                    let lo = *lo;
                    let span = *span;
                    while pos > min_pos {
                        let b = unsafe { *bytes.get_unchecked(pos - 1) };
                        if b.wrapping_sub(lo) <= span {
                            pos -= 1;
                        } else {
                            break;
                        }
                    }
                    if end - pos < *min {
                        return ChainMatch::NoMatch;
                    }
                }
                ChainStep::ClassPlusAscii { table, min } => {
                    let end = pos;
                    while pos > min_pos {
                        let b = unsafe { *bytes.get_unchecked(pos - 1) };
                        if unsafe { *table.get_unchecked(b as usize) } != 0 {
                            pos -= 1;
                        } else {
                            break;
                        }
                    }
                    if end - pos < *min {
                        return ChainMatch::NoMatch;
                    }
                }
                ChainStep::ClassPlusUnicode { table, min } => {
                    let end = pos;
                    while pos > min_pos {
                        let b = unsafe { *bytes.get_unchecked(pos - 1) };
                        let code = unsafe { *table.get_unchecked(b as usize) };
                        if code == 1 {
                            pos -= 1;
                        } else if code == 2 {
                            return ChainMatch::NonAscii;
                        } else {
                            break;
                        }
                    }
                    if end - pos < *min {
                        return ChainMatch::NoMatch;
                    }
                }
                ChainStep::ClassBoundedAscii { table, min, max } => {
                    let floor = pos.saturating_sub(*max).max(min_pos);
                    let end = pos;
                    while pos > floor {
                        let b = unsafe { *bytes.get_unchecked(pos - 1) };
                        if unsafe { *table.get_unchecked(b as usize) } != 0 {
                            pos -= 1;
                        } else {
                            break;
                        }
                    }
                    if end - pos < *min {
                        return ChainMatch::NoMatch;
                    }
                }
                ChainStep::ClassBoundedUnicode { table, min, max } => {
                    let floor = pos.saturating_sub(*max).max(min_pos);
                    let end = pos;
                    while pos > floor {
                        let b = unsafe { *bytes.get_unchecked(pos - 1) };
                        let code = unsafe { *table.get_unchecked(b as usize) };
                        if code == 1 {
                            pos -= 1;
                        } else if code == 2 {
                            return ChainMatch::NonAscii;
                        } else {
                            break;
                        }
                    }
                    if end - pos < *min {
                        return ChainMatch::NoMatch;
                    }
                }
            }
        }
        ChainMatch::Matched(pos)
    }

    /// Match `steps` (`atoms[..len - 1]` reversed) greedily backwards ending at `pos`
    /// (start of the suffix anchor), stopping at `min_pos` (or any `\n`/`\r`).
    #[inline(always)]
    pub fn match_backward_head(&self, bytes: &[u8], min_pos: usize, pos: usize) -> ChainMatch {
        if pos > bytes.len() || pos < min_pos + self.min_other_len {
            return ChainMatch::NoMatch;
        }
        let adj = self.adj_table[unsafe { *bytes.get_unchecked(pos - 1) } as usize];
        if adj != 1 {
            return if adj == 2 {
                ChainMatch::NonAscii
            } else {
                ChainMatch::NoMatch
            };
        }
        self.match_backward_head_after_adj(bytes, min_pos, pos)
    }

    /// Test whether a single line/name matches a `PrefixChain`. Returns `None`
    /// only if a non-ASCII byte is hit in a Unicode class.
    #[inline]
    pub fn is_match_prefix_line(&self, bytes: &[u8]) -> Option<bool> {
        let mut from = 0usize;
        while from < bytes.len() {
            let rel = if self.anchor_len == 1 {
                memchr::memchr(self.anchor_byte, &bytes[from..])
            } else {
                self.anchor_finder.find(&bytes[from..])
            };
            let Some(rel) = rel else {
                return Some(false);
            };
            let p = from + rel;
            match self.match_forward_tail(bytes, p + self.anchor_len) {
                ChainMatch::Matched(_) => return Some(true),
                ChainMatch::NonAscii => return None,
                ChainMatch::NoMatch => from = p + 1,
            }
        }
        Some(false)
    }

    /// Test whether a single line/name matches a `SuffixChain`. Returns `None`
    /// only if a non-ASCII byte is hit in a Unicode class.
    #[inline]
    pub fn is_match_suffix_line(&self, bytes: &[u8]) -> Option<bool> {
        let mut from = 0usize;
        while from < bytes.len() {
            let rel = if self.anchor_len == 1 {
                memchr::memchr(self.anchor_byte, &bytes[from..])
            } else {
                self.anchor_finder.find(&bytes[from..])
            };
            let Some(rel) = rel else {
                return Some(false);
            };
            let p = from + rel;
            if p >= self.min_other_len {
                let adj = self.adj_table[bytes[p - 1] as usize];
                if adj == 2 {
                    return None;
                }
                if adj == 1 {
                    match self.match_backward_head_after_adj(bytes, 0, p) {
                        ChainMatch::Matched(_) => return Some(true),
                        ChainMatch::NonAscii => return None,
                        ChainMatch::NoMatch => {}
                    }
                }
            }
            from = p + 1;
        }
        Some(false)
    }
}

/// Result of analyzing a regex pattern for trigram acceleration.
#[derive(Debug)]
pub struct RegexAnalysis {
    /// Compiled regex for matching
    pub regex: Regex,
    /// Sound trigram constraints used to pre-filter candidate documents.
    ///
    /// The candidate set is the **intersection** of each constraint's matches;
    /// within a single constraint the literals are **alternatives** (union). Each
    /// literal is >= 3 chars. An empty vec means "no sound acceleration possible"
    /// — the caller must fall back to a full scan.
    ///
    /// This is what makes alternations correct: `hello|world` yields a single
    /// constraint `[["hello", "world"]]`, so a file containing only `world` is
    /// still a candidate (the old `best_literal()` approach required `hello`).
    /// Optional/`min==0` subexpressions contribute no constraint.
    pub constraints: Vec<Vec<String>>,
    /// Whether this regex can be accelerated (has at least one sound constraint)
    pub is_accelerated: bool,
    /// Whether the pattern is matched against whole file content rather than
    /// line by line. See [`needs_multiline`].
    pub multiline: bool,
    /// Whether the pattern contains a start anchor (`^`, `\A`) or word boundary
    /// (`\b`, `\B`) that could match at offset 0 of a trimmed line even when the
    /// leftmost match in the untrimmed line started later.
    pub has_start_look: bool,
    /// Optional fast byte-level execution path compiled from the HIR.
    pub fast_path: Option<FastRegexPath>,
    /// Up to two mandatory exact ASCII bytes (when `constraints` is empty and
    /// `fast_path` is `None`) that must appear in any matching pure-ASCII file.
    pub required_bytes: Vec<u8>,
    /// The pattern with ASCII classes and word boundaries, for lines of
    /// plain ASCII, where it matches the same text. The regex engine's fast
    /// matcher cannot decide a Unicode `\b` next to a non-ASCII byte and
    /// falls back to one about 20 times slower for the rest of the text; an
    /// ASCII `\b` it always can. `None` when the pattern has no `\b` or no
    /// ASCII form (`\p{Greek}`).
    ascii_regex: Option<regex::bytes::Regex>,
    /// Whether a match depends on its own line alone: not for a multiline
    /// pattern, nor for one with `\A` or `\z`, which look at the file.
    line_local: bool,
    /// The literals a match can start with, when they are few and each at
    /// least 3 bytes: the regex engine then skips from one to the next.
    prefixes: Vec<Vec<u8>>,
}

/// Does `pattern` ask to match across lines?
///
/// Searches are line-oriented by default (`\s` never sees a newline, `.`
/// never crosses one). A pattern opts into whole-content matching by
/// mentioning a newline explicitly (`\n`, `\r`, `\x0a`) or by setting the
/// `s` (dot-matches-newline) flag, e.g. `(?s)start.*end`. Matches are then
/// reported on the line where they start.
pub fn needs_multiline(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' | b'\r' => return true,
            b'\\' => {
                // An escape: `\n`, `\r` and hex escapes of 0x0A / 0x0D name
                // a line break; anything else (including an escaped
                // backslash, so `\\n` is a backslash then `n`) is skipped
                // whole.
                let Some(&e) = bytes.get(i + 1) else { break };
                match e {
                    b'n' | b'r' => return true,
                    b'x' | b'u' | b'U' => {
                        let rest = &pattern[i + 2..];
                        let (digits, used) = match rest.strip_prefix('{') {
                            Some(r) => match r.find('}') {
                                Some(end) => (&r[..end], end + 2),
                                None => ("", 0),
                            },
                            None => {
                                let width = match e {
                                    b'x' => 2,
                                    b'u' => 4,
                                    _ => 8,
                                };
                                let n = rest
                                    .bytes()
                                    .take(width)
                                    .take_while(u8::is_ascii_hexdigit)
                                    .count();
                                (&rest[..n], n)
                            }
                        };
                        if matches!(u32::from_str_radix(digits, 16), Ok(0x0a | 0x0d)) {
                            return true;
                        }
                        i += 2 + used;
                        continue;
                    }
                    _ => {}
                }
                i += 2;
                continue;
            }
            // Flag groups: `(?s)`, `(?is)`, `(?s:...)`, but not `(?-s)`.
            b'(' if bytes.get(i + 1) == Some(&b'?') => {
                let mut j = i + 2;
                let mut negated = false;
                while j < bytes.len() {
                    match bytes[j] {
                        b'-' => negated = true,
                        b's' if !negated => return true,
                        b'a'..=b'z' | b'A'..=b'Z' => {}
                        _ => break,
                    }
                    j += 1;
                }
                i += 2;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// The pattern to run for a regex search given an explicit case switch.
///
/// Regex is case-sensitive by default (like `(?-i)`); `case = Some(false)`
/// asks for case-insensitive matching, which for a regex is the `(?i)`
/// flag. `None` and `Some(true)` leave the pattern as written. Shared by
/// `/api/search` and the CLI's offline search so `fcs search -e -i` means
/// the same against an index file as against a server.
pub fn pattern_with_case(pattern: &str, case: Option<bool>) -> std::borrow::Cow<'_, str> {
    if case == Some(false) {
        std::borrow::Cow::Owned(format!("(?i){pattern}"))
    } else {
        std::borrow::Cow::Borrowed(pattern)
    }
}

impl RegexAnalysis {
    /// Analyze a regex pattern and extract literals for trigram pre-filtering.
    ///
    /// # Arguments
    /// * `pattern` - The regex pattern to analyze
    ///
    /// # Returns
    /// A `RegexAnalysis` containing the compiled regex and extracted literals.
    pub fn analyze(pattern: &str) -> Result<Self> {
        // Parse the pattern as the user wrote it first: a syntax error then
        // quotes their pattern with a caret under the problem ("repetition
        // operator missing expression" …), which the UI shows as written.
        // Parsing the effective pattern below would point into `(?mR)`.
        let hir = regex_syntax::parse(pattern)
            .map_err(|e| anyhow::anyhow!("Invalid regex pattern: {e}"))?;
        let multiline = needs_multiline(pattern);
        // Patterns are run over whole file contents in one pass (see
        // `search_in_document_regex`), so `^` and `$` are given their
        // per-line meaning here (`m`), with `\r\n` as a line terminator (`R`)
        // so a `foo$` still matches a CRLF line. That holds for multiline
        // patterns too, as in ripgrep's multiline mode: `^struct \w+ \{\n`
        // matched only at the very start of a file before; `\A` and `\z`
        // anchor to the file.
        let effective = format!("(?mR){pattern}");
        let regex = regex::RegexBuilder::new(&effective)
            .size_limit(REGEX_SIZE_LIMIT)
            .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
            .build()
            .map_err(|e| anyhow::anyhow!("Invalid regex pattern: {e}"))?;

        let constraints = extract_constraints(&hir, multiline);

        // Accelerated only when we have at least one SOUND constraint (a literal
        // that must appear, or an alternation where every branch contributes one).
        let is_accelerated = !constraints.is_empty();
        let look = hir.properties().look_set();
        let has_start_look =
            look.contains_anchor_line() || look.contains_anchor_haystack() || look.contains_word();
        let fast_path = if !multiline && look.is_empty() {
            compile_fast_path(&hir)
        } else {
            None
        };
        let required_bytes = if constraints.is_empty() && fast_path.is_none() {
            extract_required_ascii_bytes(&hir)
        } else {
            Vec::new()
        };

        let ascii_regex = if look.contains_word() {
            regex::bytes::RegexBuilder::new(&effective)
                .unicode(false)
                .size_limit(REGEX_SIZE_LIMIT)
                .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
                .build()
                .ok()
        } else {
            None
        };
        let prefixes = regex_syntax::hir::literal::Extractor::new()
            .extract(&hir)
            .literals()
            .filter(|l| l.iter().all(|l| l.len() >= 3))
            .map(|l| l.iter().map(|l| l.as_bytes().to_vec()).collect())
            .unwrap_or_default();

        Ok(Self {
            ascii_regex,
            line_local: !multiline && !look.contains_anchor_haystack(),
            prefixes,
            regex,
            constraints,
            is_accelerated,
            multiline,
            has_start_look,
            fast_path,
            required_bytes,
        })
    }

    /// Whether every line this pattern matches holds `literal` (one of
    /// [`Self::constraints`], alone in its group) in ASCII, in any case.
    pub fn lines_must_hold(&self, literal: &str) -> bool {
        self.line_local && literal.is_ascii()
    }

    /// Whether every match starts with (the start of) `literal`.
    pub fn starts_with_literal(&self, literal: &str) -> bool {
        !self.prefixes.is_empty()
            && self.prefixes.iter().all(|p| {
                let n = p.len().min(literal.len());
                p[..n].eq_ignore_ascii_case(&literal.as_bytes()[..n])
            })
    }

    /// The leftmost match in one line (without its line ending) of a
    /// pattern that is matched line by line.
    pub fn find_in_line(&self, line: &str) -> Option<(usize, usize)> {
        match &self.ascii_regex {
            Some(ascii) if line.is_ascii() => {
                ascii.find(line.as_bytes()).map(|m| (m.start(), m.end()))
            }
            _ => self.regex.find(line).map(|m| (m.start(), m.end())),
        }
    }
}

/// Extract sound trigram constraints from a regex HIR.
///
/// Each returned constraint is a set of alternative literals (union); the overall
/// candidate set is the intersection of all constraints. Only literals that MUST
/// appear in any matching string are used, so the pre-filter never drops a real
/// match (unlike picking a single "best" literal across alternation branches).
fn extract_constraints(hir: &Hir, multiline: bool) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    collect_constraints(hir, &mut out);
    if out.is_empty() {
        collect_short_class_fallback(hir, multiline, &mut out);
    }
    out
}

/// Most copies of a repeated subexpression that are expanded into a literal.
/// Fewer copies than `min` is still sound (a prefix of a required string is
/// itself required); more would only grow the literal.
const MAX_REPEAT_EXPANSION: u32 = 16;

/// Text that MUST appear, contiguously, wherever `hir` matches — or `None`.
///
/// Covers plain literals, single-character case-insensitive classes (what
/// `(?i)needle` compiles to: `[Nn][Ee]…`, returned lowercase, which is what
/// the lowercased trigram index needs) and repetitions with a fixed count
/// (`a{3}` is exactly `aaa`).
///
/// A repetition with a variable count (`X+`, `X{2,5}`) is **not** contiguous
/// text: `P X+ S` matches `PXXS`, which contains `PX` and `XS` but never
/// `PXS`. Those are run boundaries, handled by [`required_runs`]; here they
/// yield `None`, so a concatenation containing one is never merged into a
/// single literal.
fn mandatory_text(hir: &Hir) -> Option<String> {
    match hir.kind() {
        HirKind::Literal(lit) => literal_to_string(lit),
        HirKind::Class(class) => single_char_class_lower(class).map(|c| c.to_string()),
        HirKind::Capture(c) => mandatory_text(&c.sub),
        HirKind::Repetition(rep) if rep.max == Some(rep.min) => repetition_text(rep),
        HirKind::Concat(subs) => {
            // Only when EVERY child has mandatory text is the concatenation
            // itself a contiguous mandatory string.
            let mut s = String::new();
            for sub in subs.iter() {
                s.push_str(&mandatory_text(sub)?);
            }
            Some(s)
        }
        _ => None,
    }
}

/// The text a repetition is guaranteed to contain: its subexpression's
/// mandatory text `min` times (capped). `None` when `min == 0` or the
/// subexpression has no mandatory text.
fn repetition_text(rep: &regex_syntax::hir::Repetition) -> Option<String> {
    if rep.min == 0 {
        return None;
    }
    let sub = mandatory_text(&rep.sub)?;
    if sub.is_empty() {
        return None;
    }
    Some(sub.repeat(rep.min.min(MAX_REPEAT_EXPANSION) as usize))
}

/// Contiguous strings that every match of the concatenation `subs` must
/// contain, in order. Children with mandatory text extend the current run;
/// a child without any ends it and is handed to `on_other` (e.g. to recurse
/// into a nested alternation).
///
/// A variable repetition `X{min,}` with mandatory text `T = X^min` ends the
/// run *after* appending `T` (the prefix is followed by at least `min`
/// copies) and starts the next run *with* `T` (at least `min` copies precede
/// the suffix): for `fo+bar` the runs are `fo` and `obar`, so `foobar` is a
/// candidate. The `prefix + T` run is skipped when the prefix is empty — it
/// would only be a prefix of the run that follows.
fn required_runs(subs: &[Hir], mut on_other: impl FnMut(&Hir)) -> Vec<String> {
    let mut runs = Vec::new();
    let mut current = String::new();
    for sub in subs {
        if let Some(text) = mandatory_text(sub) {
            current.push_str(&text);
            continue;
        }
        let variable_rep = match sub.kind() {
            HirKind::Repetition(rep) => repetition_text(rep),
            _ => None,
        };
        if let Some(text) = variable_rep {
            if !current.is_empty() {
                current.push_str(&text);
                runs.push(std::mem::take(&mut current));
            }
            current = text;
        } else {
            if !current.is_empty() {
                runs.push(std::mem::take(&mut current));
            }
            on_other(sub);
        }
    }
    if !current.is_empty() {
        runs.push(current);
    }
    runs
}

/// If `class` matches exactly the case variants of one character, that
/// character case-folded (`search::fold::fold_char`, the fold the trigram
/// index stores). `(?i)k` and `(?i)s` compile to classes that also hold the
/// Kelvin sign and the long s; they fold to `k` and `s` like the index's
/// copy of them, so the class is still one literal character.
fn single_char_class_lower(class: &regex_syntax::hir::Class) -> Option<char> {
    use crate::search::fold::fold_char;
    use regex_syntax::hir::Class;
    let mut lower: Option<char> = None;
    let mut consider = |c: char| -> bool {
        let f = fold_char(c);
        *lower.get_or_insert(f) == f
    };
    match class {
        Class::Unicode(u) => {
            for r in u.ranges() {
                if r.start() != r.end() || !consider(r.start()) {
                    return None;
                }
            }
        }
        Class::Bytes(b) => {
            for r in b.ranges() {
                if r.start() != r.end() || !consider(r.start() as char) {
                    return None;
                }
            }
        }
    }
    lower
}

fn collect_constraints(hir: &Hir, out: &mut Vec<Vec<String>>) {
    match hir.kind() {
        HirKind::Concat(subs) => {
            // Each required run is a constraint of its own; children without
            // mandatory text (alternations, nested groups) contribute theirs.
            let runs = required_runs(subs, |other| collect_constraints(other, out));
            out.extend(runs.into_iter().filter(|r| r.len() >= 3).map(|r| vec![r]));
        }
        HirKind::Alternation(_) => {
            // Usable only if EVERY branch contributes a required literal, so that
            // the union of branch matches covers every possible match.
            if let Some(group) = alternation_constraint(hir) {
                out.push(group);
            }
        }
        HirKind::Capture(c) => collect_constraints(&c.sub, out),
        HirKind::Repetition(rep) => {
            // `sub^min` is required text of its own; otherwise (a subexpression
            // without mandatory text) its constraints are still required when
            // it must appear at least once.
            if let Some(text) = repetition_text(rep) {
                if text.len() >= 3 {
                    out.push(vec![text]);
                }
            } else if rep.min >= 1 {
                collect_constraints(&rep.sub, out);
            }
        }
        HirKind::Literal(_) | HirKind::Class(_) => {
            if let Some(s) = mandatory_text(hir) {
                if s.len() >= 3 {
                    out.push(vec![s]);
                }
            }
        }
        _ => {}
    }
}

/// Maximum number of distinct case-folded characters in a character class that
/// we expand next to a short (1-2 byte) literal to form a >= 3-byte trigram
/// constraint (e.g. `fn\s+` -> `"fn "`, `"fn\t"`, ...). `\s` has 25 Unicode
/// whitespace chars; `[0-9]` has 10; `[a-z]` has 26.
const MAX_CLASS_EXPANSION: usize = 32;

/// If `hir` must match at least one character drawn from a small character
/// class (at most [`MAX_CLASS_EXPANSION`] distinct case-folded characters),
/// return those folded characters. In line mode (`!multiline`), `\n` cannot
/// appear in a line and is omitted; a `\r` can, when no `\n` follows it.
fn small_class_folded_chars(hir: &Hir, multiline: bool) -> Option<Vec<char>> {
    use crate::search::fold::fold_char;
    use regex_syntax::hir::Class;
    match hir.kind() {
        HirKind::Capture(c) => small_class_folded_chars(&c.sub, multiline),
        HirKind::Repetition(rep) if rep.min >= 1 => small_class_folded_chars(&rep.sub, multiline),
        HirKind::Class(class) => {
            let mut chars = Vec::new();
            let mut raw_count = 0u32;
            match class {
                Class::Unicode(u) => {
                    for r in u.ranges() {
                        let span = (r.end() as u32) - (r.start() as u32) + 1;
                        raw_count = raw_count.saturating_add(span);
                        if raw_count > 64 {
                            return None;
                        }
                        for c in r.start()..=r.end() {
                            if !multiline && c == '\n' {
                                continue;
                            }
                            chars.push(fold_char(c));
                        }
                    }
                }
                Class::Bytes(b) => {
                    for r in b.ranges() {
                        if r.end() > 0x7F {
                            return None;
                        }
                        let span = u32::from(r.end() - r.start()) + 1;
                        raw_count = raw_count.saturating_add(span);
                        if raw_count > 64 {
                            return None;
                        }
                        for byte in r.start()..=r.end() {
                            let c = byte as char;
                            if !multiline && c == '\n' {
                                continue;
                            }
                            chars.push(fold_char(c));
                        }
                    }
                }
            }
            chars.sort_unstable();
            chars.dedup();
            if chars.is_empty() || chars.len() > MAX_CLASS_EXPANSION {
                None
            } else {
                Some(chars)
            }
        }
        _ => None,
    }
}

/// Fallback when [`collect_constraints`] finds no >= 3-byte literal: look for
/// a mandatory 1-2 byte literal immediately adjacent to a small mandatory
/// character class (such as `fn\s+` or `0x[0-9a-f]+`) and expand it into a
/// sound union of >= 3-byte folded literals.
fn collect_short_class_fallback(hir: &Hir, multiline: bool, out: &mut Vec<Vec<String>>) {
    use crate::search::fold::fold_str;
    match hir.kind() {
        HirKind::Capture(c) => collect_short_class_fallback(&c.sub, multiline, out),
        HirKind::Repetition(rep) if rep.min >= 1 => {
            collect_short_class_fallback(&rep.sub, multiline, out);
        }
        HirKind::Concat(subs) => {
            let mut best: Option<Vec<String>> = None;
            let mut consider = |group: Vec<String>| {
                if !group.is_empty()
                    && group.iter().all(|s| s.len() >= 3)
                    && best.as_ref().is_none_or(|b| group.len() < b.len())
                {
                    best = Some(group);
                }
            };

            // Track the contiguous mandatory literal immediately preceding the
            // current child, and any small class immediately preceding the
            // current mandatory literal run.
            let mut cur_lit = String::new();
            let mut prev_class: Option<Vec<char>> = None;

            for sub in subs {
                if matches!(sub.kind(), HirKind::Empty | HirKind::Look(_)) {
                    continue;
                }
                if let Some(text) = mandatory_text(sub) {
                    cur_lit.push_str(&text);
                    if let Some(chars) = &prev_class {
                        let folded = fold_str(&cur_lit);
                        let group: Vec<String> =
                            chars.iter().map(|&c| format!("{c}{folded}")).collect();
                        consider(group);
                    }
                    continue;
                }
                if let HirKind::Repetition(rep) = sub.kind() {
                    if let Some(text) = repetition_text(rep) {
                        if let Some(chars) = &prev_class {
                            let combined = format!("{cur_lit}{text}");
                            let folded = fold_str(&combined);
                            let group: Vec<String> =
                                chars.iter().map(|&c| format!("{c}{folded}")).collect();
                            consider(group);
                        }
                        cur_lit = text;
                        prev_class = None;
                        continue;
                    }
                }
                if let Some(chars) = small_class_folded_chars(sub, multiline) {
                    if !cur_lit.is_empty() {
                        let folded = fold_str(&cur_lit);
                        let group: Vec<String> =
                            chars.iter().map(|&c| format!("{folded}{c}")).collect();
                        consider(group);
                    }
                    cur_lit.clear();
                    prev_class = Some(chars);
                } else {
                    cur_lit.clear();
                    prev_class = None;
                }
            }
            if let Some(group) = best {
                out.push(group);
            }
        }
        _ => {}
    }
}

/// Build a union constraint for an alternation, or `None` if any branch lacks a
/// guaranteed >= 3-char literal (in which case the alternation cannot soundly
/// filter — a matching file might contain only that literal-less branch).
fn alternation_constraint(hir: &Hir) -> Option<Vec<String>> {
    if let HirKind::Alternation(alts) = hir.kind() {
        let mut group = Vec::with_capacity(alts.len());
        for alt in alts.iter() {
            group.push(branch_required_literal(alt)?);
        }
        if group.is_empty() {
            None
        } else {
            Some(group)
        }
    } else {
        None
    }
}

/// Return the longest literal that is guaranteed to appear in any string matching
/// `hir` (a single alternation branch), or `None` if no such >= 3-char literal exists.
fn branch_required_literal(hir: &Hir) -> Option<String> {
    match hir.kind() {
        HirKind::Literal(_) | HirKind::Class(_) => mandatory_text(hir).filter(|s| s.len() >= 3),
        HirKind::Concat(subs) => {
            // Longest required run (repetitions split runs, see `required_runs`).
            required_runs(subs, |_| {})
                .into_iter()
                .filter(|r| r.len() >= 3)
                .max_by_key(String::len)
        }
        HirKind::Capture(c) => branch_required_literal(&c.sub),
        HirKind::Repetition(rep) if rep.min >= 1 => branch_required_literal(&rep.sub),
        _ => None,
    }
}

/// Convert a regex-syntax Literal to a String.
/// In regex-syntax 0.8.x, Literal is a newtype struct wrapping Box<[u8]>.
/// We access the inner bytes directly via `.0` as there's no public accessor method.
/// This is compatible with regex-syntax 0.8.x; may need adjustment for future versions.
fn literal_to_string(lit: &Literal) -> Option<String> {
    // Literal in 0.8.x is a newtype wrapper around Box<[u8]>
    // Access the bytes and try to convert to UTF-8
    std::str::from_utf8(&lit.0).ok().map(|s| s.to_string())
}

/// Compile a sound, non-backtracking [`FastRegexPath`] from `hir` (already known
/// to be line-mode with no look-around assertions).
fn compile_fast_path(hir: &Hir) -> Option<FastRegexPath> {
    if let Some(exact) = try_compile_exact_literal(hir) {
        return Some(exact);
    }
    try_compile_ascii_chain(hir)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExactMode {
    None,
    Sensitive,
    AsciiCi,
}

fn try_compile_exact_literal(hir: &Hir) -> Option<FastRegexPath> {
    let mut bytes = Vec::new();
    let mut mode = ExactMode::None;
    let mut has_ascii_letter_lit = false;
    fn walk(
        hir: &Hir,
        bytes: &mut Vec<u8>,
        mode: &mut ExactMode,
        has_ascii_letter_lit: &mut bool,
    ) -> Option<()> {
        match hir.kind() {
            HirKind::Empty => Some(()),
            HirKind::Capture(c) => walk(&c.sub, bytes, mode, has_ascii_letter_lit),
            HirKind::Concat(subs) => {
                for sub in subs {
                    walk(sub, bytes, mode, has_ascii_letter_lit)?;
                }
                Some(())
            }
            HirKind::Repetition(rep) if rep.max == Some(rep.min) && rep.min <= 16 => {
                for _ in 0..rep.min {
                    walk(&rep.sub, bytes, mode, has_ascii_letter_lit)?;
                }
                Some(())
            }
            HirKind::Literal(lit) => {
                if lit.0.contains(&b'\n') || lit.0.contains(&b'\r') {
                    return None;
                }
                for &b in &lit.0 {
                    if b.is_ascii_alphabetic() {
                        *has_ascii_letter_lit = true;
                        if *mode == ExactMode::AsciiCi {
                            return None; // mixed case-sensitive and case-insensitive
                        }
                        *mode = ExactMode::Sensitive;
                    } else if b >= 0x80 {
                        if *mode == ExactMode::AsciiCi {
                            return None;
                        }
                        *mode = ExactMode::Sensitive;
                    }
                }
                bytes.extend_from_slice(&lit.0);
                Some(())
            }
            HirKind::Class(class) => {
                let lower = exact_unicode_ascii_ci_letter(class)?;
                if *has_ascii_letter_lit || *mode == ExactMode::Sensitive {
                    return None;
                }
                *mode = ExactMode::AsciiCi;
                bytes.push(lower);
                Some(())
            }
            _ => None,
        }
    }
    walk(hir, &mut bytes, &mut mode, &mut has_ascii_letter_lit)?;
    if bytes.is_empty() {
        return None;
    }
    match mode {
        ExactMode::AsciiCi => {
            if !bytes.is_ascii() {
                return None;
            }
            let lower = String::from_utf8(bytes).ok()?;
            Some(FastRegexPath::ExactAsciiCi { lower })
        }
        ExactMode::None | ExactMode::Sensitive => {
            let literal = String::from_utf8(bytes).ok()?;
            let finder = memchr::memmem::Finder::new(literal.as_bytes()).into_owned();
            Some(FastRegexPath::ExactSensitive { literal, finder })
        }
    }
}

/// If `class` is the exact Unicode simple case-fold equivalence class of a single
/// ASCII letter (e.g. `{a, A}`, `{s, S, ſ}`, `{k, K, K}`), return its lowercase
/// ASCII byte.
fn exact_unicode_ascii_ci_letter(class: &regex_syntax::hir::Class) -> Option<u8> {
    use regex_syntax::hir::Class;
    let Class::Unicode(u) = class else {
        return None;
    };
    let mut chars = [char::default(); 4];
    let mut n = 0usize;
    for r in u.ranges() {
        for c in r.start()..=r.end() {
            if n >= 4 {
                return None;
            }
            chars[n] = c;
            n += 1;
        }
    }
    let slice = &chars[..n];
    // `ClassUnicode` ranges are sorted ascending.
    match slice {
        [up, lo] if up.is_ascii_uppercase() && *lo == up.to_ascii_lowercase() => {
            let b = *lo as u8;
            if b == b's' || b == b'k' {
                None // missing `ſ`/`K`
            } else {
                Some(b)
            }
        }
        ['S', 's', '\u{017F}'] => Some(b's'),
        ['K', 'k', '\u{212A}'] => Some(b'k'),
        _ => None,
    }
}

/// Build a 128-bit ASCII byte membership mask from a character class, excluding
/// `\n` and `\r` (line-mode semantics). Also returns `ascii_only` (`true` when
/// the class cannot match any code point `>= 0x80`). Returns `None` if no ASCII
/// byte matches. The third value says whether the class accepts `\r`; then
/// `ascii_only` is false, since a `\r` inside a line needs the full regex.
fn class_ascii_mask_line_mode(class: &regex_syntax::hir::Class) -> Option<([u64; 2], bool, bool)> {
    use regex_syntax::hir::Class;
    let mut mask = [0u64; 2];
    let mut takes_cr = false;
    let mut set = |b: u8| {
        takes_cr |= b == b'\r';
        if b < 128 && b != b'\n' && b != b'\r' {
            mask[(b >> 6) as usize] |= 1u64 << (b & 63);
        }
    };
    let ascii_only = match class {
        Class::Unicode(u) => {
            for r in u.ranges() {
                let start = r.start() as u32;
                if start >= 128 {
                    break;
                }
                let end = (r.end() as u32).min(127);
                for b in start..=end {
                    set(b as u8);
                }
            }
            u.ranges().last().is_none_or(|r| (r.end() as u32) < 128)
        }
        Class::Bytes(b) => {
            for r in b.ranges() {
                if r.start() >= 128 {
                    break;
                }
                let end = r.end().min(127);
                for byte in r.start()..=end {
                    set(byte);
                }
            }
            b.ranges().last().is_none_or(|r| r.end() < 128)
        }
    };
    if mask == [0, 0] {
        None
    } else {
        Some((mask, ascii_only && !takes_cr, takes_cr))
    }
}

#[inline]
fn masks_disjoint(a: [u64; 2], b: [u64; 2]) -> bool {
    (a[0] & b[0]) == 0 && (a[1] & b[1]) == 0
}

fn atom_first_mask(atom: &ChainAtom) -> [u64; 2] {
    match atom {
        ChainAtom::Literal(lit) => {
            let b = lit[0];
            let mut m = [0u64; 2];
            m[(b >> 6) as usize] |= 1u64 << (b & 63);
            m
        }
        ChainAtom::ClassRep { mask, .. } => *mask,
    }
}

fn atom_last_mask(atom: &ChainAtom) -> [u64; 2] {
    match atom {
        ChainAtom::Literal(lit) => {
            let b = *lit.last().expect("non-empty literal");
            let mut m = [0u64; 2];
            m[(b >> 6) as usize] |= 1u64 << (b & 63);
            m
        }
        ChainAtom::ClassRep { mask, .. } => *mask,
    }
}

fn atom_min_len(atom: &ChainAtom) -> usize {
    match atom {
        ChainAtom::Literal(lit) => lit.len(),
        ChainAtom::ClassRep { min, .. } => *min,
    }
}

fn literal_self_overlaps(lit: &[u8]) -> bool {
    (1..lit.len()).any(|k| lit[..k] == lit[lit.len() - k..])
}

fn try_compile_ascii_chain(hir: &Hir) -> Option<FastRegexPath> {
    let mut atoms: Vec<ChainAtom> = Vec::new();
    fn flatten(hir: &Hir, atoms: &mut Vec<ChainAtom>) -> Option<()> {
        match hir.kind() {
            HirKind::Empty => Some(()),
            HirKind::Capture(c) => flatten(&c.sub, atoms),
            HirKind::Concat(subs) => {
                for sub in subs {
                    flatten(sub, atoms)?;
                }
                Some(())
            }
            HirKind::Literal(lit) => {
                if lit.0.is_empty() || lit.0.iter().any(|&b| b >= 128 || b == b'\n' || b == b'\r') {
                    return None;
                }
                if let Some(ChainAtom::Literal(prev)) = atoms.last_mut() {
                    prev.extend_from_slice(&lit.0);
                } else {
                    atoms.push(ChainAtom::Literal(lit.0.to_vec()));
                }
                Some(())
            }
            HirKind::Class(class) => {
                let (mask, ascii_only, takes_cr) = class_ascii_mask_line_mode(class)?;
                atoms.push(ChainAtom::ClassRep {
                    mask,
                    min: 1,
                    max: Some(1),
                    ascii_only,
                    takes_cr,
                });
                Some(())
            }
            HirKind::Repetition(rep) => {
                if !rep.greedy || rep.min == 0 {
                    return None;
                }
                let (mask, ascii_only, takes_cr) = match rep.sub.kind() {
                    HirKind::Class(class) => class_ascii_mask_line_mode(class)?,
                    HirKind::Literal(lit)
                        if lit.0.len() == 1
                            && lit.0[0] < 128
                            && lit.0[0] != b'\n'
                            && lit.0[0] != b'\r' =>
                    {
                        let b = lit.0[0];
                        let mut m = [0u64; 2];
                        m[(b >> 6) as usize] |= 1u64 << (b & 63);
                        (m, true, false)
                    }
                    _ => return None,
                };
                atoms.push(ChainAtom::ClassRep {
                    mask,
                    min: rep.min as usize,
                    max: rep.max.map(|m| m as usize),
                    ascii_only,
                    takes_cr,
                });
                Some(())
            }
            _ => None,
        }
    }
    flatten(hir, &mut atoms)?;
    if atoms.len() < 2 {
        return None;
    }

    // 1. Prefix-anchored chain: `atoms[0]` is a literal, and every variable-length
    //    `ClassRep` is disjoint from the start bytes of the following atom.
    if let ChainAtom::Literal(prefix) = &atoms[0] {
        let prefix_ok = (1..atoms.len() - 1).all(|k| match &atoms[k] {
            ChainAtom::ClassRep { mask, min, max, .. } if *max != Some(*min) => {
                masks_disjoint(*mask, atom_first_mask(&atoms[k + 1]))
            }
            _ => true,
        });
        if prefix_ok {
            let anchor_finder = memchr::memmem::Finder::new(prefix).into_owned();
            let anchor_len = prefix.len();
            let anchor_byte = prefix[0];
            let anchor_byte2 = prefix.get(1).copied().unwrap_or(0);
            let anchor_self_overlaps = literal_self_overlaps(prefix);
            let min_other_len: usize = atoms[1..].iter().map(atom_min_len).sum();
            let min_total_len = anchor_len + min_other_len;
            let steps: Vec<ChainStep> = atoms[1..].iter().map(AsciiChain::compile_step).collect();
            let adj_table = AsciiChain::adj_table_for_first(&atoms[1]);
            let adj_range = AsciiChain::adj_range_for_first(&atoms[1]);
            let required_byte = AsciiChain::find_required_byte(&steps, anchor_byte);
            return Some(FastRegexPath::PrefixChain(AsciiChain {
                atoms,
                anchor_finder,
                anchor_len,
                anchor_byte,
                anchor_byte2,
                anchor_self_overlaps,
                min_total_len,
                min_other_len,
                steps,
                adj_table,
                adj_range,
                required_byte,
            }));
        }
    }

    // 2. Suffix-anchored chain: `atoms.last()` is a literal whose first byte cannot
    //    appear in any earlier atom, and every variable-length `ClassRep` is disjoint
    //    from its adjacent atoms so backward greedy matching is exact leftmost-first.
    if let ChainAtom::Literal(suffix) = atoms.last()? {
        let anchor_byte = suffix[0];
        let anchor_byte2 = suffix.get(1).copied().unwrap_or(0);
        let suffix_disjoint_from_earlier = atoms[..atoms.len() - 1].iter().all(|a| match a {
            ChainAtom::Literal(l) => !l.contains(&anchor_byte),
            ChainAtom::ClassRep { mask, .. } => !AsciiChain::mask_has(*mask, anchor_byte),
        });
        let adj_ok = (0..atoms.len() - 1).all(|k| match &atoms[k] {
            ChainAtom::ClassRep { mask, min, max, .. } if *max != Some(*min) => {
                let right_ok = masks_disjoint(*mask, atom_first_mask(&atoms[k + 1]));
                let left_ok = k == 0 || masks_disjoint(*mask, atom_last_mask(&atoms[k - 1]));
                right_ok && left_ok
            }
            _ => true,
        });
        if suffix_disjoint_from_earlier && adj_ok {
            let anchor_finder = memchr::memmem::Finder::new(suffix).into_owned();
            let anchor_len = suffix.len();
            let anchor_self_overlaps = literal_self_overlaps(suffix);
            let head = &atoms[..atoms.len() - 1];
            let min_other_len: usize = head.iter().map(atom_min_len).sum();
            let min_total_len = anchor_len + min_other_len;
            let steps: Vec<ChainStep> = head.iter().rev().map(AsciiChain::compile_step).collect();
            let adj_atom = head.last().expect("head non-empty");
            let adj_table = AsciiChain::adj_table_for_last(adj_atom);
            let adj_range = AsciiChain::adj_range_for_last(adj_atom);
            let required_byte = AsciiChain::find_required_byte(&steps, anchor_byte);
            return Some(FastRegexPath::SuffixChain(AsciiChain {
                atoms,
                anchor_finder,
                anchor_len,
                anchor_byte,
                anchor_byte2,
                anchor_self_overlaps,
                min_total_len,
                min_other_len,
                steps,
                adj_table,
                adj_range,
                required_byte,
            }));
        }
    }

    None
}

/// Extract up to two mandatory exact ASCII bytes (excluding whitespace/newlines)
/// that must appear in any match of `hir`, used for a fast `memchr` file skip
/// when no trigram constraint or fast path applies.
fn extract_required_ascii_bytes(hir: &Hir) -> Vec<u8> {
    let mut out = Vec::new();
    fn walk(hir: &Hir, out: &mut Vec<u8>) {
        if out.len() >= 2 {
            return;
        }
        match hir.kind() {
            HirKind::Literal(lit) => {
                for &b in &lit.0 {
                    if b < 128 && !b.is_ascii_whitespace() && !out.contains(&b) {
                        out.push(b);
                        if out.len() >= 2 {
                            return;
                        }
                    }
                }
            }
            HirKind::Concat(subs) => {
                for s in subs {
                    walk(s, out);
                    if out.len() >= 2 {
                        return;
                    }
                }
            }
            HirKind::Capture(c) => walk(&c.sub, out),
            HirKind::Repetition(rep) if rep.min >= 1 => walk(&rep.sub, out),
            _ => {}
        }
    }
    walk(hir, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The UI shows this message as written, so it must say what is wrong
    /// and where (the `regex` crate's caret), not just echo the pattern.
    #[test]
    fn invalid_pattern_error_explains_the_problem() {
        let err = RegexAnalysis::analyze("foo(bar").unwrap_err().to_string();
        assert!(err.starts_with("Invalid regex pattern: "), "{err}");
        assert!(err.contains("unclosed group"), "{err}");
        assert!(err.contains('^'), "{err}");
        // The caret line quotes the user's pattern, not the internal `(?mR)` prefix.
        let err = RegexAnalysis::analyze("{ \"success\": True")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("repetition operator missing expression"),
            "{err}"
        );
        assert!(err.contains("\n    { \"success\": True\n    ^\n"), "{err}");
        assert!(!err.contains("(?mR)"), "{err}");
    }

    /// An escaped backslash is not a newline escape; hex escapes of a
    /// line break are.
    #[test]
    fn multiline_detection_reads_escapes() {
        for p in [
            r"a\n",
            r"[^\n]",
            r"\r",
            r"\x0A",
            r"\x{a}",
            r"\u000d",
            "(?s)a.b",
            "(?is:x)",
            // A line break as such, and right after or before more digits.
            "a\nb",
            "a\rb",
            r"\u000dab",
            r"\u0041\n",
            r"\x{041}\n",
        ] {
            assert!(needs_multiline(p), "{p}");
        }
        for p in [
            r"a\\n", r"\\r", r"\x41", r"\d+", "(?-s)a.b", "(?i)x", r"\(?s", "(as)", "(?i",
        ] {
            assert!(!needs_multiline(p), "{p}");
        }
    }

    #[test]
    fn case_switch_adds_the_ignore_case_flag() {
        assert_eq!(pattern_with_case("Foo", Some(false)), "(?i)Foo");
        assert_eq!(pattern_with_case("Foo", Some(true)), "Foo");
        assert_eq!(pattern_with_case("Foo", None), "Foo");
    }

    fn constraints(pattern: &str) -> Vec<Vec<String>> {
        RegexAnalysis::analyze(pattern).unwrap().constraints
    }

    #[test]
    fn test_simple_literal() {
        assert_eq!(constraints("hello"), vec![vec!["hello".to_string()]]);
        assert!(RegexAnalysis::analyze("hello").unwrap().is_accelerated);
    }

    #[test]
    fn test_literal_with_special_chars() {
        // `fn\s+main` -> "main" is required (and "fn" is too short)
        assert_eq!(constraints(r"fn\s+main"), vec![vec!["main".to_string()]]);
    }

    #[test]
    fn test_regex_with_alternation() {
        let c = constraints("hello|world");
        assert_eq!(c, vec![vec!["hello".to_string(), "world".to_string()]]);
    }

    #[test]
    fn test_no_literals() {
        let analysis = RegexAnalysis::analyze(r"\d+\s*\w+").unwrap();
        assert!(analysis.constraints.is_empty());
        assert!(!analysis.is_accelerated);
    }

    #[test]
    fn test_short_literal() {
        // "ab" is too short for a trigram
        assert!(constraints("ab").is_empty());
    }

    #[test]
    fn test_complex_pattern() {
        // Required runs: "impl", "Display", "for" (with their spaces merged)
        let c = constraints(r"impl\s+Display\s+for\s+\w+");
        let flat: Vec<String> = c.into_iter().flatten().collect();
        assert!(flat.iter().any(|l| l.contains("impl")), "{flat:?}");
        assert!(flat.iter().any(|l| l.contains("Display")), "{flat:?}");
    }

    #[test]
    fn test_escaped_chars() {
        let c = constraints(r"\.unwrap\(\)");
        let flat: Vec<String> = c.into_iter().flatten().collect();
        assert!(flat.iter().any(|l| l.contains(".unwrap()")), "{flat:?}");
    }

    /// Roadmap 3.3: `(?i)literal` compiles to per-character case classes;
    /// they are lowered to a lowercase literal so the search is accelerated.
    #[test]
    fn test_case_insensitive_literal_is_accelerated() {
        assert_eq!(constraints("(?i)needle"), vec![vec!["needle".to_string()]]);
        assert_eq!(
            constraints("(?i)Hello World"),
            vec![vec!["hello world".to_string()]]
        );
        assert_eq!(constraints("[Nn]eedle"), vec![vec!["needle".to_string()]]);
        // A real class is not a literal.
        assert!(constraints("[a-z]eedle")
            .iter()
            .flatten()
            .all(|l| l == "eedle"));
    }

    /// Roadmap 3.3: the first mandatory copy of a repetition is contiguous
    /// with its neighbours, so `abc+` requires "abc"; `abc*` only "ab".
    #[test]
    fn test_repetition_prefix_is_required() {
        assert_eq!(constraints("abc+"), vec![vec!["abc".to_string()]]);
        assert_eq!(constraints("abc{2,}"), vec![vec!["abcc".to_string()]]);
        assert!(constraints("abc*").is_empty(), "only 'ab' is mandatory");
        assert_eq!(constraints("(abc)+d"), vec![vec!["abcd".to_string()]]);
    }

    /// Review 1.1: a variable repetition splits the required run. `P X+ S`
    /// requires `PX` and `XS` but never `PXS` (`fo+bar` matches `foobar`,
    /// which does not contain `fobar`). A fixed count is plain text.
    #[test]
    fn test_repetition_is_a_run_boundary() {
        let flat = |p: &str| -> Vec<String> { constraints(p).into_iter().flatten().collect() };
        assert_eq!(flat("fo+bar"), vec!["obar"]);
        assert_eq!(flat("foo+bar"), vec!["foo", "obar"]);
        assert_eq!(flat("xa{3}y"), vec!["xaaay"]);
        assert_eq!(flat("xa{3,}y"), vec!["xaaa", "aaay"]);
        assert_eq!(flat("x{2,5}y"), vec!["xxy"]);
        assert_eq!(flat("foo(bar)+baz"), vec!["foobar", "barbaz"]);
        assert!(flat("(ab)*c").is_empty());
        assert_eq!(flat(r"\bfoo+\b"), vec!["foo"]);
        // Nested in a group and inside an alternation branch.
        assert_eq!(flat("x(fo+bar)y"), vec!["obar"]);
        assert_eq!(flat("fo+bar|hello"), vec!["obar", "hello"]);
        // A huge count is capped, and a prefix of a required string is still required.
        assert_eq!(flat("a{1000}"), vec!["a".repeat(16)]);
        for (pattern, text) in [
            ("fo+bar", "foobar"),
            ("xa{3}y", "xaaay"),
            ("x{2,5}y", "xxxxy"),
            ("foo(bar)+baz", "foobarbarbaz"),
        ] {
            let a = RegexAnalysis::analyze(pattern).unwrap();
            assert!(a.regex.is_match(text));
            for group in &a.constraints {
                assert!(
                    group.iter().any(|lit| text.contains(lit.as_str())),
                    "{pattern}: {text} lacks every literal of {group:?}"
                );
            }
        }
    }

    /// Review 1.2: `(?i)` classes for `k` and `s` also contain the Kelvin
    /// sign and the long s; they must not break the literal run.
    #[test]
    fn test_case_insensitive_k_and_s_stay_in_the_run() {
        assert_eq!(constraints("(?i)task"), vec![vec!["task".to_string()]]);
        assert_eq!(constraints("(?i)mask"), vec![vec!["mask".to_string()]]);
        assert_eq!(constraints("(?i)pass"), vec![vec!["pass".to_string()]]);
        assert_eq!(
            constraints("(?i)Kelvin sign"),
            vec![vec!["kelvin sign".to_string()]]
        );
        assert!(RegexAnalysis::analyze("(?i)task").unwrap().is_accelerated);
    }

    #[test]
    fn test_alternation_constraint_is_union() {
        // hello|world must produce ONE constraint with BOTH literals (union),
        // so a file containing only "world" is still a candidate.
        let a = RegexAnalysis::analyze(r"hello|world").unwrap();
        assert!(a.is_accelerated);
        assert_eq!(a.constraints.len(), 1, "one alternation constraint");
        let group = &a.constraints[0];
        assert!(group.contains(&"hello".to_string()));
        assert!(group.contains(&"world".to_string()));
    }

    #[test]
    fn test_optional_prefix_not_required() {
        // (abc)?def — only "def" is required; "abc" is optional and must NOT
        // become a required constraint.
        let a = RegexAnalysis::analyze(r"(abc)?def").unwrap();
        assert!(a.is_accelerated);
        let flat: Vec<&String> = a.constraints.iter().flatten().collect();
        assert!(flat.iter().any(|l| l.as_str() == "def"));
        assert!(
            !a.constraints.iter().any(|g| g.len() == 1 && g[0] == "abc"),
            "optional abc must not be a required constraint"
        );
    }

    #[test]
    fn test_alternation_short_branch_disables_filter() {
        // (x|y)z has no >=3 literal anywhere -> no constraints -> full scan.
        let a = RegexAnalysis::analyze(r"(x|y)z").unwrap();
        assert!(!a.is_accelerated);
        assert!(a.constraints.is_empty());
    }

    #[test]
    fn test_alternation_with_one_unusable_branch_drops_group() {
        // "foobar|[0-9]+" — second branch has no required literal, so the whole
        // alternation cannot soundly filter and must be dropped (full scan).
        let a = RegexAnalysis::analyze(r"foobar|[0-9]+").unwrap();
        assert!(
            a.constraints.is_empty(),
            "alternation with a literal-less branch must not constrain; got {:?}",
            a.constraints
        );
    }

    #[test]
    fn test_concat_with_required_alternation() {
        // "(get|set)Value" -> two constraints: union{get... no, "get"/"set" are 3
        // chars} and required "Value".
        let a = RegexAnalysis::analyze(r"(get|set)Value").unwrap();
        assert!(a.is_accelerated);
        // Required "Value"
        assert!(a
            .constraints
            .iter()
            .any(|g| g.len() == 1 && g[0] == "Value"));
        // Union {get,set}
        assert!(a
            .constraints
            .iter()
            .any(|g| g.contains(&"get".to_string()) && g.contains(&"set".to_string())));
    }

    #[test]
    fn test_regex_matches() {
        let analysis = RegexAnalysis::analyze(r"fn\s+\w+").unwrap();
        assert!(analysis.regex.is_match("fn main"));
        assert!(analysis.regex.is_match("fn   test"));
        assert!(!analysis.regex.is_match("function main"));
    }

    #[test]
    fn test_short_literal_class_fallback() {
        for (pattern, samples) in [
            (
                r"fn\s+\w+\(",
                &["fn foo(", "fn\tbar(", "fn\u{00A0}baz("][..],
            ),
            (r"(?i)fn\s+\w+\(", &["FN foo(", "Fn\tbar("][..]),
            (r"0x[0-9a-fA-F]+", &["0x0", "0xFF", "0xdeadbeef"][..]),
            (r"[0-9]\.0", &["1.0", "9.0"][..]),
        ] {
            let a = RegexAnalysis::analyze(pattern).unwrap();
            assert!(a.is_accelerated, "{pattern} should be accelerated");
            assert_eq!(a.constraints.len(), 1, "{pattern}: {:?}", a.constraints);
            for sample in samples {
                assert!(a.regex.is_match(sample), "{pattern} vs {sample}");
                let folded = crate::search::fold::fold_str(sample);
                for group in &a.constraints {
                    assert!(
                        group.iter().any(|lit| folded.contains(lit.as_str())),
                        "{pattern}: {sample:?} lacks every literal of {group:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_fast_regex_path_classification_and_parity() {
        let exact_sens = RegexAnalysis::analyze(r"unwrap\(").unwrap();
        assert!(matches!(
            exact_sens.fast_path,
            Some(FastRegexPath::ExactSensitive { .. })
        ));

        let exact_ci = RegexAnalysis::analyze(r"(?i)unwrap\(").unwrap();
        assert!(matches!(
            exact_ci.fast_path,
            Some(FastRegexPath::ExactAsciiCi { .. })
        ));

        let prefix = RegexAnalysis::analyze(r"fn\s+\w+\(").unwrap();
        assert!(matches!(
            prefix.fast_path,
            Some(FastRegexPath::PrefixChain(_))
        ));

        let suffix = RegexAnalysis::analyze(r"[a-z]+_[a-z]+_[a-z]+\(").unwrap();
        assert!(matches!(
            suffix.fast_path,
            Some(FastRegexPath::SuffixChain(_))
        ));

        let overlap = RegexAnalysis::analyze(r"aa\w+").unwrap();
        match &overlap.fast_path {
            Some(FastRegexPath::PrefixChain(c)) => assert!(c.anchor_self_overlaps),
            other => panic!("expected PrefixChain, got {other:?}"),
        }

        let bounded = RegexAnalysis::analyze(r"[a-z]{2,4}_[0-9]{1,3}\(").unwrap();
        assert!(matches!(
            bounded.fast_path,
            Some(FastRegexPath::SuffixChain(_))
        ));

        let lines = [
            "fn foo_bar_baz(x: i32) {",
            "  fn\tbar(y)",
            "fn  \u{00A0}café(z)",
            "let x = a_b_c(1);",
            "let y = foo_bar(2);",
            "let z = a_b_c_d(3);",
            "ab_12(ok)",
            "a_12(too_short)",
            "aaa_ident",
            "xaa_ident",
            "aa!aa_ok",
            "UNWRAP(x)",
            "unwrap(x)",
            "// café comment without match",
            "let s = \"\\u{017F}\";",
        ];

        for analysis in [&exact_sens, &exact_ci, &prefix, &suffix, &overlap, &bounded] {
            let fp = analysis.fast_path.as_ref().unwrap();
            for line in lines {
                assert_eq!(
                    fp.is_match_str(line, &analysis.regex),
                    analysis.regex.is_match(line),
                    "is_match_str mismatch for regex={} on line={line:?}",
                    analysis.regex.as_str()
                );
            }
        }
    }

    /// Every kind of chain step, first and later in the chain, against the
    /// `regex` crate: not only whether a line matches, but where the match
    /// ends (prefix chains) or starts (suffix chains). The steps are written
    /// out once per kind, position and direction, so each copy needs its own
    /// cases.
    #[test]
    fn chain_steps_find_the_bounds_the_regex_crate_finds() {
        use rand::rngs::StdRng;
        use rand::seq::IndexedRandom;
        use rand::{RngExt, SeedableRng};

        const ATOMS: &[&str] = &[
            "_",
            "_d",
            "[a-c]+",
            "[a-c]{2,}",
            "[a-c9]+",
            "[a-c9]{3,}",
            r"\w+",
            r"\w{2,}",
            r"\s+",
            r"\s{2,}",
            "[a-c]{1,3}",
            "[a-c9]{2,3}",
            r"\w{1,3}",
            r"\w{2,3}",
            r"\s{1,2}",
        ];
        const PIECES: &[&str] = &[
            "_", "_d", "a", "ab", "abca", "9", "c9a", "é", " ", "  ", "\r", "d", "#", "(",
        ];

        let mut rng = StdRng::seed_from_u64(1);
        // Which step kinds each direction met first and later.
        let mut kinds = std::collections::BTreeSet::new();
        let mut check = |pattern: &str, rng: &mut StdRng| {
            let analysis = RegexAnalysis::analyze(pattern).unwrap();
            let (chain, prefix) = match &analysis.fast_path {
                Some(FastRegexPath::PrefixChain(c)) => (c, true),
                Some(FastRegexPath::SuffixChain(c)) => (c, false),
                _ => return,
            };
            for (i, step) in chain.steps.iter().enumerate() {
                let kind = format!("{step:?}");
                let kind = kind.split([' ', '(']).next().unwrap().to_string();
                kinds.insert((prefix, i > 0, kind));
            }
            let at_start = Regex::new(&format!(r"\A(?:{pattern})")).unwrap();
            let whole = Regex::new(&format!(r"\A(?:{pattern})\z")).unwrap();
            for _ in 0..300 {
                let mut line = String::new();
                for _ in 0..rng.random_range(0..7) {
                    line.push_str(PIECES.choose(rng).unwrap());
                }
                // `#` starts every prefix chain here and `(` ends every
                // suffix chain.
                let anchor = if prefix {
                    line.len().min(1)
                } else {
                    line.len()
                };
                if line.is_char_boundary(anchor) {
                    line.insert(anchor, if prefix { '#' } else { '(' });
                }
                // The steps read a whole file: what follows the line must
                // not take part. One `\r` before the line's end is part of
                // the line end.
                let end = ["", "\r", "\n_a", "\r\n_a", "\r\n  "].choose(rng).unwrap();
                let file = format!("{line}{end}");
                let bytes = file.as_bytes();
                if !end.starts_with('\r') && line.ends_with('\r') {
                    line.pop();
                }
                let needs_regex = !line.is_ascii() || line.contains('\r');
                let what = |p: usize| format!("{pattern:?} at byte {p} of {line:?}");
                for p in chain.anchor_finder.find_iter(line.as_bytes()) {
                    let after = p + chain.anchor_len;
                    let (got, want) = if prefix {
                        let got = chain.match_forward_tail(bytes, after);
                        if after < bytes.len() && chain.adj_table[bytes[after] as usize] == 1 {
                            assert_eq!(
                                chain.match_forward_tail_after_adj(bytes, after),
                                got,
                                "{}",
                                what(p)
                            );
                        }
                        (got, at_start.find(&line[p..]).map(|m| p + m.end()))
                    } else {
                        // A match may not start before `min_pos`.
                        let min_pos = rng.random_range(0..=p);
                        let got = chain.match_backward_head(bytes, min_pos, p);
                        if p > 0 && chain.adj_table[bytes[p - 1] as usize] == 1 {
                            assert_eq!(
                                chain.match_backward_head_after_adj(bytes, min_pos, p),
                                got,
                                "{}",
                                what(p)
                            );
                        }
                        let start = (min_pos..p)
                            .filter(|&s| line.is_char_boundary(s))
                            .find(|&s| whole.is_match(&line[s..after]));
                        (got, start)
                    };
                    match got {
                        ChainMatch::Matched(at) => assert_eq!(Some(at), want, "{}", what(p)),
                        ChainMatch::NoMatch => assert_eq!(None, want, "{}", what(p)),
                        ChainMatch::NonAscii => {
                            assert!(needs_regex, "{} gave up on plain ASCII", what(p))
                        }
                    }
                }
                if !line.ends_with('\r') {
                    let path = analysis.fast_path.as_ref().unwrap();
                    assert_eq!(
                        path.is_match_str(&line, &analysis.regex),
                        analysis.regex.is_match(&line),
                        "{pattern:?} on {line:?}"
                    );
                }
            }
        };
        for a in ATOMS {
            check(&format!("#{a}"), &mut rng);
            check(&format!(r"{a}\("), &mut rng);
            for class in ["[a-c]+", "[a-c9]{1,2}", r"\w+"] {
                check(&format!(r"\s+{a}{class}\("), &mut rng);
                check(&format!(r"[0-9]{a}{class}\("), &mut rng);
            }
            for b in ATOMS {
                check(&format!("#{a}{b}"), &mut rng);
                check(&format!(r"{a}{b}\("), &mut rng);
            }
        }
        // 5 kinds of class step first and later, and 2 kinds of literal step
        // later (a literal next to the anchor is part of it), both ways.
        assert_eq!(kinds.len(), 24, "{kinds:?}");
    }

    fn chain(pattern: &str) -> AsciiChain {
        match RegexAnalysis::analyze(pattern).unwrap().fast_path {
            Some(FastRegexPath::PrefixChain(c) | FastRegexPath::SuffixChain(c)) => c,
            other => panic!("{pattern:?} is not a chain: {other:?}"),
        }
    }

    /// What a chain knows ahead of the scan. Most of it only makes the scan
    /// faster, so a wrong answer elsewhere would not give it away.
    #[test]
    fn chains_know_what_speeds_up_their_scan() {
        // A byte every match holds, other than the anchor's first.
        for (pattern, want) in [
            (r"fn\s+_", Some(b'_')),
            (r"fn\s+_x", Some(b'_')),
            (r"a\s+a", None),
            (r"a\s+ab", Some(b'b')),
            (r"a\s+a\s+_", Some(b'_')),
            (r"[a-z]+_[a-z]+\(", Some(b'_')),
            (r"[a-z]+\(", None),
        ] {
            assert_eq!(chain(pattern).required_byte, want, "{pattern:?}");
        }
        // The bytes allowed next to the anchor, when they are one range.
        for (pattern, want) in [
            ("fn[a-c]+", Some((b'a', 2))),
            ("fn[a-c]", Some((b'a', 2))),
            ("fn([a-c]{2,3})", Some((b'a', 2))),
            ("fn()[a-c]", Some((b'a', 2))),
            ("fn(?-u:[a-c])+", Some((b'a', 2))),
            ("fnx+", Some((b'x', 0))),
            ("fn[ac]+", None),
            (r"fn\w+", None),
            (r"[a-c]+\(", Some((b'a', 2))),
            (r"[a-c]{1,2}\(", Some((b'a', 2))),
            (r"[ac]+\(", None),
        ] {
            assert_eq!(chain(pattern).adj_range, want, "{pattern:?}");
        }
        for (pattern, overlaps) in [("fn[x-z]", false), ("aba[x-z]", true), ("aa[x-z]", true)] {
            assert_eq!(chain(pattern).anchor_self_overlaps, overlaps, "{pattern:?}");
        }
        // Fixed-length classes may overlap what follows them.
        for (pattern, shortest) in [
            ("fn[a-c]{3}_x[a-c]", 2 + 3 + 2 + 1),
            ("fn[a-c]{2}[b-d]+", 2 + 2 + 1),
            (r"[a-c]{2}[b-d]{2}xy\(z", 2 + 2 + 4),
        ] {
            assert_eq!(chain(pattern).min_total_len, shortest, "{pattern:?}");
        }
        // Decided without the regex engine when all is ASCII.
        let (prefix, suffix) = (chain(r"fn\s+\w+\("), chain(r"[a-c]+\("));
        assert_eq!(prefix.is_match_prefix_line(b"fn ab("), Some(true));
        assert_eq!(prefix.is_match_prefix_line(b"fn ab"), Some(false));
        assert_eq!(suffix.is_match_suffix_line(b"ab("), Some(true));
        assert_eq!(suffix.is_match_suffix_line(b"ab"), Some(false));
        // Backwards from the very end of the text, and from past it.
        assert_eq!(
            suffix.match_backward_head(b"ab", 0, 2),
            ChainMatch::Matched(0)
        );
        assert_eq!(
            suffix.match_backward_head_after_adj(b"ab", 0, 2),
            ChainMatch::Matched(0)
        );
        assert_eq!(suffix.match_backward_head(b"ab", 0, 3), ChainMatch::NoMatch);
        assert_eq!(
            suffix.match_backward_head_after_adj(b"ab", 0, 3),
            ChainMatch::NoMatch
        );
    }

    #[test]
    fn only_plain_ascii_chains_are_compiled() {
        for pattern in [
            "é[a-c]+",
            "fn(?:xy)+",
            "fn[a-c]*x",
            "fn[a-c]+?x",
            "(?s)fn.+x",
            "(?s)fn[a-c]+x",
            r"\bfn\s+x",
        ] {
            let path = RegexAnalysis::analyze(pattern).unwrap().fast_path;
            assert!(path.is_none(), "{pattern:?}: {path:?}");
        }
        // The class ends at the first character that is not ASCII.
        let analysis = RegexAnalysis::analyze(r"fn[a-\x{80}]+").unwrap();
        let path = analysis.fast_path.as_ref().expect("a chain");
        assert!(path.is_match_str("fn\u{80}", &analysis.regex));

        for (pattern, look) in [("^a", true), (r"\Aa", true), (r"\ba", true), ("ab", false)] {
            assert_eq!(
                RegexAnalysis::analyze(pattern).unwrap().has_start_look,
                look,
                "{pattern:?}"
            );
        }
    }

    #[test]
    fn slow_patterns_name_two_bytes_to_look_for() {
        for (pattern, want) in [
            ("a.*b", "ab"),
            ("(a).*b", "ab"),
            ("(?:a.?)+.*b", "ab"),
            (" .*é.*a.*b", "ab"),
            ("a.*a.*b", "ab"),
            ("a.*b.*c", "ab"),
            ("xy.*z", "xy"),
            ("(?:x.?)*b.*", "b"),
            // A trigram or a chain already does better.
            ("abc.*d", ""),
            ("a[b-d]", ""),
        ] {
            let got = RegexAnalysis::analyze(pattern).unwrap().required_bytes;
            assert_eq!(String::from_utf8(got).unwrap(), want, "{pattern:?}");
        }
    }

    /// The text a file must hold to be looked at, spelled out. One group too
    /// many, or a branch left out, and a search silently skips files.
    #[test]
    fn required_text_is_exactly_this() {
        let groups = |want: &[&[&str]]| -> Vec<Vec<String>> {
            want.iter()
                .map(|g| g.iter().map(|s| s.to_string()).collect())
                .collect()
        };
        for (pattern, want) in [
            // Case variants, repeated or written as byte classes.
            ("(?i)(?:ab){2}", &[&["abab"][..]][..]),
            ("(?i-u:foo)", &[&["foo"]]),
            // Every branch counts, unless one may match nothing.
            ("(abc)|def", &[&["abc", "def"]]),
            ("(?:abcx*)+|def", &[&["abc", "def"]]),
            ("(?:abcx*)*|def", &[]),
            // Short text next to a small class, one string per character.
            ("fn([xy])", &[&["fnx", "fny"]]),
            ("(fn[xy])", &[&["fnx", "fny"]]),
            ("(?:fn[xy])+", &[&["fnx", "fny"]]),
            ("(?:fn[xy])*", &[]),
            ("fn(?-u:[xy])", &[&["fnx", "fny"]]),
            (r"fn(?-u:[\x7e\x7f])", &[&["fn~", "fn\x7f"]]),
            // The smallest group, the first of equal ones.
            ("fn[x-z].*ab[xy]", &[&["abx", "aby"]]),
            ("fn[xy].*ab[x-z]", &[&["fnx", "fny"]]),
            ("fn[xy].*ab[xy]", &[&["fnx", "fny"]]),
            // No line holds a `\n`, unless the pattern asks for one.
            (r"fn[\t-\x{b}]", &[&["fn\t", "fn\x0b"]]),
            (r"fn(?-u:[\t-\x{b}])", &[&["fn\t", "fn\x0b"]]),
            (r"fn[\nx]", &[&["fn\n", "fnx"]]),
            (r"fn(?-u:[\nx])", &[&["fn\n", "fnx"]]),
        ] {
            assert_eq!(constraints(pattern), groups(want), "{pattern:?}");
        }
        // At most 64 characters as written, and 32 once folded.
        for (pattern, strings) in [
            ("fn[А-я]", Some(32)),
            (r"fn[А-я\x{1c80}]", None),
            ("fn[а-я]", Some(32)),
            ("fn[а-я0]", None),
        ] {
            let got = constraints(pattern).first().map(Vec::len);
            assert_eq!(got, strings, "{pattern:?}");
        }
    }

    #[test]
    fn only_whole_literals_are_searched_for_as_text() {
        let exact = |pattern: &str| {
            let hir = regex_syntax::parse(pattern).unwrap();
            match compile_fast_path(&hir) {
                Some(FastRegexPath::ExactSensitive { literal, .. }) => Some((literal, true)),
                Some(FastRegexPath::ExactAsciiCi { lower }) => Some((lower, false)),
                _ => None,
            }
        };
        for (pattern, want) in [
            ("fn()x", Some(("fnx", true))),
            ("f(n)", Some(("fn", true))),
            ("a(b{3})c", Some(("abbbc", true))),
            ("ab{17}c", None),
            ("aé", Some(("aé", true))),
            ("(?i)sk_a", Some(("sk_a", false))),
            // Part of it in any case, part as written.
            ("a(?i:b)", None),
            ("(?i:b)a", None),
            ("é(?i:b)", None),
            ("(?i:b)é", None),
            // Not every form of one letter: `ſ` and the Kelvin sign are.
            ("[AB](?i:x)", None),
            ("[Ss](?i:x)", None),
            ("[Kk](?i:x)", None),
        ] {
            let want = want.map(|(text, case): (&str, bool)| (text.to_string(), case));
            assert_eq!(exact(pattern), want, "{pattern:?}");
        }
        // A line break never gets as far as a shortcut; if one did, none
        // would take it.
        for pattern in [r"a\nb", r"a\rb", r"a\n[b-c]+", r"a\r[b-c]+"] {
            let hir = regex_syntax::parse(pattern).unwrap();
            assert!(compile_fast_path(&hir).is_none(), "{pattern:?}");
        }
    }

    /// When a search may look at the lines holding a literal instead of
    /// running the regex over whole files. A wrong "yes" to the first
    /// question loses matches; a wrong answer to the second is only slow.
    #[test]
    fn lines_are_picked_by_a_literal_only_when_that_is_sound() {
        let analysis = |pattern: &str| RegexAnalysis::analyze(pattern).unwrap();
        for (pattern, literal, want) in [
            (r"\w+_probe", "_probe", true),
            (r"(?m)^\w+_probe\b", "_probe", true),
            // Sound too, but `^` is parsed as the start of the text, so the
            // regex runs over the whole file.
            (r"^\w+_probe\b", "_probe", false),
            // A match may start on another line than the literal's.
            (r"\w+\n_probe", "_probe", false),
            // Line by line, every line would be the start of the text.
            (r"\A\w+_probe", "_probe", false),
            // Letters outside ASCII have more forms than the scan knows.
            (r"\w+_prübe", "_prübe", false),
        ] {
            let got = analysis(pattern).lines_must_hold(literal);
            assert_eq!(got, want, "{pattern:?}");
        }
        for (pattern, literal, want) in [
            (r"probe_\w+", "probe_", true),
            (r"\bprobe_\w+", "PROBE_", true),
            (r"\w+_probe", "_probe", false),
            // One branch starts with it, the other does not.
            (r"(?:probe_|other_)\w+", "probe_", false),
            // The start is too short to skip along.
            (r"pr\w+", "probe", false),
        ] {
            let got = analysis(pattern).starts_with_literal(literal);
            assert_eq!(got, want, "{pattern:?}");
        }
    }

    /// `\b` and `\w` keep their Unicode meaning on a line that needs it.
    #[test]
    fn a_line_is_matched_the_same_with_or_without_the_ascii_regex() {
        let word = RegexAnalysis::analyze(r"\bprobe\w*").unwrap();
        assert!(word.ascii_regex.is_some());
        assert_eq!(word.find_in_line("a probe_x"), Some((2, 9)));
        assert_eq!(word.find_in_line("aprobe"), None);
        assert_eq!(word.find_in_line("éprobe"), None);
        assert_eq!(word.find_in_line("é probeé"), Some((3, 10)));
        let plain = RegexAnalysis::analyze(r"probe\w*").unwrap();
        assert!(plain.ascii_regex.is_none());
        assert_eq!(plain.find_in_line("aprobe_x"), Some((1, 8)));
    }
}
