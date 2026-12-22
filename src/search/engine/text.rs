//! Split out of the search engine module; see `engine/mod.rs`.

use super::*;

/// Precomputed rare-pair ASCII case-insensitive substring matcher for scanning
/// many short strings (such as symbol names) with zero per-item setup.
///
/// Uses inlined SSE2 16-byte scanning (`span >= 16`), 8-byte SWAR scanning
/// (`span >= 8`), and 3-instruction SWAR `u64` verification (`nlen <= 8`),
/// with a tight scalar fallback for tiny haystacks.
#[derive(Clone, Copy)]
pub(super) struct AsciiCiNeedle<'a> {
    needle: &'a [u8],
    pos1: usize,
    b1_lo: u8,
    m1: u8,
    pos2: usize,
    b2_lo: u8,
    m2: u8,
    pos3: usize,
    b3_lo: u8,
    m3: u8,
    swar_b1: u64,
    swar_m1: u64,
    swar_b2: u64,
    swar_m2: u64,
    swar_expected: u64,
    swar_fold_mask: u64,
    swar_len_mask: u64,
}

impl<'a> AsciiCiNeedle<'a> {
    #[inline]
    pub(super) fn new(needle_lower: &'a [u8]) -> Self {
        let nlen = needle_lower.len();
        let (pos1, pos2) = if nlen >= 2 {
            select_rare_pair(needle_lower)
        } else {
            (0, 0)
        };
        let b1_lo = needle_lower.get(pos1).copied().unwrap_or(0);
        let b2_lo = needle_lower.get(pos2).copied().unwrap_or(0);
        let m1 = if b1_lo.is_ascii_lowercase() { 0x20 } else { 0 };
        let m2 = if b2_lo.is_ascii_lowercase() { 0x20 } else { 0 };
        let pos3 = if nlen == 3 { 3 - pos1 - pos2 } else { 0 };
        let b3_lo = needle_lower.get(pos3).copied().unwrap_or(0);
        let m3 = if b3_lo.is_ascii_lowercase() { 0x20 } else { 0 };

        let mut swar_expected = 0u64;
        let mut swar_fold_mask = 0u64;
        let swar_len_mask = if nlen >= 8 {
            u64::MAX
        } else if nlen == 0 {
            0
        } else {
            (1u64 << (nlen * 8)) - 1
        };
        if (1..=8).contains(&nlen) {
            for (k, &nb) in needle_lower.iter().enumerate() {
                swar_expected |= (nb as u64) << (k * 8);
                if nb.is_ascii_lowercase() {
                    swar_fold_mask |= 0x20u64 << (k * 8);
                }
            }
        }
        Self {
            needle: needle_lower,
            pos1,
            b1_lo,
            m1,
            pos2,
            b2_lo,
            m2,
            pos3,
            b3_lo,
            m3,
            swar_b1: u64::from_ne_bytes([b1_lo; 8]),
            swar_m1: u64::from_ne_bytes([m1; 8]),
            swar_b2: u64::from_ne_bytes([b2_lo; 8]),
            swar_m2: u64::from_ne_bytes([m2; 8]),
            swar_expected,
            swar_fold_mask,
            swar_len_mask,
        }
    }

    #[inline(always)]
    unsafe fn verify_at(&self, ptr: *const u8, hlen: usize, cand: usize) -> bool {
        let nlen = self.needle.len();
        if nlen <= 8 && cand + 8 <= hlen {
            let w = (ptr.add(cand) as *const u64).read_unaligned();
            ((w | self.swar_fold_mask) & self.swar_len_mask) == self.swar_expected
        } else if nlen == 2 {
            (*ptr.add(cand + self.pos1) | self.m1) == self.b1_lo
                && (*ptr.add(cand + self.pos2) | self.m2) == self.b2_lo
        } else if nlen == 3 {
            (*ptr.add(cand + self.pos1) | self.m1) == self.b1_lo
                && (*ptr.add(cand + self.pos2) | self.m2) == self.b2_lo
                && (*ptr.add(cand + self.pos3) | self.m3) == self.b3_lo
        } else {
            std::slice::from_raw_parts(ptr.add(cand), nlen).eq_ignore_ascii_case(self.needle)
        }
    }

    #[inline(always)]
    pub(super) fn contains_bytes(&self, haystack: &[u8]) -> bool {
        let nlen = self.needle.len();
        if nlen == 0 {
            return true;
        }
        let hlen = haystack.len();
        if hlen < nlen {
            return false;
        }
        let max_start = hlen - nlen;
        let span = max_start + 1;
        let ptr = haystack.as_ptr();
        if nlen == 1 {
            let b1 = self.b1_lo;
            let m1 = self.m1;
            #[cfg(target_arch = "x86_64")]
            if span >= 16 {
                use std::arch::x86_64::*;
                // SAFETY: SSE2 is guaranteed on x86_64; `span == hlen >= 16`.
                unsafe {
                    let vb1 = _mm_set1_epi8(b1 as i8);
                    let vm1 = _mm_set1_epi8(m1 as i8);
                    let mut i = 0usize;
                    while i + 16 <= span {
                        let v = _mm_loadu_si128(ptr.add(i) as *const __m128i);
                        let eq = _mm_cmpeq_epi8(_mm_or_si128(v, vm1), vb1);
                        if _mm_movemask_epi8(eq) != 0 {
                            return true;
                        }
                        i += 16;
                    }
                    if i < span {
                        let v = _mm_loadu_si128(ptr.add(span - 16) as *const __m128i);
                        let eq = _mm_cmpeq_epi8(_mm_or_si128(v, vm1), vb1);
                        if _mm_movemask_epi8(eq) != 0 {
                            return true;
                        }
                    }
                    return false;
                }
            }
            if span >= 8 {
                const LO: u64 = 0x0101_0101_0101_0101;
                const HI: u64 = 0x8080_8080_8080_8080;
                // SAFETY: `span == hlen >= 8`.
                unsafe {
                    let mut i = 0usize;
                    while i + 8 <= span {
                        let w = (ptr.add(i) as *const u64).read_unaligned();
                        let x = (w | self.swar_m1) ^ self.swar_b1;
                        if (x.wrapping_sub(LO) & !x & HI) != 0 {
                            return true;
                        }
                        i += 8;
                    }
                    if i < span {
                        let w = (ptr.add(span - 8) as *const u64).read_unaligned();
                        let x = (w | self.swar_m1) ^ self.swar_b1;
                        if (x.wrapping_sub(LO) & !x & HI) != 0 {
                            return true;
                        }
                    }
                    return false;
                }
            }
            let mut i = 0usize;
            while i <= max_start {
                // SAFETY: `i <= haystack.len() - 1`.
                if (unsafe { *ptr.add(i) } | m1) == b1 {
                    return true;
                }
                i += 1;
            }
            return false;
        }

        let p1 = self.pos1;
        let p2 = self.pos2;
        let b1 = self.b1_lo;
        let m1 = self.m1;
        let b2 = self.b2_lo;
        let m2 = self.m2;

        // 16-byte inlined SSE2 path for `span >= 16` (typical long symbol names).
        #[cfg(target_arch = "x86_64")]
        if span >= 16 {
            use std::arch::x86_64::*;
            // SAFETY: SSE2 is guaranteed on x86_64. For `off <= span - 16`,
            // `off + p + 15 <= max_start - 15 + (nlen - 1) + 15 == hlen - 1`.
            unsafe {
                let vb1 = _mm_set1_epi8(b1 as i8);
                let vm1 = _mm_set1_epi8(m1 as i8);
                let vb2 = _mm_set1_epi8(b2 as i8);
                let vm2 = _mm_set1_epi8(m2 as i8);
                let mut i = 0usize;
                loop {
                    let v1 = _mm_loadu_si128(ptr.add(i + p1) as *const __m128i);
                    let v2 = _mm_loadu_si128(ptr.add(i + p2) as *const __m128i);
                    let eq1 = _mm_cmpeq_epi8(_mm_or_si128(v1, vm1), vb1);
                    let eq2 = _mm_cmpeq_epi8(_mm_or_si128(v2, vm2), vb2);
                    let mut mask = _mm_movemask_epi8(_mm_and_si128(eq1, eq2)) as u32;
                    while mask != 0 {
                        let cand = i + mask.trailing_zeros() as usize;
                        if nlen == 2 || self.verify_at(ptr, hlen, cand) {
                            return true;
                        }
                        mask &= mask - 1;
                    }
                    let next = i + 16;
                    if next + 16 <= span {
                        i = next;
                    } else if i < span - 16 {
                        i = span - 16;
                    } else {
                        return false;
                    }
                }
            }
        }

        // 8-byte SWAR path for `span >= 8` (most medium-length symbol names).
        if span >= 8 {
            const LO: u64 = 0x0101_0101_0101_0101;
            const HI: u64 = 0x8080_8080_8080_8080;
            // SAFETY: For `off <= span - 8`, `off + p + 7 <= hlen - 1`.
            unsafe {
                let mut i = 0usize;
                loop {
                    let w1 = (ptr.add(i + p1) as *const u64).read_unaligned();
                    let x1 = (w1 | self.swar_m1) ^ self.swar_b1;
                    let hits1 = x1.wrapping_sub(LO) & !x1 & HI;
                    if hits1 != 0 {
                        let w2 = (ptr.add(i + p2) as *const u64).read_unaligned();
                        let x2 = (w2 | self.swar_m2) ^ self.swar_b2;
                        let mut hits = hits1 & (x2.wrapping_sub(LO) & !x2 & HI);
                        while hits != 0 {
                            let cand = i + (hits.trailing_zeros() >> 3) as usize;
                            // Always verify because SWAR subtraction can borrow
                            // into an adjacent `0x01` byte when the prior byte is `0x00`.
                            if self.verify_at(ptr, hlen, cand) {
                                return true;
                            }
                            hits &= hits - 1;
                        }
                    }
                    let next = i + 8;
                    if next + 8 <= span {
                        i = next;
                    } else if i < span - 8 {
                        i = span - 8;
                    } else {
                        return false;
                    }
                }
            }
        }

        let mut i = 0usize;
        if nlen == 2 {
            while i <= max_start {
                // SAFETY: `i <= haystack.len() - 2` and `p1, p2 < 2`.
                let h1 = unsafe { *ptr.add(i + p1) };
                if (h1 | m1) == b1 && (unsafe { *ptr.add(i + p2) } | m2) == b2 {
                    return true;
                }
                i += 1;
            }
            return false;
        }
        if nlen == 3 {
            let p3 = self.pos3;
            let b3 = self.b3_lo;
            let m3 = self.m3;
            while i <= max_start {
                // SAFETY: `i <= haystack.len() - 3` and `p1, p2, p3 < 3`.
                let h1 = unsafe { *ptr.add(i + p1) };
                if (h1 | m1) == b1
                    && (unsafe { *ptr.add(i + p2) } | m2) == b2
                    && (unsafe { *ptr.add(i + p3) } | m3) == b3
                {
                    return true;
                }
                i += 1;
            }
            return false;
        }
        while i <= max_start {
            // SAFETY: `i <= haystack.len() - nlen` and `p1, p2 < nlen`.
            let h1 = unsafe { *ptr.add(i + p1) };
            if (h1 | m1) == b1
                && (unsafe { *ptr.add(i + p2) } | m2) == b2
                && unsafe { self.verify_at(ptr, hlen, i) }
            {
                return true;
            }
            i += 1;
        }
        false
    }
}

/// Case-insensitive substring search without heap allocation.
/// `needle_lower` must be folded ([`fold_str`]). An ASCII needle is compared
/// byte by byte, ASCII-case-insensitively; otherwise (or when the haystack
/// holds a `ſ` or Kelvin sign the needle could match) by Unicode simple
/// case folding, as the trigram index folds content.
#[inline]
pub(super) fn contains_case_insensitive(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if !ascii_fold_suffices(haystack, needle_lower) {
        return unicode_ci_find(haystack, needle_lower).is_some();
    }
    AsciiCiNeedle::new(needle_lower.as_bytes()).contains_bytes(haystack.as_bytes())
}

/// Maximum length of content to return per match (in bytes)
pub(super) const MAX_CONTENT_LENGTH: usize = 500;

/// Context to show on each side of the match
const MATCH_CONTEXT_CHARS: usize = 200;

/// Result of truncating content around a match
#[cfg(test)]
pub(super) struct TruncatedContent {
    pub(super) content: String,
    pub(super) match_start: usize,
    pub(super) match_end: usize,
    pub(super) was_truncated: bool,
}

/// Truncates a line around the match position, preserving context on both sides.
/// Returns the truncated content with ellipsis indicators if truncated.
#[cfg(test)]
#[inline]
pub(super) fn truncate_around_match(
    line: &str,
    match_start: usize,
    match_end: usize,
) -> TruncatedContent {
    // If line is short enough, return as-is
    if line.len() <= MAX_CONTENT_LENGTH {
        return TruncatedContent {
            content: line.to_string(),
            match_start,
            match_end,
            was_truncated: false,
        };
    }

    // Calculate window around the match
    let window_start = match_start.saturating_sub(MATCH_CONTEXT_CHARS);
    let window_end = (match_end + MATCH_CONTEXT_CHARS).min(line.len());

    // Find safe UTF-8 boundaries
    let safe_start = find_char_boundary_floor(line, window_start);
    let safe_end = find_char_boundary_ceil(line, window_end);

    // Build truncated string with ellipsis indicators
    // "…" (U+2026) is 3 bytes in UTF-8; pre-allocate enough space for both ellipses.
    const ELLIPSIS_BYTE_LEN: usize = '…'.len_utf8(); // 3
    let prefix_truncated = safe_start > 0;
    let suffix_truncated = safe_end < line.len();
    let extra_bytes = if prefix_truncated {
        ELLIPSIS_BYTE_LEN
    } else {
        0
    } + if suffix_truncated {
        ELLIPSIS_BYTE_LEN
    } else {
        0
    };
    let mut result = String::with_capacity(safe_end - safe_start + extra_bytes);

    if prefix_truncated {
        result.push('…');
    }
    result.push_str(&line[safe_start..safe_end]);
    if suffix_truncated {
        result.push('…');
    }

    // Adjust match positions relative to the new string.
    // "…" is 3 bytes in UTF-8, so the prefix shifts byte offsets by ELLIPSIS_BYTE_LEN.
    let offset = safe_start;
    let new_match_start = if prefix_truncated {
        match_start - offset + ELLIPSIS_BYTE_LEN
    } else {
        match_start - offset
    };
    let new_match_end = if prefix_truncated {
        match_end - offset + ELLIPSIS_BYTE_LEN
    } else {
        match_end - offset
    };

    TruncatedContent {
        content: result,
        match_start: new_match_start,
        match_end: new_match_end,
        was_truncated: true,
    }
}

/// Append a (possibly truncated) line around `match_start..match_end` directly
/// into `dst`, returning `(text_start, text_len, adj_match_start, adj_match_end, was_truncated)`.
/// Lets [`super::TopHits::finish`] store all kept hits for a file in a single
/// contiguous `String` allocation instead of one `String` per hit.
#[inline]
pub(super) fn truncate_around_match_into(
    dst: &mut String,
    line: &str,
    match_start: usize,
    match_end: usize,
) -> (u32, u32, usize, usize, bool) {
    let text_start = dst.len() as u32;
    if line.len() <= MAX_CONTENT_LENGTH {
        dst.push_str(line);
        return (text_start, line.len() as u32, match_start, match_end, false);
    }

    let window_start = match_start.saturating_sub(MATCH_CONTEXT_CHARS);
    let window_end = (match_end + MATCH_CONTEXT_CHARS).min(line.len());
    let safe_start = find_char_boundary_floor(line, window_start);
    let safe_end = find_char_boundary_ceil(line, window_end);

    const ELLIPSIS_BYTE_LEN: usize = '…'.len_utf8(); // 3
    let prefix_truncated = safe_start > 0;
    let suffix_truncated = safe_end < line.len();

    if prefix_truncated {
        dst.push('…');
    }
    dst.push_str(&line[safe_start..safe_end]);
    if suffix_truncated {
        dst.push('…');
    }
    let text_len = (dst.len() - text_start as usize) as u32;
    let new_match_start = if prefix_truncated {
        match_start - safe_start + ELLIPSIS_BYTE_LEN
    } else {
        match_start - safe_start
    };
    let new_match_end = if prefix_truncated {
        match_end - safe_start + ELLIPSIS_BYTE_LEN
    } else {
        match_end - safe_start
    };
    (text_start, text_len, new_match_start, new_match_end, true)
}

/// Find the largest valid char boundary <= pos
#[inline]
pub(super) fn find_char_boundary_floor(s: &str, pos: usize) -> usize {
    if pos >= s.len() {
        return s.len();
    }
    let mut p = pos;
    while p > 0 && !s.is_char_boundary(p) {
        p -= 1;
    }
    p
}

/// Find the smallest valid char boundary >= pos
#[inline]
pub(super) fn find_char_boundary_ceil(s: &str, pos: usize) -> usize {
    if pos >= s.len() {
        return s.len();
    }
    let mut p = pos;
    while p < s.len() && !s.is_char_boundary(p) {
        p += 1;
    }
    p
}

/// Case-insensitive substring search by Unicode simple case folding.
///
/// `needle_folded` must already be folded ([`fold_str`]). Folds each
/// haystack char with [`fold_char`] (one char to one char, as ripgrep's
/// `-i` does) and returns byte offsets into the ORIGINAL `haystack`, which
/// always fall on char boundaries. Used when the ASCII scan is not enough
/// (see [`ascii_fold_suffices`]), so its O(n·m) cost is acceptable.
pub(super) fn unicode_ci_find(haystack: &str, needle_folded: &str) -> Option<(usize, usize)> {
    let needle: Vec<char> = needle_folded.chars().collect();
    if needle.is_empty() {
        return Some((0, 0));
    }
    'start: for (start, _) in haystack.char_indices() {
        let mut end = start;
        let mut chars = haystack[start..].chars();
        for &n in &needle {
            match chars.next() {
                Some(c) if fold_char(c) == n => end += c.len_utf8(),
                _ => continue 'start,
            }
        }
        return Some((start, end));
    }
    None
}

/// Find match position using case-insensitive search
#[inline]
pub(super) fn find_match_position_case_insensitive(
    haystack: &str,
    needle_lower: &str,
) -> Option<(usize, usize)> {
    if needle_lower.is_empty() {
        return Some((0, 0));
    }
    // Unicode fold, returning original-string byte offsets (see
    // contains_case_insensitive).
    if !ascii_fold_suffices(haystack, needle_lower) {
        return unicode_ci_find(haystack, needle_lower);
    }
    let needle_len = needle_lower.len();
    if haystack.len() < needle_len {
        return None;
    }

    let needle_bytes = needle_lower.as_bytes();
    let haystack_bytes = haystack.as_bytes();
    let first_needle = needle_bytes[0];
    let first_needle_upper = if first_needle.is_ascii_lowercase() {
        first_needle - 32
    } else {
        first_needle
    };

    let mut i = 0;
    let max_start = haystack_bytes.len() - needle_len;

    while i <= max_start {
        let h = haystack_bytes[i];
        if h == first_needle || h == first_needle_upper {
            let mut matched = true;
            for j in 1..needle_len {
                let h = haystack_bytes[i + j];
                let h_lower = if h.is_ascii_uppercase() { h + 32 } else { h };
                if h_lower != needle_bytes[j] {
                    matched = false;
                    break;
                }
            }
            if matched {
                return Some((i, i + needle_len));
            }
        }
        i += 1;
    }
    None
}

/// Path filter from explicit include/exclude strings plus the query's globs.
pub(super) fn merged_path_filter(
    parsed: &ParsedQuery,
    include_patterns: &str,
    exclude_patterns: &str,
) -> Result<PathFilter> {
    let mut include: Vec<&str> = include_patterns
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let mut exclude: Vec<&str> = exclude_patterns
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    include.extend(parsed.include_globs.iter().map(String::as_str));
    exclude.extend(parsed.exclude_globs.iter().map(String::as_str));
    PathFilter::from_delimited(&include.join(";"), &exclude.join(";"))?
        .and_include(&parsed.lang_globs)
}

/// 0-based character column of `byte_offset` within `line`.
#[inline]
pub(super) fn char_column(line: &str, byte_offset: usize) -> usize {
    let end = byte_offset.min(line.len());
    let prefix = &line[..end];
    if prefix.is_ascii() {
        end
    } else {
        prefix.chars().count()
    }
}

/// Fast ASCII-oriented `str::trim_start()`: skips leading runs of spaces
/// 8 bytes at a time via SWAR, handles tabs/short prefixes in a tight byte
/// loop, and falls back to `str::trim_start()` only for control or non-ASCII bytes.
#[inline]
pub(super) fn trim_start_ascii_fast(s: &str) -> &str {
    const SPACES: u64 = 0x2020_2020_2020_2020;
    let bytes = s.as_bytes();
    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let mut i = 0usize;
    while i + 8 <= len {
        // SAFETY: `i + 8 <= len`.
        let w = unsafe { (ptr.add(i) as *const u64).read_unaligned() };
        let diff = w ^ SPACES;
        if diff != 0 {
            i += (diff.trailing_zeros() >> 3) as usize;
            break;
        }
        i += 8;
    }
    while i < len {
        match bytes[i] {
            b' ' | b'\t' => i += 1,
            b if b > b' ' && b < 0x80 => return &s[i..],
            _ => return s[i..].trim_start(),
        }
    }
    ""
}

/// Fast literal substring check for short lines/names without building a
/// Two-Way `StrSearcher` table on every call.
#[inline]
pub(super) fn contains_bytes_fast(haystack: &[u8], needle: &[u8]) -> bool {
    let nlen = needle.len();
    if nlen == 0 {
        return true;
    }
    if haystack.len() < nlen {
        return false;
    }
    let first = needle[0];
    let max_start = haystack.len() - nlen;
    let mut off = 0usize;
    while let Some(rel) = memchr::memchr(first, &haystack[off..=max_start]) {
        let pos = off + rel;
        if &haystack[pos..pos + nlen] == needle {
            return true;
        }
        off = pos + 1;
    }
    false
}

/// Check whether `name_bytes` still appears on `text_bytes`, probing the
/// symbol's recorded byte `col` in O(1) first before falling back to a full
/// line scan (handles files modified on disk since indexing or clamped columns).
#[inline]
pub(super) fn line_has_symbol_at_col(text_bytes: &[u8], name_bytes: &[u8], col: usize) -> bool {
    let end = col.saturating_add(name_bytes.len());
    if end <= text_bytes.len() && &text_bytes[col..end] == name_bytes {
        return true;
    }
    contains_bytes_fast(text_bytes, name_bytes)
}

/// Zero-allocation per-document symbol lookup over sorted [`FileSymbols`].
///
/// Hits arrive in ascending line order, so advancing a single cursor into the
/// sorted `&[PackedSymbol]` slice is amortized O(1) with zero heap allocations.
pub(super) struct SymbolLineMaps<'a> {
    symbols: crate::symbols::FileSymbols<'a>,
    cursor: usize,
}

impl<'a> SymbolLineMaps<'a> {
    #[inline]
    pub(super) fn build(symbols: crate::symbols::FileSymbols<'a>) -> Self {
        Self { symbols, cursor: 0 }
    }

    #[inline(always)]
    pub(super) fn line_slice(&mut self, line: usize) -> &'a [crate::symbols::store::PackedSymbol] {
        let packed = self.symbols.packed();
        let len = packed.len();
        if len == 0 {
            return &[];
        }
        let line_u32 = line as u32;
        if self.cursor < len {
            let cur_line = packed[self.cursor].line;
            if cur_line > line_u32 {
                if self.cursor == 0 || packed[self.cursor - 1].line < line_u32 {
                    return &[];
                }
                self.cursor = packed.partition_point(|s| s.line < line_u32);
            } else if cur_line < line_u32 {
                let mut i = self.cursor + 1;
                let limit = (i + 8).min(len);
                while i < limit && packed[i].line < line_u32 {
                    i += 1;
                }
                if i == limit && i < len && packed[i].line < line_u32 {
                    i += packed[i..].partition_point(|s| s.line < line_u32);
                }
                self.cursor = i;
            }
        } else if packed[len - 1].line >= line_u32 {
            self.cursor = packed.partition_point(|s| s.line < line_u32);
        } else {
            return &[];
        }
        let start = self.cursor;
        if start >= len || packed[start].line != line_u32 {
            return &[];
        }
        let mut end = start + 1;
        while end < len && packed[end].line == line_u32 {
            end += 1;
        }
        &packed[start..end]
    }

    /// Check whether a pre-fetched symbol slice for a line holds a still-present definition.
    #[inline]
    pub(super) fn is_definition_in_slice(
        &self,
        slice: &[crate::symbols::store::PackedSymbol],
        text: &str,
    ) -> bool {
        if slice.is_empty() {
            return false;
        }
        let fn_kind = SymbolType::FileName.index();
        let has_def = slice
            .iter()
            .any(|s| s.is_definition() && s.kind() != fn_kind);
        let text_bytes = text.as_bytes();
        has_def
            && slice.iter().any(|s| {
                s.kind() != fn_kind
                    && line_has_symbol_at_col(
                        text_bytes,
                        self.symbols.name(s.name).as_bytes(),
                        s.column() as usize,
                    )
            })
    }

    /// Check whether any non-FileName symbol in a pre-fetched slice satisfies `pred`.
    #[inline]
    pub(super) fn any_name_in_slice(
        &self,
        slice: &[crate::symbols::store::PackedSymbol],
        mut pred: impl FnMut(&str) -> bool,
    ) -> bool {
        if slice.is_empty() {
            return false;
        }
        let fn_kind = SymbolType::FileName.index();
        slice
            .iter()
            .any(|s| s.kind() != fn_kind && pred(self.symbols.name(s.name)))
    }
}

/// One line containing an ASCII case-insensitive hit.
pub(super) struct LineHit<'a> {
    /// 0-based line number
    pub(super) line_num: usize,
    /// The line without its terminator (`\n` / `\r\n`), like `str::lines`
    pub(super) line: &'a str,
    /// Match byte range within `line` (first occurrence on the line)
    pub(super) start: usize,
    pub(super) end: usize,
}

/// Byte rarity rank in source code (lower = rarer = better prefilter byte).
#[inline]
fn byte_rarity(b: u8) -> u8 {
    match b {
        b' ' => 255,
        b'e' => 240,
        b't' => 230,
        b'a' => 220,
        b'o' => 215,
        b'i' => 210,
        b'n' => 205,
        b's' => 200,
        b'r' => 195,
        b'h' => 185,
        b'l' => 180,
        b'd' => 170,
        b'c' => 165,
        b'u' => 155,
        b'm' => 150,
        b'f' => 145,
        b'p' => 140,
        b'g' => 135,
        b'w' => 130,
        b'y' => 125,
        b'b' => 120,
        b'v' => 115,
        b'k' => 105,
        b'x' => 95,
        b'j' => 90,
        b'q' => 85,
        b'z' => 80,
        b'_' | b'.' | b',' | b'(' | b')' => 160,
        b'\n' | b'\r' | b'\t' => 250,
        _ => 60,
    }
}

/// Choose the two rarest distinct byte indices `(pos1, pos2)` (`pos1 < pos2`)
/// in a lowercase ASCII needle of length >= 2.
#[inline]
pub(crate) fn select_rare_pair(needle: &[u8]) -> (usize, usize) {
    debug_assert!(needle.len() >= 2);
    let mut best1 = (0usize, byte_rarity(needle[0]));
    let mut best2 = (1usize, byte_rarity(needle[1]));
    if best2.1 < best1.1 {
        std::mem::swap(&mut best1, &mut best2);
    }
    for (idx, &b) in needle.iter().enumerate().skip(2) {
        let r = byte_rarity(b);
        if r < best1.1 {
            best2 = best1;
            best1 = (idx, r);
        } else if r < best2.1 {
            best2 = (idx, r);
        }
    }
    if best1.0 < best2.0 {
        (best1.0, best2.0)
    } else {
        (best2.0, best1.0)
    }
}

#[inline]
fn eq_ascii_ci_at(bytes: &[u8], pos: usize, needle: &[u8]) -> bool {
    let window = &bytes[pos..pos + needle.len()];
    window.eq_ignore_ascii_case(needle)
}

/// Find the next occurrence of lowercase ASCII `needle` in `bytes[start..]`
/// using a 2-byte SIMD case-insensitive packed-pair prefilter (AVX2 / SSE2 on
/// x86_64, `memchr2` fallback elsewhere or for 1-byte needles).
#[inline]
pub(crate) fn find_ascii_ci_from(
    bytes: &[u8],
    start: usize,
    needle: &[u8],
    pair: Option<(usize, usize)>,
) -> Option<usize> {
    let nlen = needle.len();
    if nlen == 0 || start + nlen > bytes.len() {
        return None;
    }
    if nlen == 1 {
        let b = needle[0];
        let bu = b.to_ascii_uppercase();
        return memchr::memchr2(b, bu, &bytes[start..]).map(|off| start + off);
    }
    let (pos1, pos2) = pair.unwrap_or_else(|| select_rare_pair(needle));
    let b1 = needle[pos1];
    let b2 = needle[pos2];
    let m1 = if b1.is_ascii_lowercase() { 0x20u8 } else { 0u8 };
    let m2 = if b2.is_ascii_lowercase() { 0x20u8 } else { 0u8 };

    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 support just checked; `find_ascii_ci_avx2` enforces all
            // slice bounds before every unaligned vector load.
            return unsafe { find_ascii_ci_avx2(bytes, start, needle, pos1, b1, m1, pos2, b2, m2) };
        }
        // SAFETY: SSE2 is guaranteed on x86_64; bounds checked before every load.
        unsafe { find_ascii_ci_sse2(bytes, start, needle, pos1, b1, m1, pos2, b2, m2) }
    }

    #[cfg(not(target_arch = "x86_64"))]
    find_ascii_ci_scalar(bytes, start, needle, pos1, b1, m1, pos2, b2, m2)
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn find_ascii_ci_scalar(
    bytes: &[u8],
    start: usize,
    needle: &[u8],
    pos1: usize,
    b1: u8,
    _m1: u8,
    pos2: usize,
    b2: u8,
    m2: u8,
) -> Option<usize> {
    let nlen = needle.len();
    let max_start = bytes.len() - nlen;
    if start > max_start {
        return None;
    }
    let b1_up = b1.to_ascii_uppercase();
    let search_slice = &bytes[start + pos1..=max_start + pos1];
    let mut off = 0usize;
    while let Some(rel) = memchr::memchr2(b1, b1_up, &search_slice[off..]) {
        let cand = start + off + rel;
        if (bytes[cand + pos2] | m2) == b2 && eq_ascii_ci_at(bytes, cand, needle) {
            return Some(cand);
        }
        off += rel + 1;
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn find_ascii_ci_avx2(
    bytes: &[u8],
    start: usize,
    needle: &[u8],
    pos1: usize,
    b1: u8,
    m1: u8,
    pos2: usize,
    b2: u8,
    m2: u8,
) -> Option<usize> {
    use std::arch::x86_64::*;

    let nlen = needle.len();
    let max_start = bytes.len() - nlen;
    let mut i = start;

    let vb1 = _mm256_set1_epi8(b1 as i8);
    let vm1 = _mm256_set1_epi8(m1 as i8);
    let vb2 = _mm256_set1_epi8(b2 as i8);
    let vm2 = _mm256_set1_epi8(m2 as i8);
    let ptr = bytes.as_ptr();

    // 4x-unrolled 128 start positions per iteration while `i + 127 <= max_start`.
    // Single `movemask` + branch per 128 bytes eliminates per-32B branch and
    // newline-counting overhead on non-matching stretches.
    while i + 127 <= max_start {
        let p1 = ptr.add(i + pos1);
        let p2 = ptr.add(i + pos2);
        let e0 = _mm256_and_si256(
            _mm256_cmpeq_epi8(
                _mm256_or_si256(_mm256_loadu_si256(p1 as *const __m256i), vm1),
                vb1,
            ),
            _mm256_cmpeq_epi8(
                _mm256_or_si256(_mm256_loadu_si256(p2 as *const __m256i), vm2),
                vb2,
            ),
        );
        let e1 = _mm256_and_si256(
            _mm256_cmpeq_epi8(
                _mm256_or_si256(_mm256_loadu_si256(p1.add(32) as *const __m256i), vm1),
                vb1,
            ),
            _mm256_cmpeq_epi8(
                _mm256_or_si256(_mm256_loadu_si256(p2.add(32) as *const __m256i), vm2),
                vb2,
            ),
        );
        let e2 = _mm256_and_si256(
            _mm256_cmpeq_epi8(
                _mm256_or_si256(_mm256_loadu_si256(p1.add(64) as *const __m256i), vm1),
                vb1,
            ),
            _mm256_cmpeq_epi8(
                _mm256_or_si256(_mm256_loadu_si256(p2.add(64) as *const __m256i), vm2),
                vb2,
            ),
        );
        let e3 = _mm256_and_si256(
            _mm256_cmpeq_epi8(
                _mm256_or_si256(_mm256_loadu_si256(p1.add(96) as *const __m256i), vm1),
                vb1,
            ),
            _mm256_cmpeq_epi8(
                _mm256_or_si256(_mm256_loadu_si256(p2.add(96) as *const __m256i), vm2),
                vb2,
            ),
        );
        let any = _mm256_or_si256(_mm256_or_si256(e0, e1), _mm256_or_si256(e2, e3));
        if _mm256_movemask_epi8(any) != 0 {
            for (chunk_idx, ev) in [e0, e1, e2, e3].into_iter().enumerate() {
                let mut mask = _mm256_movemask_epi8(ev) as u32;
                let base = i + chunk_idx * 32;
                while mask != 0 {
                    let tz = mask.trailing_zeros() as usize;
                    let cand = base + tz;
                    if eq_ascii_ci_at(bytes, cand, needle) {
                        return Some(cand);
                    }
                    mask &= mask - 1;
                }
            }
        }
        i += 128;
    }

    // 32 start positions per iteration for remaining chunks.
    while i + 31 <= max_start {
        let v1 = _mm256_loadu_si256(ptr.add(i + pos1) as *const __m256i);
        let v2 = _mm256_loadu_si256(ptr.add(i + pos2) as *const __m256i);
        let eq1 = _mm256_cmpeq_epi8(_mm256_or_si256(v1, vm1), vb1);
        let eq2 = _mm256_cmpeq_epi8(_mm256_or_si256(v2, vm2), vb2);
        let mut mask = _mm256_movemask_epi8(_mm256_and_si256(eq1, eq2)) as u32;
        while mask != 0 {
            let tz = mask.trailing_zeros() as usize;
            let cand = i + tz;
            if eq_ascii_ci_at(bytes, cand, needle) {
                return Some(cand);
            }
            mask &= mask - 1;
        }
        i += 32;
    }

    find_ascii_ci_sse2(bytes, i, needle, pos1, b1, m1, pos2, b2, m2)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
#[allow(clippy::too_many_arguments)]
unsafe fn find_ascii_ci_sse2(
    bytes: &[u8],
    start: usize,
    needle: &[u8],
    pos1: usize,
    b1: u8,
    m1: u8,
    pos2: usize,
    b2: u8,
    m2: u8,
) -> Option<usize> {
    use std::arch::x86_64::*;

    let nlen = needle.len();
    let max_start = bytes.len() - nlen;
    let mut i = start;

    let vb1 = _mm_set1_epi8(b1 as i8);
    let vm1 = _mm_set1_epi8(m1 as i8);
    let vb2 = _mm_set1_epi8(b2 as i8);
    let vm2 = _mm_set1_epi8(m2 as i8);
    let ptr = bytes.as_ptr();

    while i + 15 <= max_start {
        let v1 = _mm_loadu_si128(ptr.add(i + pos1) as *const __m128i);
        let v2 = _mm_loadu_si128(ptr.add(i + pos2) as *const __m128i);
        let eq1 = _mm_cmpeq_epi8(_mm_or_si128(v1, vm1), vb1);
        let eq2 = _mm_cmpeq_epi8(_mm_or_si128(v2, vm2), vb2);
        let mut mask = _mm_movemask_epi8(_mm_and_si128(eq1, eq2)) as u32;
        while mask != 0 {
            let tz = mask.trailing_zeros() as usize;
            let cand = i + tz;
            if eq_ascii_ci_at(bytes, cand, needle) {
                return Some(cand);
            }
            mask &= mask - 1;
        }
        i += 16;
    }

    find_ascii_ci_scalar(bytes, i, needle, pos1, b1, m1, pos2, b2, m2)
}

/// Stream the lines of `content` containing `needle_lower` (ASCII, lowercase),
/// case-insensitively, scanning the whole buffer with a 2-byte SIMD
/// case-insensitive prefilter and resolving line boundaries only at hits.
/// Stops early if `on_hit` returns `false`.
#[inline]
pub(super) fn for_each_ascii_ci_line_hit<'a>(
    content: &'a str,
    needle_lower: &str,
    mut on_hit: impl FnMut(LineHit<'a>) -> bool,
) {
    let needle = needle_lower.as_bytes();
    let bytes = content.as_bytes();
    if needle.is_empty() || bytes.len() < needle.len() {
        return;
    }
    let pair = (needle.len() >= 2).then(|| select_rare_pair(needle));
    let mut line_num = 0usize;
    let mut counted_upto = 0usize; // newlines before this offset are counted in line_num
    let mut from = 0usize;

    while let Some(pos) = find_ascii_ci_from(bytes, from, needle, pair) {
        // `from` is always 0 or right after a `\n`, so searching backwards only
        // within `[from..pos]` finds this line's start without crossing earlier lines.
        let line_start = memchr::memrchr(b'\n', &bytes[from..pos]).map_or(from, |i| from + i + 1);
        let nl_pos = memchr::memchr(b'\n', &bytes[pos..]).map_or(bytes.len(), |i| pos + i);
        let next_from = nl_pos.saturating_add(1);
        let line_end = if nl_pos > line_start && bytes[nl_pos - 1] == b'\r' {
            nl_pos - 1
        } else {
            nl_pos
        };
        if line_start > counted_upto {
            line_num += count_newlines_fast(&bytes[counted_upto..line_start]);
        }
        // Both bounds sit on newline bytes (or the buffer edges), which are
        // always char boundaries in valid UTF-8.
        let line = &content[line_start..line_end];
        // A needle containing `\n` matches across lines; the hit is reported
        // on the line where it starts, with the range clamped to that line.
        let end = (pos - line_start + needle.len()).min(line.len());
        if !on_hit(LineHit {
            line_num,
            line,
            start: pos - line_start,
            end,
        }) {
            return;
        }
        from = next_from;
        if nl_pos < bytes.len() {
            counted_upto = next_from;
            line_num += 1;
        } else {
            break;
        }
    }
}

/// Fast 4x-unrolled AVX2 newline counter using `vpcmpeqb` + `vpsubb` + `vpsadbw`.
#[inline]
pub(crate) fn count_newlines_fast(bytes: &[u8]) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 checked above; all loads stay within `bytes`.
            return unsafe { count_newlines_avx2(bytes) };
        }
    }
    if bytes.len() < 32 {
        return bytes.iter().filter(|&&b| b == b'\n').count();
    }
    memchr::memchr_iter(b'\n', bytes).count()
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn count_newlines_avx2(bytes: &[u8]) -> usize {
    use std::arch::x86_64::*;
    let nl = _mm256_set1_epi8(b'\n' as i8);
    let zero = _mm256_setzero_si256();
    let ptr = bytes.as_ptr();
    let len = bytes.len();
    let mut i = 0usize;
    let mut total = 0usize;

    // Accumulate up to 63 * 4 = 252 <= 255 newline matches per u8 lane before
    // reducing with a single `_mm256_sad_epu8` (12 instructions per 128 bytes).
    while i + 128 <= len {
        let mut acc = zero;
        let block_end = (i + 63 * 128).min(len - 127);
        while i < block_end {
            let c0 = _mm256_cmpeq_epi8(_mm256_loadu_si256(ptr.add(i) as *const __m256i), nl);
            let c1 = _mm256_cmpeq_epi8(_mm256_loadu_si256(ptr.add(i + 32) as *const __m256i), nl);
            let c2 = _mm256_cmpeq_epi8(_mm256_loadu_si256(ptr.add(i + 64) as *const __m256i), nl);
            let c3 = _mm256_cmpeq_epi8(_mm256_loadu_si256(ptr.add(i + 96) as *const __m256i), nl);
            acc = _mm256_sub_epi8(acc, c0);
            acc = _mm256_sub_epi8(acc, c1);
            acc = _mm256_sub_epi8(acc, c2);
            acc = _mm256_sub_epi8(acc, c3);
            i += 128;
        }
        let sad = _mm256_sad_epu8(acc, zero);
        total += (_mm256_extract_epi64::<0>(sad)
            + _mm256_extract_epi64::<1>(sad)
            + _mm256_extract_epi64::<2>(sad)
            + _mm256_extract_epi64::<3>(sad)) as usize;
    }
    while i + 32 <= len {
        let m = _mm256_movemask_epi8(_mm256_cmpeq_epi8(
            _mm256_loadu_si256(ptr.add(i) as *const __m256i),
            nl,
        )) as u32;
        total += m.count_ones() as usize;
        i += 32;
    }
    for &b in &bytes[i..] {
        total += usize::from(b == b'\n');
    }
    total
}

/// Whether `bytes` contains UTF-8 `ſ` (U+017F) or `K` (U+212A), the only
/// non-ASCII code points that simple-case-fold to ASCII (`'s'` and `'k'`).
#[inline]
pub(super) fn contains_long_s_or_kelvin(bytes: &[u8]) -> bool {
    memmem::find(bytes, "\u{017F}".as_bytes()).is_some()
        || memmem::find(bytes, "\u{212A}".as_bytes()).is_some()
}

/// Fast 8-byte SWAR check that every byte in `bytes` is in `1..=127`.
#[inline(always)]
fn is_ascii_no_nul_swar(bytes: &[u8]) -> bool {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let mut i = 0usize;
    let len = bytes.len();
    let ptr = bytes.as_ptr();
    while i + 8 <= len {
        // SAFETY: `i + 8 <= len`.
        let w = unsafe { (ptr.add(i) as *const u64).read_unaligned() };
        if ((w | w.wrapping_sub(LO)) & HI) != 0 {
            return false;
        }
        i += 8;
    }
    while i < len {
        // SAFETY: `i < len`.
        if unsafe { *ptr.add(i) }.wrapping_sub(1) >= 0x7F {
            return false;
        }
        i += 1;
    }
    true
}

/// Single-pass check that every byte in `bytes` is in `1..=127` (pure ASCII
/// and NUL-free, so valid UTF-8 and not UTF-16).
#[inline]
pub(super) fn is_ascii_no_nul_fast(bytes: &[u8]) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 checked above; all loads stay within `bytes`.
            return unsafe { is_ascii_no_nul_avx2(bytes) };
        }
    }
    is_ascii_no_nul_swar(bytes)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn is_ascii_no_nul_avx2(bytes: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let zero = _mm256_setzero_si256();
    let ptr = bytes.as_ptr();
    let len = bytes.len();
    let mut i = 0usize;
    while i + 128 <= len {
        let a = _mm256_loadu_si256(ptr.add(i) as *const __m256i);
        let b = _mm256_loadu_si256(ptr.add(i + 32) as *const __m256i);
        let c = _mm256_loadu_si256(ptr.add(i + 64) as *const __m256i);
        let d = _mm256_loadu_si256(ptr.add(i + 96) as *const __m256i);
        let hi = _mm256_or_si256(_mm256_or_si256(a, b), _mm256_or_si256(c, d));
        let lo = _mm256_min_epu8(_mm256_min_epu8(a, b), _mm256_min_epu8(c, d));
        let bad = _mm256_or_si256(hi, _mm256_cmpeq_epi8(lo, zero));
        if _mm256_movemask_epi8(bad) != 0 {
            return false;
        }
        i += 128;
    }
    while i + 32 <= len {
        let v = _mm256_loadu_si256(ptr.add(i) as *const __m256i);
        let bad = _mm256_or_si256(v, _mm256_cmpeq_epi8(v, zero));
        if _mm256_movemask_epi8(bad) != 0 {
            return false;
        }
        i += 32;
    }
    if i < len {
        if len >= 32 {
            let v = _mm256_loadu_si256(ptr.add(len - 32) as *const __m256i);
            let bad = _mm256_or_si256(v, _mm256_cmpeq_epi8(v, zero));
            return _mm256_movemask_epi8(bad) == 0;
        }
        return is_ascii_no_nul_swar(&bytes[i..]);
    }
    true
}

/// Validate a single raw line slice as UTF-8 (rejecting NUL bytes so UTF-16
/// falls back to transcoding). Returns `(line_str, is_ascii)`.
#[inline]
pub(super) fn validate_line_utf8(raw: &[u8]) -> Option<(&str, bool)> {
    if is_ascii_no_nul_fast(raw) {
        // SAFETY: `is_ascii_no_nul_fast` verified every byte is in `1..=127`.
        return Some((unsafe { std::str::from_utf8_unchecked(raw) }, true));
    }
    if memchr::memchr(0, raw).is_some() {
        return None;
    }
    std::str::from_utf8(raw).ok().map(|s| (s, false))
}

/// Inline AVX2 backward newline search inside `raw[from..pos]`, returning
/// the byte offset immediately after the last `b'\n'` or `from` if none.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn find_nl_back_avx2(raw: &[u8], from: usize, pos: usize) -> usize {
    use std::arch::x86_64::*;
    let dist = pos - from;
    if dist == 0 {
        return from;
    }
    let ptr = raw.as_ptr();
    if pos >= 32 {
        let nl = _mm256_set1_epi8(b'\n' as i8);
        let mut m0 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(
            _mm256_loadu_si256(ptr.add(pos - 32) as *const __m256i),
            nl,
        )) as u32;
        if dist < 32 {
            m0 &= u32::MAX << (32 - dist);
            return if m0 != 0 {
                pos - m0.leading_zeros() as usize
            } else {
                from
            };
        }
        if m0 != 0 {
            return pos - m0.leading_zeros() as usize;
        }
        if dist >= 64 {
            let m1 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(
                _mm256_loadu_si256(ptr.add(pos - 64) as *const __m256i),
                nl,
            )) as u32;
            if m1 != 0 {
                return (pos - 32) - m1.leading_zeros() as usize;
            }
            return memchr::memrchr(b'\n', &raw[from..pos - 64]).map_or(from, |k| from + k + 1);
        }
        let mut p = pos - 32;
        while p > from {
            p -= 1;
            if *ptr.add(p) == b'\n' {
                return p + 1;
            }
        }
        return from;
    }
    let mut p = pos;
    while p > from {
        p -= 1;
        if *ptr.add(p) == b'\n' {
            return p + 1;
        }
    }
    from
}

/// Inline AVX2 forward newline search inside `raw[pos..]`, returning the byte
/// offset of the first `b'\n'` or `raw.len()` if none.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn find_nl_fwd_avx2(raw: &[u8], pos: usize) -> usize {
    use std::arch::x86_64::*;
    let ptr = raw.as_ptr();
    let len = raw.len();
    let rem = len - pos;
    if rem >= 32 {
        let nl = _mm256_set1_epi8(b'\n' as i8);
        let m0 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(
            _mm256_loadu_si256(ptr.add(pos) as *const __m256i),
            nl,
        )) as u32;
        if m0 != 0 {
            return pos + m0.trailing_zeros() as usize;
        }
        if rem >= 64 {
            let m1 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(
                _mm256_loadu_si256(ptr.add(pos + 32) as *const __m256i),
                nl,
            )) as u32;
            if m1 != 0 {
                return pos + 32 + m1.trailing_zeros() as usize;
            }
            return memchr::memchr(b'\n', &raw[pos + 64..]).map_or(len, |k| pos + 64 + k);
        }
        let mut p = pos + 32;
        while p < len {
            if *ptr.add(p) == b'\n' {
                return p;
            }
            p += 1;
        }
        return len;
    }
    let mut p = pos;
    while p < len {
        if *ptr.add(p) == b'\n' {
            return p;
        }
        p += 1;
    }
    len
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn for_each_ascii_ci_line_hit_bytes_avx2<'a>(
    raw: &'a [u8],
    needle: &[u8],
    pos1: usize,
    pos2: usize,
    whole_file_ascii_no_nul: bool,
    on_hit: &mut impl FnMut(LineHit<'a>) -> bool,
) -> Option<()> {
    let f1 = needle[pos1].is_ascii_lowercase();
    let f2 = needle[pos2].is_ascii_lowercase();
    match (f1, f2) {
        (true, true) => for_each_ascii_ci_line_hit_bytes_avx2_inner::<true, true>(
            raw,
            needle,
            pos1,
            pos2,
            whole_file_ascii_no_nul,
            on_hit,
        ),
        (true, false) => for_each_ascii_ci_line_hit_bytes_avx2_inner::<true, false>(
            raw,
            needle,
            pos1,
            pos2,
            whole_file_ascii_no_nul,
            on_hit,
        ),
        (false, true) => for_each_ascii_ci_line_hit_bytes_avx2_inner::<false, true>(
            raw,
            needle,
            pos1,
            pos2,
            whole_file_ascii_no_nul,
            on_hit,
        ),
        (false, false) => for_each_ascii_ci_line_hit_bytes_avx2_inner::<false, false>(
            raw,
            needle,
            pos1,
            pos2,
            whole_file_ascii_no_nul,
            on_hit,
        ),
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn for_each_ascii_ci_line_hit_bytes_avx2_inner<'a, const FOLD1: bool, const FOLD2: bool>(
    raw: &'a [u8],
    needle: &[u8],
    pos1: usize,
    pos2: usize,
    whole_file_ascii_no_nul: bool,
    on_hit: &mut impl FnMut(LineHit<'a>) -> bool,
) -> Option<()> {
    use std::arch::x86_64::*;

    let nlen = needle.len();
    let max_start = raw.len() - nlen;
    let b1 = needle[pos1];
    let b2 = needle[pos2];
    let m1 = if FOLD1 { 0x20u8 } else { 0u8 };
    let m2 = if FOLD2 { 0x20u8 } else { 0u8 };
    let vb1 = _mm256_set1_epi8(b1 as i8);
    let vm1 = _mm256_set1_epi8(0x20i8);
    let vb2 = _mm256_set1_epi8(b2 as i8);
    let ptr = raw.as_ptr();
    let raw_len = raw.len();
    let needle_has_nl = memchr::memchr(b'\n', needle).is_some();

    // Precompute packed little-endian u64 SWAR verifier for 3..=8 byte needles:
    // verifies the entire needle in 3 instructions (`mov`/`or`/`and`/`cmp`)
    // instead of a per-byte `eq_ignore_ascii_case` loop.
    // For `nlen == 2`, the 2-byte AVX2 prefilter already matched both bytes
    // exactly (since `(x | 0x20) == b` for lowercase ASCII `b` matches only
    // `b` and `b - 32`).
    let mut swar_expected = 0u64;
    let mut swar_fold_mask = 0u64;
    let swar_len_mask = if nlen >= 8 {
        u64::MAX
    } else {
        (1u64 << (nlen * 8)) - 1
    };
    if (3..=8).contains(&nlen) {
        for (k, &nb) in needle.iter().enumerate() {
            swar_expected |= (nb as u64) << (k * 8);
            if nb.is_ascii_lowercase() {
                swar_fold_mask |= 0x20u64 << (k * 8);
            }
        }
    }

    macro_rules! verify_cand {
        ($cand:expr) => {{
            let c = $cand;
            if nlen == 2 {
                true
            } else if nlen <= 8 && c + 8 <= raw_len {
                let w = (ptr.add(c) as *const u64).read_unaligned();
                ((w | swar_fold_mask) & swar_len_mask) == swar_expected
            } else {
                eq_ascii_ci_at(raw, c, needle)
            }
        }};
    }

    let mut line_num = 0usize;
    let mut counted_upto = 0usize;
    let mut from = 0usize;

    'outer: while from <= max_start {
        let mut i = from;
        let mut found: Option<usize> = None;

        while i + 127 <= max_start {
            let p1 = ptr.add(i + pos1);
            let p2 = ptr.add(i + pos2);
            macro_rules! pair_eq {
                ($off:expr) => {{
                    let l1 = _mm256_loadu_si256(p1.add($off) as *const __m256i);
                    let c1 = if FOLD1 {
                        _mm256_cmpeq_epi8(_mm256_or_si256(l1, vm1), vb1)
                    } else {
                        _mm256_cmpeq_epi8(l1, vb1)
                    };
                    let l2 = _mm256_loadu_si256(p2.add($off) as *const __m256i);
                    let c2 = if FOLD2 {
                        _mm256_cmpeq_epi8(_mm256_or_si256(l2, vm1), vb2)
                    } else {
                        _mm256_cmpeq_epi8(l2, vb2)
                    };
                    _mm256_and_si256(c1, c2)
                }};
            }
            let e0 = pair_eq!(0);
            let e1 = pair_eq!(32);
            let e2 = pair_eq!(64);
            let e3 = pair_eq!(96);
            let any = _mm256_or_si256(_mm256_or_si256(e0, e1), _mm256_or_si256(e2, e3));
            if _mm256_movemask_epi8(any) != 0 {
                for (chunk_idx, ev) in [e0, e1, e2, e3].into_iter().enumerate() {
                    let mut mask = _mm256_movemask_epi8(ev) as u32;
                    let base = i + chunk_idx * 32;
                    while mask != 0 {
                        let tz = mask.trailing_zeros() as usize;
                        let cand = base + tz;
                        if verify_cand!(cand) {
                            found = Some(cand);
                            break;
                        }
                        mask &= mask - 1;
                    }
                    if found.is_some() {
                        break;
                    }
                }
                if found.is_some() {
                    break;
                }
            }
            i += 128;
        }

        if found.is_none() {
            while i + 31 <= max_start {
                let l1 = _mm256_loadu_si256(ptr.add(i + pos1) as *const __m256i);
                let l2 = _mm256_loadu_si256(ptr.add(i + pos2) as *const __m256i);
                let eq1 = if FOLD1 {
                    _mm256_cmpeq_epi8(_mm256_or_si256(l1, vm1), vb1)
                } else {
                    _mm256_cmpeq_epi8(l1, vb1)
                };
                let eq2 = if FOLD2 {
                    _mm256_cmpeq_epi8(_mm256_or_si256(l2, vm1), vb2)
                } else {
                    _mm256_cmpeq_epi8(l2, vb2)
                };
                let mut mask = _mm256_movemask_epi8(_mm256_and_si256(eq1, eq2)) as u32;
                while mask != 0 {
                    let tz = mask.trailing_zeros() as usize;
                    let cand = i + tz;
                    if verify_cand!(cand) {
                        found = Some(cand);
                        break;
                    }
                    mask &= mask - 1;
                }
                if found.is_some() {
                    break;
                }
                i += 32;
            }
        }

        let pos = match found {
            Some(p) => p,
            None => match find_ascii_ci_sse2(raw, i, needle, pos1, b1, m1, pos2, b2, m2) {
                Some(p) => p,
                None => break 'outer,
            },
        };

        let line_start = find_nl_back_avx2(raw, from, pos);
        let nl_pos = find_nl_fwd_avx2(raw, if needle_has_nl { pos } else { pos + nlen });
        let line_end = if nl_pos > line_start && raw[nl_pos - 1] == b'\r' {
            nl_pos - 1
        } else {
            nl_pos
        };
        if line_start > counted_upto {
            let gap = &raw[counted_upto..line_start];
            line_num += if gap.len() >= 32 {
                count_newlines_avx2(gap)
            } else {
                gap.iter().filter(|&&b| b == b'\n').count()
            };
        }
        let line_raw = &raw[line_start..line_end];
        let line = if whole_file_ascii_no_nul {
            // SAFETY: `is_ascii_no_nul_fast(raw)` verified every byte in `raw` is in `1..=127`.
            std::str::from_utf8_unchecked(line_raw)
        } else if (line_raw.len() < 32 && is_ascii_no_nul_swar(line_raw))
            || (line_raw.len() >= 32 && is_ascii_no_nul_avx2(line_raw))
        {
            std::str::from_utf8_unchecked(line_raw)
        } else if memchr::memchr(0, line_raw).is_some() {
            return None;
        } else {
            std::str::from_utf8(line_raw).ok()?
        };
        let end = (pos - line_start + nlen).min(line.len());
        if !on_hit(LineHit {
            line_num,
            line,
            start: pos - line_start,
            end,
        }) {
            return Some(());
        }
        if nl_pos < raw.len() {
            from = nl_pos + 1;
            counted_upto = from;
            line_num += 1;
        } else {
            break;
        }
    }
    Some(())
}

/// Fused 4x-unrolled 128 B/iter AVX2 scanner for a `SuffixChain` whose anchor
/// is 1 byte (`chain.anchor_byte`) and whose adjacent preceding byte must fall
/// in the pure-ASCII range `lo..=lo+span` (`span <= 126`).
///
/// Rejects non-matching `(prev, anchor)` pairs directly in SIMD registers
/// without per-hit `memchr` calls or 256-byte table lookups, and skips to the
/// next line immediately on a hit. Returns `None` if a matched line is not
/// valid UTF-8 or a Unicode step encounters a non-ASCII byte.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
pub(super) unsafe fn for_each_suffix_chain_range_avx2<'a>(
    raw: &'a [u8],
    chain: &crate::search::regex_search::AsciiChain,
    lo: u8,
    span: u8,
    mut on_hit: impl FnMut(LineHit<'a>) -> bool,
) -> Option<()> {
    use crate::search::regex_search::{ChainMatch, ChainStep};
    use std::arch::x86_64::*;

    let raw_len = raw.len();
    let min_other = chain.min_other_len;
    if raw_len <= min_other {
        return Some(());
    }
    let anchor = chain.anchor_byte;
    let v_anchor = _mm256_set1_epi8(anchor as i8);
    // Unsigned range `b.wrapping_sub(lo) <= span` (for `span <= 126`) mapped to
    // signed `cmpgt`: `(b - (lo + 128)) < (span + 1 - 128)`.
    let v_bias = _mm256_set1_epi8(lo.wrapping_add(0x80) as i8);
    let v_thresh = _mm256_set1_epi8(span.wrapping_add(1).wrapping_sub(0x80) as i8);
    let ptr = raw.as_ptr();

    // Specialized fast path for `[lo..=hi]+ sep [lo..=hi]+ sep [lo..=hi]+ anchor`
    // (e.g. `[a-z]+_[a-z]+_[a-z]+\(`): every byte in `p - min_other .. p` must
    // lie in `lo..=lo+span` or equal `sep`, so filtering `raw[p - min_other]`
    // inside AVX2 eliminates short identifier calls (`get(`, `len(`, `foo(`)
    // before leaving SIMD, and the backward check avoids `ChainStep` enum dispatch.
    if let [ChainStep::ClassPlusRange {
        lo: lo0,
        span: sp0,
        min: min0,
    }, ChainStep::Byte(sep0), ChainStep::ClassPlusRange {
        lo: lo1,
        span: sp1,
        min: min1,
    }, ChainStep::Byte(sep1), ChainStep::ClassPlusRange {
        lo: lo2,
        span: sp2,
        min: min2,
    }] = chain.steps.as_slice()
    {
        if *lo0 == lo
            && *sp0 == span
            && *lo1 == lo
            && *sp1 == span
            && *lo2 == lo
            && *sp2 == span
            && sep0 == sep1
            && sep0.wrapping_sub(lo) > span
            && *min0 >= 1
            && *min1 >= 1
            && *min2 >= 1
        {
            let sep = *sep0;
            let min0 = *min0;
            let min1 = *min1;
            let min2 = *min2;
            let v_sep = _mm256_set1_epi8(sep as i8);

            let mut line_num = 0usize;
            let mut counted_upto = 0usize;
            let mut from = 0usize;

            macro_rules! match_3seg_scalar {
                ($p:expr) => {{
                    let p = $p;
                    let mut q = p - 1;
                    while q > from && (*ptr.add(q - 1)).wrapping_sub(lo) <= span {
                        q -= 1;
                    }
                    if (min0 <= 1 || p - q >= min0) && q > from && *ptr.add(q - 1) == sep {
                        q -= 1;
                        let end1 = q;
                        while q > from && (*ptr.add(q - 1)).wrapping_sub(lo) <= span {
                            q -= 1;
                        }
                        if end1 - q >= min1 && q > from && *ptr.add(q - 1) == sep {
                            q -= 1;
                            let end2 = q;
                            while q > from && (*ptr.add(q - 1)).wrapping_sub(lo) <= span {
                                q -= 1;
                            }
                            if end2 - q >= min2 {
                                Some((q, p + 1))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }};
            }

            // Branchless 32-byte AVX2 bitmask verifier: handles >99% of
            // candidates (identifiers < 32 bytes long) with a single vector
            // load and zero loops, rejecting 1- and 2-segment names in ~10 ops.
            macro_rules! match_3seg {
                ($p:expr) => {{
                    let p = $p;
                    if p >= 32 {
                        let v = _mm256_loadu_si256(ptr.add(p - 32) as *const __m256i);
                        let m_lo = _mm256_movemask_epi8(_mm256_cmpgt_epi8(
                            v_thresh,
                            _mm256_sub_epi8(v, v_bias),
                        )) as u32;
                        let mut m_sep = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, v_sep)) as u32;
                        let mut m_valid = m_lo | m_sep;
                        let avail = (p - from).min(32);
                        if avail < 32 {
                            let avail_mask = u32::MAX << (32 - avail);
                            m_valid &= avail_mask;
                            m_sep &= avail_mask;
                        }
                        let run_len = (!m_valid).leading_zeros();
                        if (run_len as usize) < min_other {
                            None
                        } else if run_len == 32 {
                            match_3seg_scalar!(p)
                        } else {
                            let run_mask = u32::MAX << (32 - run_len);
                            let seps = m_sep & run_mask;
                            if seps == 0 {
                                None
                            } else {
                                let lz0 = seps.leading_zeros();
                                let seps1 = seps ^ (0x8000_0000u32 >> lz0);
                                if seps1 == 0 || (lz0 as usize) < min0 {
                                    None
                                } else {
                                    let lz1 = seps1.leading_zeros();
                                    let seg1_len = (lz1 - lz0 - 1) as usize;
                                    if seg1_len < min1 {
                                        None
                                    } else {
                                        let seps2 = seps1 ^ (0x8000_0000u32 >> lz1);
                                        let (seg2_len, start_back) = if seps2 == 0 {
                                            ((run_len - lz1 - 1) as usize, run_len as usize)
                                        } else {
                                            let lz2 = seps2.leading_zeros();
                                            ((lz2 - lz1 - 1) as usize, lz2 as usize)
                                        };
                                        if seg2_len >= min2 {
                                            Some((p - start_back, p + 1))
                                        } else {
                                            None
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        match_3seg_scalar!(p)
                    }
                }};
            }

            // Cheap 3-position scalar filter on an anchor hit (`raw[p] == anchor`):
            // `raw[p - 1]` must be in `lo..=lo+span`, and every byte in
            // `p - min_other .. p` must be in `lo..=lo+span` or `sep`. Eliminates
            // non-identifier parens and short calls (`get(`, `len(`, `foo(`)
            // before loading 32B in `match_3seg!`.
            macro_rules! check_3seg_cand {
                ($p:expr) => {{
                    let p = $p;
                    if (*ptr.add(p - 1)).wrapping_sub(lo) <= span {
                        let bm = *ptr.add(p - min_other);
                        if bm == sep || bm.wrapping_sub(lo) <= span {
                            let b3 = *ptr.add(p - 3);
                            if b3 == sep || b3.wrapping_sub(lo) <= span {
                                match_3seg!(p)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }};
            }

            'outer3: while from + min_other < raw_len {
                let mut i = from + min_other;
                let mut found: Option<(usize, usize)> = None;

                while i + 128 <= raw_len {
                    let pc = ptr.add(i);
                    let e0 = _mm256_cmpeq_epi8(_mm256_loadu_si256(pc as *const __m256i), v_anchor);
                    let e1 = _mm256_cmpeq_epi8(
                        _mm256_loadu_si256(pc.add(32) as *const __m256i),
                        v_anchor,
                    );
                    let e2 = _mm256_cmpeq_epi8(
                        _mm256_loadu_si256(pc.add(64) as *const __m256i),
                        v_anchor,
                    );
                    let e3 = _mm256_cmpeq_epi8(
                        _mm256_loadu_si256(pc.add(96) as *const __m256i),
                        v_anchor,
                    );
                    let mut m01 = (_mm256_movemask_epi8(e0) as u32 as u64)
                        | ((_mm256_movemask_epi8(e1) as u32 as u64) << 32);
                    let mut m23 = (_mm256_movemask_epi8(e2) as u32 as u64)
                        | ((_mm256_movemask_epi8(e3) as u32 as u64) << 32);
                    if (m01 | m23) != 0 {
                        while m01 != 0 {
                            let p = i + m01.trailing_zeros() as usize;
                            if let Some(hit) = check_3seg_cand!(p) {
                                found = Some(hit);
                                break;
                            }
                            m01 &= m01 - 1;
                        }
                        if found.is_some() {
                            break;
                        }
                        let base2 = i + 64;
                        while m23 != 0 {
                            let p = base2 + m23.trailing_zeros() as usize;
                            if let Some(hit) = check_3seg_cand!(p) {
                                found = Some(hit);
                                break;
                            }
                            m23 &= m23 - 1;
                        }
                        if found.is_some() {
                            break;
                        }
                    }
                    i += 128;
                }

                if found.is_none() {
                    while i + 32 <= raw_len {
                        let ea = _mm256_cmpeq_epi8(
                            _mm256_loadu_si256(ptr.add(i) as *const __m256i),
                            v_anchor,
                        );
                        let mut mask = _mm256_movemask_epi8(ea) as u32;
                        while mask != 0 {
                            let p = i + mask.trailing_zeros() as usize;
                            if let Some(hit) = check_3seg_cand!(p) {
                                found = Some(hit);
                                break;
                            }
                            mask &= mask - 1;
                        }
                        if found.is_some() {
                            break;
                        }
                        i += 32;
                    }
                }

                if found.is_none() {
                    while i < raw_len {
                        if *ptr.add(i) == anchor {
                            if let Some(hit) = check_3seg_cand!(i) {
                                found = Some(hit);
                                break;
                            }
                        }
                        i += 1;
                    }
                }

                let Some((m_start, m_end)) = found else {
                    break 'outer3;
                };

                let line_start = find_nl_back_avx2(raw, from, m_start);
                let nl_pos = find_nl_fwd_avx2(raw, m_end);
                let line_end = if nl_pos > line_start && raw[nl_pos - 1] == b'\r' {
                    nl_pos - 1
                } else {
                    nl_pos
                };
                if line_start > counted_upto {
                    let gap = &raw[counted_upto..line_start];
                    line_num += if gap.len() >= 32 {
                        count_newlines_avx2(gap)
                    } else {
                        gap.iter().filter(|&&b| b == b'\n').count()
                    };
                }
                let line_raw = &raw[line_start..line_end];
                let line = if (line_raw.len() < 32 && is_ascii_no_nul_swar(line_raw))
                    || (line_raw.len() >= 32 && is_ascii_no_nul_avx2(line_raw))
                {
                    std::str::from_utf8_unchecked(line_raw)
                } else if memchr::memchr(0, line_raw).is_some() {
                    return None;
                } else {
                    std::str::from_utf8(line_raw).ok()?
                };
                if !on_hit(LineHit {
                    line_num,
                    line,
                    start: m_start - line_start,
                    end: m_end - line_start,
                }) {
                    return Some(());
                }
                if nl_pos < raw_len {
                    from = nl_pos + 1;
                    counted_upto = from;
                    line_num += 1;
                } else {
                    break;
                }
            }
            return Some(());
        }
    }

    let mut line_num = 0usize;
    let mut counted_upto = 0usize;
    let mut from = 0usize;

    'outer: while from + min_other < raw_len {
        let mut i = from + min_other;
        let mut found: Option<(usize, usize)> = None;

        while i + 128 <= raw_len {
            let pc = ptr.add(i);
            let pp = ptr.add(i - 1);
            macro_rules! check32 {
                ($off:expr) => {{
                    let vc = _mm256_loadu_si256(pc.add($off) as *const __m256i);
                    let vp = _mm256_loadu_si256(pp.add($off) as *const __m256i);
                    let eq_c = _mm256_cmpeq_epi8(vc, v_anchor);
                    let in_r = _mm256_cmpgt_epi8(v_thresh, _mm256_sub_epi8(vp, v_bias));
                    _mm256_and_si256(eq_c, in_r)
                }};
            }
            let h0 = check32!(0);
            let h1 = check32!(32);
            let h2 = check32!(64);
            let h3 = check32!(96);
            let any = _mm256_or_si256(_mm256_or_si256(h0, h1), _mm256_or_si256(h2, h3));
            if _mm256_movemask_epi8(any) != 0 {
                for (chunk_idx, hv) in [h0, h1, h2, h3].into_iter().enumerate() {
                    let mut mask = _mm256_movemask_epi8(hv) as u32;
                    let base = i + chunk_idx * 32;
                    while mask != 0 {
                        let p = base + mask.trailing_zeros() as usize;
                        match chain.match_backward_head_after_adj(raw, from, p) {
                            ChainMatch::Matched(m_start) => {
                                found = Some((m_start, p + 1));
                                break;
                            }
                            ChainMatch::NoMatch => {}
                            ChainMatch::NonAscii => return None,
                        }
                        mask &= mask - 1;
                    }
                    if found.is_some() {
                        break;
                    }
                }
                if found.is_some() {
                    break;
                }
            }
            i += 128;
        }

        if found.is_none() {
            while i + 32 <= raw_len {
                let vc = _mm256_loadu_si256(ptr.add(i) as *const __m256i);
                let vp = _mm256_loadu_si256(ptr.add(i - 1) as *const __m256i);
                let eq_c = _mm256_cmpeq_epi8(vc, v_anchor);
                let in_r = _mm256_cmpgt_epi8(v_thresh, _mm256_sub_epi8(vp, v_bias));
                let mut mask = _mm256_movemask_epi8(_mm256_and_si256(eq_c, in_r)) as u32;
                while mask != 0 {
                    let p = i + mask.trailing_zeros() as usize;
                    match chain.match_backward_head_after_adj(raw, from, p) {
                        ChainMatch::Matched(m_start) => {
                            found = Some((m_start, p + 1));
                            break;
                        }
                        ChainMatch::NoMatch => {}
                        ChainMatch::NonAscii => return None,
                    }
                    mask &= mask - 1;
                }
                if found.is_some() {
                    break;
                }
                i += 32;
            }
        }

        if found.is_none() {
            while i < raw_len {
                if *ptr.add(i) == anchor && (*ptr.add(i - 1)).wrapping_sub(lo) <= span {
                    match chain.match_backward_head_after_adj(raw, from, i) {
                        ChainMatch::Matched(m_start) => {
                            found = Some((m_start, i + 1));
                            break;
                        }
                        ChainMatch::NoMatch => {}
                        ChainMatch::NonAscii => return None,
                    }
                }
                i += 1;
            }
        }

        let Some((m_start, m_end)) = found else {
            break 'outer;
        };

        let line_start = find_nl_back_avx2(raw, from, m_start);
        let nl_pos = find_nl_fwd_avx2(raw, m_end);
        let line_end = if nl_pos > line_start && raw[nl_pos - 1] == b'\r' {
            nl_pos - 1
        } else {
            nl_pos
        };
        if line_start > counted_upto {
            let gap = &raw[counted_upto..line_start];
            line_num += if gap.len() >= 32 {
                count_newlines_avx2(gap)
            } else {
                gap.iter().filter(|&&b| b == b'\n').count()
            };
        }
        let line_raw = &raw[line_start..line_end];
        let line = if (line_raw.len() < 32 && is_ascii_no_nul_swar(line_raw))
            || (line_raw.len() >= 32 && is_ascii_no_nul_avx2(line_raw))
        {
            std::str::from_utf8_unchecked(line_raw)
        } else if memchr::memchr(0, line_raw).is_some() {
            return None;
        } else {
            std::str::from_utf8(line_raw).ok()?
        };
        if !on_hit(LineHit {
            line_num,
            line,
            start: m_start - line_start,
            end: m_end - line_start,
        }) {
            return Some(());
        }
        if nl_pos < raw_len {
            from = nl_pos + 1;
            counted_upto = from;
            line_num += 1;
        } else {
            break;
        }
    }
    Some(())
}

/// Fused 4x-unrolled 128 B/iter AVX2 scanner for a `PrefixChain` with a 2-byte
/// non-overlapping anchor literal (e.g. `fn\s+\w+\(`).
///
/// Eliminates per-hit `packedpair` calls and jumps straight to the next line on
/// each match. Returns `None` if a matched line is not valid UTF-8 or a Unicode
/// class encounters a non-ASCII byte.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
pub(super) unsafe fn for_each_prefix_chain_2byte_avx2<'a>(
    raw: &'a [u8],
    chain: &crate::search::regex_search::AsciiChain,
    mut on_hit: impl FnMut(LineHit<'a>) -> bool,
) -> Option<()> {
    use crate::search::regex_search::{AsciiChain, ChainMatch};
    use std::arch::x86_64::*;

    let raw_len = raw.len();
    let min_other = chain.min_other_len;
    let Some(max_start) = raw_len.checked_sub(2 + min_other) else {
        return Some(());
    };
    let b0 = chain.anchor_byte;
    let b1 = chain.anchor_byte2;
    let vb0 = _mm256_set1_epi8(b0 as i8);
    let vb1 = _mm256_set1_epi8(b1 as i8);
    let adj_table = &chain.adj_table;
    let ptr = raw.as_ptr();

    let mut line_num = 0usize;
    let mut counted_upto = 0usize;
    let mut from = 0usize;

    'outer: while from <= max_start {
        let mut i = from;
        let mut found: Option<(usize, usize)> = None;

        while i + 127 <= max_start {
            let p0 = ptr.add(i);
            let p1 = ptr.add(i + 1);
            macro_rules! pair32 {
                ($off:expr) => {{
                    let v0 = _mm256_loadu_si256(p0.add($off) as *const __m256i);
                    let v1 = _mm256_loadu_si256(p1.add($off) as *const __m256i);
                    _mm256_and_si256(_mm256_cmpeq_epi8(v0, vb0), _mm256_cmpeq_epi8(v1, vb1))
                }};
            }
            let h0 = pair32!(0);
            let h1 = pair32!(32);
            let h2 = pair32!(64);
            let h3 = pair32!(96);
            let any = _mm256_or_si256(_mm256_or_si256(h0, h1), _mm256_or_si256(h2, h3));
            if _mm256_movemask_epi8(any) != 0 {
                for (chunk_idx, hv) in [h0, h1, h2, h3].into_iter().enumerate() {
                    let mut mask = _mm256_movemask_epi8(hv) as u32;
                    let base = i + chunk_idx * 32;
                    while mask != 0 {
                        let p = base + mask.trailing_zeros() as usize;
                        let tail = p + 2;
                        let adj = *adj_table.get_unchecked(*ptr.add(tail) as usize);
                        if adj == 1 {
                            match chain.match_forward_tail_after_adj(raw, tail) {
                                ChainMatch::Matched(m_end) => {
                                    found = Some((p, m_end));
                                    break;
                                }
                                ChainMatch::NoMatch => {}
                                ChainMatch::NonAscii => return None,
                            }
                        } else if adj == 2 && !AsciiChain::cr_ends_line(raw, tail) {
                            return None;
                        }
                        mask &= mask - 1;
                    }
                    if found.is_some() {
                        break;
                    }
                }
                if found.is_some() {
                    break;
                }
            }
            i += 128;
        }

        if found.is_none() {
            while i + 31 <= max_start {
                let v0 = _mm256_loadu_si256(ptr.add(i) as *const __m256i);
                let v1 = _mm256_loadu_si256(ptr.add(i + 1) as *const __m256i);
                let mut mask = _mm256_movemask_epi8(_mm256_and_si256(
                    _mm256_cmpeq_epi8(v0, vb0),
                    _mm256_cmpeq_epi8(v1, vb1),
                )) as u32;
                while mask != 0 {
                    let p = i + mask.trailing_zeros() as usize;
                    let tail = p + 2;
                    let adj = *adj_table.get_unchecked(*ptr.add(tail) as usize);
                    if adj == 1 {
                        match chain.match_forward_tail_after_adj(raw, tail) {
                            ChainMatch::Matched(m_end) => {
                                found = Some((p, m_end));
                                break;
                            }
                            ChainMatch::NoMatch => {}
                            ChainMatch::NonAscii => return None,
                        }
                    } else if adj == 2 && !AsciiChain::cr_ends_line(raw, tail) {
                        return None;
                    }
                    mask &= mask - 1;
                }
                if found.is_some() {
                    break;
                }
                i += 32;
            }
        }

        if found.is_none() {
            while i <= max_start {
                if *ptr.add(i) == b0 && *ptr.add(i + 1) == b1 {
                    let tail = i + 2;
                    let adj = *adj_table.get_unchecked(*ptr.add(tail) as usize);
                    if adj == 1 {
                        match chain.match_forward_tail_after_adj(raw, tail) {
                            ChainMatch::Matched(m_end) => {
                                found = Some((i, m_end));
                                break;
                            }
                            ChainMatch::NoMatch => {}
                            ChainMatch::NonAscii => return None,
                        }
                    } else if adj == 2 && !AsciiChain::cr_ends_line(raw, tail) {
                        return None;
                    }
                }
                i += 1;
            }
        }

        let Some((m_start, m_end)) = found else {
            break 'outer;
        };

        let line_start = find_nl_back_avx2(raw, from, m_start);
        let nl_pos = find_nl_fwd_avx2(raw, m_end);
        let line_end = if nl_pos > line_start && raw[nl_pos - 1] == b'\r' {
            nl_pos - 1
        } else {
            nl_pos
        };
        if line_start > counted_upto {
            let gap = &raw[counted_upto..line_start];
            line_num += if gap.len() >= 32 {
                count_newlines_avx2(gap)
            } else {
                gap.iter().filter(|&&b| b == b'\n').count()
            };
        }
        let line_raw = &raw[line_start..line_end];
        let line = if (line_raw.len() < 32 && is_ascii_no_nul_swar(line_raw))
            || (line_raw.len() >= 32 && is_ascii_no_nul_avx2(line_raw))
        {
            std::str::from_utf8_unchecked(line_raw)
        } else if memchr::memchr(0, line_raw).is_some() {
            return None;
        } else {
            std::str::from_utf8(line_raw).ok()?
        };
        if !on_hit(LineHit {
            line_num,
            line,
            start: m_start - line_start,
            end: m_end - line_start,
        }) {
            return Some(());
        }
        if nl_pos < raw_len {
            from = nl_pos + 1;
            counted_upto = from;
            line_num += 1;
        } else {
            break;
        }
    }
    Some(())
}

/// Raw-byte ASCII case-insensitive line scanner.
///
/// Uses the 4x-unrolled 128 B/iter AVX2 prefilter (hoisted once per file) and
/// lazily counts newlines only up to matched lines, validating UTF-8 only on
/// matched lines. Returns `None` if a matched line is not valid UTF-8 (e.g.
/// Latin-1 / UTF-16) or if `needle_lower` contains `'s'`/`'k'` and `raw`
/// contains `ſ`/`K`, signalling the caller to fall back to the decoded `&str`.
#[inline]
pub(super) fn for_each_ascii_ci_line_hit_bytes<'a>(
    raw: &'a [u8],
    needle_lower: &str,
    mut on_hit: impl FnMut(LineHit<'a>) -> bool,
) -> Option<()> {
    let needle = needle_lower.as_bytes();
    let nlen = needle.len();
    if nlen == 0 || raw.len() < nlen {
        return Some(());
    }
    let has_s_or_k = needle.contains(&b's') || needle.contains(&b'k');
    let whole_file_ascii_no_nul = if has_s_or_k {
        if is_ascii_no_nul_fast(raw) {
            true
        } else {
            if contains_long_s_or_kelvin(raw) {
                return None;
            }
            false
        }
    } else {
        false
    };
    let pair = (nlen >= 2).then(|| select_rare_pair(needle));
    #[cfg(target_arch = "x86_64")]
    if let Some((pos1, pos2)) = pair {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 checked above; all loads stay within `raw`.
            return unsafe {
                for_each_ascii_ci_line_hit_bytes_avx2(
                    raw,
                    needle,
                    pos1,
                    pos2,
                    whole_file_ascii_no_nul,
                    &mut on_hit,
                )
            };
        }
    }
    let mut line_num = 0usize;
    let mut counted_upto = 0usize;
    let mut from = 0usize;
    while let Some(pos) = find_ascii_ci_from(raw, from, needle, pair) {
        let line_start = memchr::memrchr(b'\n', &raw[from..pos]).map_or(from, |k| from + k + 1);
        let nl_pos = memchr::memchr(b'\n', &raw[pos..]).map_or(raw.len(), |k| pos + k);
        let line_end = if nl_pos > line_start && raw[nl_pos - 1] == b'\r' {
            nl_pos - 1
        } else {
            nl_pos
        };
        if line_start > counted_upto {
            line_num += count_newlines_fast(&raw[counted_upto..line_start]);
        }
        let line = if whole_file_ascii_no_nul {
            // SAFETY: `is_ascii_no_nul_fast(raw)` verified every byte in `raw` is in `1..=127`.
            unsafe { std::str::from_utf8_unchecked(&raw[line_start..line_end]) }
        } else {
            validate_line_utf8(&raw[line_start..line_end])?.0
        };
        let end = (pos - line_start + nlen).min(line.len());
        if !on_hit(LineHit {
            line_num,
            line,
            start: pos - line_start,
            end,
        }) {
            return Some(());
        }
        if nl_pos < raw.len() {
            from = nl_pos + 1;
            counted_upto = from;
            line_num += 1;
        } else {
            break;
        }
    }
    Some(())
}

/// Find the lines of `content` containing `needle_lower` (ASCII, lowercase),
/// case-insensitively, scanning the whole buffer with a 2-byte SIMD
/// case-insensitive prefilter and only resolving line boundaries at hits.
/// Equivalent to running `find_match_position_case_insensitive` on every
/// `lines()` item, but does no per-line work on non-matching lines.
#[cfg(test)]
pub(super) fn ascii_ci_line_hits<'a>(content: &'a str, needle_lower: &str) -> Vec<LineHit<'a>> {
    let mut hits = Vec::new();
    for_each_ascii_ci_line_hit(content, needle_lower, |hit| {
        hits.push(hit);
        true
    });
    hits
}

/// Is the byte at `idx` (or the char starting there) a word character?
#[inline]
pub(super) fn is_word_char_at(bytes: &[u8], idx: usize) -> bool {
    match bytes.get(idx) {
        None => false,
        Some(&b) if b.is_ascii() => b.is_ascii_alphanumeric() || b == b'_',
        // Non-ASCII: Unicode `\w`, as ripgrep's `-w` uses it. Letters and
        // digits, and also combining marks (the vowel signs of Indic
        // scripts, a decomposed accent), connector punctuation and the
        // zero-width joiners.
        Some(_) => std::str::from_utf8(&bytes[idx..])
            .ok()
            .and_then(|s| s.chars().next())
            .is_some_and(regex_syntax::is_word_character),
    }
}

/// Byte index of the char *before* `idx` (`None` at the start).
#[inline]
pub(super) fn prev_char_start(bytes: &[u8], idx: usize) -> Option<usize> {
    if idx == 0 {
        return None;
    }
    let mut i = idx - 1;
    while i > 0 && (bytes[i] & 0xC0) == 0x80 {
        i -= 1;
    }
    Some(i)
}

/// Word-character classification table: `0` = ASCII non-word, `1` = ASCII word
/// (`[A-Za-z0-9_]`), `2` = non-ASCII (`>= 0x80`, requires UTF-8 boundary check).
const ASCII_WORD_CLASS: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        t[i] = if i >= 0x80 {
            2
        } else if (i >= b'a' as usize && i <= b'z' as usize)
            || (i >= b'A' as usize && i <= b'Z' as usize)
            || (i >= b'0' as usize && i <= b'9' as usize)
            || i == b'_' as usize
        {
            1
        } else {
            0
        };
        i += 1;
    }
    t
};

/// Whole-word test for a match at `[start, end)` within `line`.
#[inline]
pub(super) fn is_whole_word(line: &str, start: usize, end: usize) -> bool {
    let b = line.as_bytes();
    if start > 0 {
        let cls = ASCII_WORD_CLASS[b[start - 1] as usize];
        if cls != 0
            && (cls == 1 || prev_char_start(b, start).is_some_and(|i| is_word_char_at(b, i)))
        {
            return false;
        }
    }
    if end < b.len() {
        let cls = ASCII_WORD_CLASS[b[end] as usize];
        if cls != 0 && (cls == 1 || is_word_char_at(b, end)) {
            return false;
        }
    }
    true
}

/// Lines containing `needle` under `opts` (first qualifying hit per line).
///
/// - case-sensitive: SIMD `memmem` over the whole buffer
/// - case-insensitive ASCII: 2-byte SIMD case-insensitive scan
/// - case-insensitive non-ASCII: Unicode fold per line
///
/// With `whole_word`, hits that touch a word character on either side are
/// skipped and the scan continues within the line.
pub(super) fn line_hits<'a>(
    content: &'a str,
    needle: &str,
    needle_lower: &str,
    opts: SearchOptions,
) -> Vec<LineHit<'a>> {
    let bytes = content.as_bytes();
    let mut hits = Vec::new();
    if needle.is_empty() {
        return hits;
    }
    let push_hit = |pos: usize,
                    len: usize,
                    line_num: &mut usize,
                    counted: &mut usize,
                    skip_until: &mut usize,
                    hits: &mut Vec<LineHit<'a>>|
     -> bool {
        let line_start = memchr::memrchr(b'\n', &bytes[..pos]).map_or(0, |i| i + 1);
        let mut line_end = memchr::memchr(b'\n', &bytes[pos..]).map_or(bytes.len(), |i| pos + i);
        let raw_line_end = line_end;
        if line_end > line_start && bytes[line_end - 1] == b'\r' {
            line_end -= 1;
        }
        let line = &content[line_start..line_end];
        // A needle containing `\n` matches across lines; the hit is reported
        // on the line where it starts, with the range clamped to that line.
        let (s, e) = (pos - line_start, (pos - line_start + len).min(line.len()));
        if opts.whole_word && !is_whole_word(line, s, e) {
            return false; // keep scanning this line
        }
        *line_num += memchr::memchr_iter(b'\n', &bytes[*counted..line_start]).count();
        *counted = line_start;
        *skip_until = raw_line_end + 1;
        hits.push(LineHit {
            line_num: *line_num,
            line,
            start: s,
            end: e,
        });
        true
    };
    let (mut line_num, mut counted, mut skip_until) = (0usize, 0usize, 0usize);
    if opts.case_sensitive {
        // Every start position, overlapping ones included: when `}}` in
        // `x}}}` fails the whole-word test, the next candidate is one byte
        // on, not past the rejected match (`find_iter` would skip it).
        let finder = memmem::Finder::new(needle.as_bytes());
        let mut from = 0usize;
        while let Some(i) = bytes.get(from..).and_then(|rest| finder.find(rest)) {
            let pos = from + i;
            from = pos + 1;
            if pos < skip_until {
                from = skip_until;
                continue;
            }
            push_hit(
                pos,
                needle.len(),
                &mut line_num,
                &mut counted,
                &mut skip_until,
                &mut hits,
            );
        }
    } else if ascii_fold_suffices(content, needle_lower) {
        let nb = needle_lower.as_bytes();
        let pair = (nb.len() >= 2).then(|| select_rare_pair(nb));
        let mut from = 0usize;
        while let Some(pos) = find_ascii_ci_from(bytes, from, nb, pair) {
            if push_hit(
                pos,
                nb.len(),
                &mut line_num,
                &mut counted,
                &mut skip_until,
                &mut hits,
            ) {
                from = skip_until;
            } else {
                from = pos + 1;
            }
        }
    } else {
        // Unicode fold: per line, all occurrences until one qualifies.
        let mut offset = 0usize;
        for (n, line) in content.lines().enumerate() {
            let mut from = 0usize;
            while let Some((s, e)) = unicode_ci_find(&line[from..], needle_lower) {
                let (s, e) = (from + s, from + e);
                if !opts.whole_word || is_whole_word(line, s, e) {
                    hits.push(LineHit {
                        line_num: n,
                        line,
                        start: s,
                        end: e,
                    });
                    break;
                }
                // Try the next start, not the end: matches can overlap.
                from = s + line[s..].chars().next().map_or(1, char::len_utf8);
            }
            offset += line.len() + 1;
        }
        let _ = offset;
    }
    hits
}

/// The text to verify in a document, with its matching options.
#[derive(Debug, Clone)]
pub struct TermSet {
    /// (original, lowercase) text to find
    pub term: (String, String),
    pub opts: SearchOptions,
}

impl TermSet {
    pub(super) fn single(original: &str, lower: &str) -> Self {
        Self {
            term: (original.to_string(), lower.to_string()),
            opts: SearchOptions::default(),
        }
    }

    pub(super) fn from_parsed(parsed: &ParsedQuery) -> Self {
        Self {
            term: (parsed.text.clone(), fold_str(&parsed.text).into_owned()),
            opts: parsed.options,
        }
    }

    /// Does the file name `name` match the primary term under the query's
    /// options? A synthetic filename hit must obey `case:` and `word:` like
    /// a content hit does.
    pub(super) fn matches_file_name(&self, name: &str) -> bool {
        let (original, lower) = &self.term;
        let hit = if self.opts.case_sensitive {
            name.find(original.as_str())
                .map(|s| (s, s + original.len()))
        } else {
            find_match_position_case_insensitive(name, lower)
        };
        match hit {
            Some((s, e)) => !self.opts.whole_word || is_whole_word(name, s, e),
            None => false,
        }
    }
}

/// Drop leading item modifiers (`pub`, `pub(crate)`, `export`, `public`,
/// `static`, `async`, `unsafe`, `const`, `default`, `extern "C"`) so the
/// start-of-line test sees the keyword a reader reads first.
#[inline]
pub(super) fn strip_item_modifiers(mut s: &str) -> &str {
    loop {
        let Some(&first) = s.as_bytes().first() else {
            return s;
        };
        let rest = match first {
            b'p' => s
                .strip_prefix("pub ")
                .or_else(|| s.strip_prefix("public "))
                .or_else(|| s.strip_prefix("private "))
                .or_else(|| s.strip_prefix("protected "))
                .or_else(|| {
                    s.strip_prefix("pub(")
                        .and_then(|r| r.find(')').map(|close| &r[close + 1..]))
                }),
            b'e' => s.strip_prefix("export ").or_else(|| {
                s.strip_prefix("extern \"")
                    .and_then(|r| r.find('"').map(|close| &r[close + 1..]))
            }),
            b's' => s.strip_prefix("static "),
            b'a' => s
                .strip_prefix("async ")
                .or_else(|| s.strip_prefix("abstract ")),
            b'u' => s.strip_prefix("unsafe "),
            b'c' => s.strip_prefix("const "),
            b'd' => s.strip_prefix("default "),
            b'f' => s.strip_prefix("final "),
            b'o' => s.strip_prefix("override "),
            _ => return s,
        };
        match rest {
            Some(r) => s = trim_start_ascii_fast(r),
            None => return s,
        }
    }
}

/// Inline scoring function with pre-computed values (no method call overhead, no redundant lookups)
///
/// `original_query` is the un-lowered query for exact case-sensitive match boosting.
/// `query_lower` is the lowercased query for start-of-line checks.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(super) fn calculate_score_inline(
    line: &str,
    match_span: (usize, usize),
    original_query: &str,
    query_lower: &str,
    is_symbol_def: bool,
    is_src_lib: bool,
    is_test_path: bool,
    dependency_boost: f64,
) -> f64 {
    calculate_score_inline_bounded(
        line,
        match_span,
        original_query,
        query_lower,
        is_symbol_def,
        is_src_lib,
        is_test_path,
        dependency_boost,
        0.0,
        false,
    )
}

/// Floor-bounded variant of [`calculate_score_inline`].
///
/// When `floor > 0.0`, returns `0.0` immediately if the maximum possible score
/// for this line (given its length and definition status) cannot beat `floor`,
/// skipping `contains_bytes_fast`, whitespace trimming, modifier stripping, and
/// whole-word boundary checks. When `match_is_first_ci` is `true`, `match_start`
/// is known to be the leftmost ASCII case-insensitive occurrence of `query_lower`
/// on `line`, allowing exact-case fallback to skip `0..=match_start` and the
/// start-of-line check to compare offsets instead of running `eq_ignore_ascii_case`.
/// Otherwise produces the bit-for-bit identical score.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(super) fn calculate_score_inline_bounded(
    line: &str,
    (match_start, match_end): (usize, usize),
    original_query: &str,
    query_lower: &str,
    is_symbol_def: bool,
    is_src_lib: bool,
    is_test_path: bool,
    dependency_boost: f64,
    floor: f64,
    match_is_first_ci: bool,
) -> f64 {
    let w = &RankingWeights::DEFAULT;
    let mut score = dependency_boost;

    // Tests, examples, mocks and fixtures mention everything; demote them.
    if is_test_path {
        score *= w.test_path;
    }

    // Boost for symbol definitions (pre-computed)
    if is_symbol_def {
        score *= w.symbol_definition;
    }

    // Boost for primary source directories (pre-computed)
    if is_src_lib {
        score *= w.src_lib_dir;
    }

    let line_bytes = line.as_bytes();
    let line_len = line_bytes.len();
    let len_factor = if line_len <= 512 {
        RankingWeights::default_line_length_lut()[line_len]
    } else {
        w.line_length_factor(line_len)
    };

    if floor > 0.0 {
        let rem_max = if is_symbol_def {
            w.exact_case * w.public_definition * w.line_start * w.whole_word * (1.0 + 1e-12)
        } else {
            w.exact_case * w.line_start * w.whole_word * (1.0 + 1e-12)
        };
        if score * len_factor * rem_max <= floor {
            return 0.0;
        }
    }

    // Boost for exact case-sensitive matches (using the original un-lowered query).
    // Fast-path: check the matched span first so matching-case hits avoid a full line scan.
    let orig_bytes = original_query.as_bytes();
    let exact_hit = if match_end <= line_len && &line_bytes[match_start..match_end] == orig_bytes {
        true
    } else if match_is_first_ci {
        // No case-insensitive match exists before `match_start`, so no exact-case
        // match can start at or before `match_start` either.
        let tail_start = match_start.saturating_add(1);
        tail_start + orig_bytes.len() <= line_len
            && contains_bytes_fast(&line_bytes[tail_start..], orig_bytes)
    } else {
        contains_bytes_fast(line_bytes, orig_bytes)
    };
    if exact_hit {
        score *= w.exact_case;
    }

    // Boost for shorter lines (more relevant) — gentle logarithmic curve
    score *= len_factor;

    // A public definition is what a reader usually wants first: `pub fn
    // block_on` in runtime.rs over the scheduler's internal `fn block_on`.
    let trimmed = trim_start_ascii_fast(line);
    let trimmed_bytes = trimmed.as_bytes();
    let trimmed_offset = line_len - trimmed_bytes.len();
    let first_b = trimmed_bytes.first().copied().unwrap_or(0);
    if is_symbol_def
        && ((first_b == b'p' && (trimmed.starts_with("pub ") || trimmed.starts_with("public ")))
            || (first_b == b'e' && trimmed.starts_with("export ")))
    {
        score *= w.public_definition;
    }

    // Boost for the query appearing at the start of the line, ignoring
    // visibility and other item modifiers: `pub fn block_on` starts with
    // `fn block_on` as far as a reader is concerned.
    let ql_bytes = query_lower.as_bytes();
    if !ql_bytes.is_empty() && trimmed_bytes.len() >= ql_bytes.len() {
        let may_have_modifier = matches!(
            first_b,
            b'p' | b'e' | b's' | b'a' | b'u' | b'c' | b'd' | b'f' | b'o'
        );
        let at_line_start = if match_is_first_ci && match_end - match_start == ql_bytes.len() {
            if !may_have_modifier {
                match_start == trimmed_offset
            } else {
                let head_bytes = strip_item_modifiers(trimmed).as_bytes();
                let head_offset = line_len - head_bytes.len();
                head_offset == match_start
                    || (head_offset > match_start
                        && head_bytes.len() >= ql_bytes.len()
                        && head_bytes[0].eq_ignore_ascii_case(&ql_bytes[0])
                        && head_bytes[1..ql_bytes.len()].eq_ignore_ascii_case(&ql_bytes[1..]))
            }
        } else {
            let head_bytes = if may_have_modifier {
                strip_item_modifiers(trimmed).as_bytes()
            } else {
                trimmed_bytes
            };
            head_bytes.len() >= ql_bytes.len()
                && head_bytes[0].eq_ignore_ascii_case(&ql_bytes[0])
                && head_bytes[1..ql_bytes.len()].eq_ignore_ascii_case(&ql_bytes[1..])
        };
        if at_line_start {
            score *= w.line_start;
        }
    }

    // What was typed, not the start of a longer name: `class ModelForm`
    // finds `class ModelForm(` before `class ModelFormOptions:`.
    if match_end > match_start && is_whole_word(line, match_start, match_end) {
        score *= w.whole_word;
    }

    score
}

/// Inline regex scoring function with pre-computed values.
///
/// Uses `m_start` (byte offset of the leftmost regex match on `line`) and
/// `has_start_look` to skip re-running `regex.find(trimmed)` on almost every hit.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(super) fn calculate_score_regex_inline(
    line: &str,
    m_start: usize,
    regex: &Regex,
    has_start_look: bool,
    is_symbol_def: bool,
    is_src_lib: bool,
    is_test_path: bool,
    dependency_boost: f64,
    floor: f64,
) -> f64 {
    let w = &RankingWeights::DEFAULT;
    let mut score = 1.0;

    // Test, example and fixture paths rank below shipped code, as in a
    // plain-text search.
    if is_test_path {
        score *= w.test_path;
    }

    // Boost for symbol definitions (pre-computed)
    if is_symbol_def {
        score *= w.symbol_definition;
    }

    // Boost for primary source directories (pre-computed)
    if is_src_lib {
        score *= w.src_lib_dir;
    }

    // Boost for shorter lines (more relevant) — gentle logarithmic curve
    let line_len = line.len();
    score *= if line_len <= 512 {
        RankingWeights::default_line_length_lut()[line_len]
    } else {
        w.line_length_factor(line_len)
    };

    if floor > 0.0 && score * w.line_start * dependency_boost * (1.0 + 1e-12) <= floor {
        return 0.0;
    }

    // Boost for matches at the start of the line.
    // `m_start` is the leftmost match in `line`:
    // - If `m_start == leading_ws`, the match starts at offset 0 of `trimmed`.
    // - If `m_start > leading_ws` and the regex has no start/word look-around,
    //   trimming leading whitespace cannot create an earlier match at offset 0.
    // Fast-path: a non-whitespace ASCII byte immediately before `m_start`
    // guarantees `leading_ws < m_start`, skipping the leading-whitespace scan.
    if has_start_look || m_start == 0 || !line.as_bytes()[m_start - 1].is_ascii_graphic() {
        let trimmed = trim_start_ascii_fast(line);
        let leading_ws = line_len - trimmed.len();
        if m_start == leading_ws
            || ((m_start < leading_ws || has_start_look)
                && regex.find(trimmed).is_some_and(|m| m.start() == 0))
        {
            score *= w.line_start;
        }
    }

    // Apply pre-computed dependency boost
    score * dependency_boost
}

#[cfg(test)]
mod parity;

#[cfg(test)]
mod fast_scan_tests {
    use super::*;

    #[test]
    fn test_ascii_ci_needle_parity() {
        let needles = ["e", "fn", "error", "config", "return", "x"];
        let haystacks = [
            "",
            "e",
            "E",
            "Error",
            "IoError",
            "MyConfigBuilder",
            "return_value",
            "RETURN",
            "no_match_here",
            "short",
            "a_very_long_symbol_name_with_Error_at_the_end",
        ];
        for n in needles {
            let needle = AsciiCiNeedle::new(n.as_bytes());
            for h in haystacks {
                let expected = h.to_ascii_lowercase().contains(n);
                assert_eq!(
                    needle.contains_bytes(h.as_bytes()),
                    expected,
                    "needle={n:?} haystack={h:?}"
                );
            }
        }
    }

    #[test]
    fn test_count_newlines_fast_across_simd_and_sad_boundaries() {
        for len in [0, 1, 15, 16, 31, 32, 33, 63, 64, 127, 128, 255, 256, 1024] {
            let mut buf = vec![b'a'; len];
            for i in (0..len).step_by(7) {
                buf[i] = b'\n';
            }
            let expected = buf.iter().filter(|&&b| b == b'\n').count();
            assert_eq!(count_newlines_fast(&buf), expected, "len={len}");
        }
        // Exceed 63 * 128 = 8064 bytes of consecutive '\n' to exercise the SAD flush boundary.
        let all_nl = vec![b'\n'; 20_000];
        assert_eq!(count_newlines_fast(&all_nl), 20_000);
        let mut mixed = vec![b'\n'; 17_000];
        for i in (0..mixed.len()).step_by(3) {
            mixed[i] = b'x';
        }
        let expected = mixed.iter().filter(|&&b| b == b'\n').count();
        assert_eq!(count_newlines_fast(&mixed), expected);
    }

    #[test]
    fn test_is_ascii_no_nul_fast_boundaries() {
        for len in [0, 1, 7, 8, 9, 15, 16, 31, 32, 33, 64, 128, 200] {
            let clean = vec![b'x'; len];
            assert!(is_ascii_no_nul_fast(&clean), "clean len={len}");
            if len > 0 {
                for pos in [0, len / 2, len - 1] {
                    let mut with_nul = clean.clone();
                    with_nul[pos] = 0;
                    assert!(!is_ascii_no_nul_fast(&with_nul), "nul len={len} pos={pos}");
                    let mut with_hi = clean.clone();
                    with_hi[pos] = 0x80;
                    assert!(!is_ascii_no_nul_fast(&with_hi), "hi len={len} pos={pos}");
                }
            }
        }
    }

    #[test]
    fn test_for_each_ascii_ci_line_hit_bytes_edge_cases() {
        // Multi-line CRLF + LF + AVX2 boundary offsets.
        let mut text = String::new();
        for i in 0..40 {
            if i % 5 == 0 {
                text.push_str(&format!("line {i}: ReTuRn value_{i};\r\n"));
            } else {
                text.push_str(&format!("line {i}: ordinary padding text here\n"));
            }
        }
        let mut hits = Vec::new();
        let res = for_each_ascii_ci_line_hit_bytes(text.as_bytes(), "return", |h| {
            hits.push((h.line_num, h.line.to_string(), h.start, h.end));
            true
        });
        assert!(res.is_some());
        assert_eq!(hits.len(), 8);
        assert_eq!(hits[0].0, 0);
        assert_eq!(&hits[0].1[hits[0].2..hits[0].3], "ReTuRn");
        assert!(!hits[0].1.ends_with('\r'));
        assert_eq!(hits[7].0, 35);

        // Long-s / Kelvin sign triggers `None` fallback when needle contains 's' or 'k'.
        let kelvin = "temperature \u{212A}elvin\n".as_bytes();
        assert!(for_each_ascii_ci_line_hit_bytes(kelvin, "kelvin", |_| true).is_none());
        let long_s = "long \u{017F}ound\n".as_bytes();
        assert!(for_each_ascii_ci_line_hit_bytes(long_s, "sound", |_| true).is_none());

        // Invalid UTF-8 on a matching line triggers `None` fallback.
        let bad_utf8 = b"before\nreturn \xFF\xFE bad\nafter\n";
        assert!(for_each_ascii_ci_line_hit_bytes(bad_utf8, "return", |_| true).is_none());

        // NUL byte on a matching line triggers `None` fallback.
        let with_nul = b"ok\nreturn\0here\n";
        assert!(for_each_ascii_ci_line_hit_bytes(with_nul, "return", |_| true).is_none());
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn test_simd_chain_scanners_match_regex() {
        use crate::search::regex_search::{FastRegexPath, RegexAnalysis};
        if !std::arch::is_x86_feature_detected!("avx2") {
            return;
        }

        let mut text = String::new();
        for i in 0..80 {
            if i % 7 == 0 {
                text.push_str(&format!("prefix padding {i}: [a-z] match_0{i}: value\n"));
            } else if i % 5 == 0 {
                text.push_str(&format!("line {i} has fn_helper_{i}(arg1, arg2) call\n"));
            } else {
                text.push_str(&format!(
                    "ordinary filler line {i} with enough bytes to cross 128-byte avx2 blocks\n"
                ));
            }
        }

        // Suffix chain with range class (`[0-9]+:`) exercises `for_each_suffix_chain_range_avx2`.
        let r1 = RegexAnalysis::analyze(r"[0-9]+:").unwrap();
        let Some(FastRegexPath::SuffixChain(ref chain1)) = r1.fast_path else {
            panic!("expected SuffixChain for `[0-9]+:`");
        };
        let (lo, span) = chain1.adj_range.expect("expected adj_range for `[0-9]+:`");
        let mut fast1 = Vec::new();
        // SAFETY: AVX2 checked above.
        unsafe {
            for_each_suffix_chain_range_avx2(text.as_bytes(), chain1, lo, span, |h| {
                fast1.push((h.line_num, h.start, h.end));
                true
            })
        }
        .unwrap();
        let re1 = regex::Regex::new(r"[0-9]+:").unwrap();
        let ref1: Vec<(usize, usize, usize)> = text
            .lines()
            .enumerate()
            .filter_map(|(ln, l)| re1.find(l).map(|m| (ln, m.start(), m.end())))
            .collect();
        assert_eq!(fast1, ref1);

        // Prefix chain with 2-byte literal (`fn[a-z_]+`) exercises `for_each_prefix_chain_2byte_avx2`.
        let r2 = RegexAnalysis::analyze(r"fn[a-z_]+").unwrap();
        let Some(FastRegexPath::PrefixChain(ref chain2)) = r2.fast_path else {
            panic!("expected PrefixChain for `fn[a-z_]+`");
        };
        assert_eq!(chain2.anchor_len, 2);
        let mut fast2 = Vec::new();
        // SAFETY: AVX2 checked above; `anchor_len == 2`.
        unsafe {
            for_each_prefix_chain_2byte_avx2(text.as_bytes(), chain2, |h| {
                fast2.push((h.line_num, h.start, h.end));
                true
            })
        }
        .unwrap();
        let re2 = regex::Regex::new(r"fn[a-z_]+").unwrap();
        let ref2: Vec<(usize, usize, usize)> = text
            .lines()
            .enumerate()
            .filter_map(|(ln, l)| re2.find(l).map(|m| (ln, m.start(), m.end())))
            .collect();
        assert_eq!(fast2, ref2);

        // 3-segment suffix chain (`[a-z]+_[a-z]+_[a-z]+\(`) exercises the specialized 3-seg path.
        let mut text3 = String::new();
        for i in 0..80 {
            if i % 6 == 0 {
                text3.push_str(&format!(
                    "    let x = get(a) + foo_bar(b) + alpha_beta_gamma(c, {i});\r\n"
                ));
            } else if i % 11 == 0 {
                text3.push_str(&format!("a_b_c() trailing line {i}\n"));
            } else {
                text3.push_str(&format!(
                    "filler line {i} with plain(calls) and two_parts(only) across 128-byte blocks\n"
                ));
            }
        }
        let r3 = RegexAnalysis::analyze(r"[a-z]+_[a-z]+_[a-z]+\(").unwrap();
        let Some(FastRegexPath::SuffixChain(ref chain3)) = r3.fast_path else {
            panic!("expected SuffixChain for `[a-z]+_[a-z]+_[a-z]+\\(`");
        };
        let (lo3, span3) = chain3
            .adj_range
            .expect("expected adj_range for 3-seg chain");
        let mut fast3 = Vec::new();
        // SAFETY: AVX2 checked above.
        unsafe {
            for_each_suffix_chain_range_avx2(text3.as_bytes(), chain3, lo3, span3, |h| {
                fast3.push((h.line_num, h.start, h.end));
                true
            })
        }
        .unwrap();
        let re3 = regex::Regex::new(r"[a-z]+_[a-z]+_[a-z]+\(").unwrap();
        let ref3: Vec<(usize, usize, usize)> = text3
            .lines()
            .enumerate()
            .filter_map(|(ln, l)| re3.find(l).map(|m| (ln, m.start(), m.end())))
            .collect();
        assert_eq!(fast3, ref3);
    }

    #[test]
    fn ascii_ci_needle_lengths_and_non_letters() {
        let cases = [
            ("", "abc", true),
            ("a", "XAY", true),
            ("a", "xyz", false),
            ("ab", "xAbY", true),
            ("ab", "xAcY", false),
            ("req", "HttpRequest", true),
            ("req", "RePlay", false),
            ("foo_bar", "my_FOO_BAR_baz", true),
            // Non-letter bytes must NOT fold via `| 0x20` (`@` is 0x40, `` ` `` is 0x60).
            ("@a", "`a", false),
            ("_a", "\x7fa", false),
            ("01", "P1", false),
        ];
        for (needle, hay, expected) in cases {
            let n = AsciiCiNeedle::new(needle.as_bytes());
            assert_eq!(
                n.contains_bytes(hay.as_bytes()),
                expected,
                "needle={needle:?} hay={hay:?}"
            );
        }
    }

    #[test]
    fn ascii_ci_needle_swar_sse2_boundaries_and_borrow_safety() {
        // Exercise scalar (<8), 8-byte SWAR (8..15), and 16-byte SSE2 (>=16)
        // spans, including overlapping tail loads and SWAR borrow hazards
        // (`b1` followed immediately by `b1 ^ 1`, i.e., `a` followed by `` ` ``).
        let needles = ["z", "ab", "req", "get_", "block_on", "long_identifier_17"];
        for needle in needles {
            let n = AsciiCiNeedle::new(needle.as_bytes());
            let upper = needle.to_ascii_uppercase();
            for pad_before in [0usize, 1, 7, 8, 9, 15, 16, 17, 31, 32, 48] {
                for pad_after in [0usize, 1, 7, 8, 15, 16] {
                    let prefix = "x".repeat(pad_before);
                    let suffix = "y".repeat(pad_after);
                    let hit = format!("{prefix}{upper}{suffix}");
                    assert!(
                        n.contains_bytes(hit.as_bytes()),
                        "expected hit needle={needle:?} pad=({pad_before},{pad_after})"
                    );
                    let miss = format!("{prefix}{}{suffix}", "w".repeat(needle.len()));
                    assert!(
                        !n.contains_bytes(miss.as_bytes()),
                        "expected miss needle={needle:?} pad=({pad_before},{pad_after})"
                    );
                }
            }
        }
        // SWAR borrow edge case: byte k-1 matches `b1` (x1 == 0x00) and byte k has
        // x1 == 0x01 while byte k matches `b2` — must NOT false-positive.
        let n = AsciiCiNeedle::new(b"ab");
        assert!(!n.contains_bytes(b"xxxxxxxxa`bxxxxx"));
        assert!(!n.contains_bytes(b"xxxxxxxxa`bxxxxxxxxxxxxxxxxx"));
    }

    #[test]
    fn calculate_score_inline_bounded_first_ci_parity() {
        let lines = [
            "return x",
            "        return x",
            "                RETURN x; return y",
            "    pub fn block_on() {}",
            "        pub(crate) async fn block_on() {}",
            "    pub fn pub_helper() {}",
            "    export function foo() {}",
            "    let value = Config::new();",
            "\t\tConfig::default()",
            "                // comment with RETURN and return later",
        ];
        let queries = [
            ("return", "return"),
            ("Return", "return"),
            ("block_on", "block_on"),
            ("fn", "fn"),
            ("pub", "pub"),
            ("Config", "config"),
            ("foo", "foo"),
        ];
        for line in lines {
            for (orig, lower) in queries {
                let Some((start, end)) = find_match_position_case_insensitive(line, lower) else {
                    continue;
                };
                for is_def in [false, true] {
                    let slow = calculate_score_inline_bounded(
                        line,
                        (start, end),
                        orig,
                        lower,
                        is_def,
                        true,
                        false,
                        1.5,
                        0.0,
                        false,
                    );
                    let fast = calculate_score_inline_bounded(
                        line,
                        (start, end),
                        orig,
                        lower,
                        is_def,
                        true,
                        false,
                        1.5,
                        0.0,
                        true,
                    );
                    assert_eq!(
                        fast.to_bits(),
                        slow.to_bits(),
                        "line={line:?} query={orig:?} is_def={is_def}"
                    );
                }
            }
        }
    }
}
