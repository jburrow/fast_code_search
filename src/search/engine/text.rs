//! Split out of the search engine module; see `engine/mod.rs`.

use super::*;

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
    let needle_len = needle_lower.len();
    if haystack.len() < needle_len {
        return false;
    }

    let needle_bytes = needle_lower.as_bytes();
    let haystack_bytes = haystack.as_bytes();
    let first_needle = needle_bytes[0];
    // Also match uppercase variant of first byte for faster skip
    let first_needle_upper = if first_needle.is_ascii_lowercase() {
        first_needle - 32
    } else {
        first_needle
    };

    let mut i = 0;
    let max_start = haystack_bytes.len() - needle_len;

    while i <= max_start {
        let h = haystack_bytes[i];
        // Quick first-byte check (handles both cases)
        if h == first_needle || h == first_needle_upper {
            // Check rest of needle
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
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Default for `[search] max_line_bytes`: the most bytes of one line a
/// result carries (the match line and each context line).
///
/// Measured, not guessed (docs/book/src/benchmarks/search-limits.md): no
/// line of tokio is longer than 454 bytes, and 324 of Django's 1.13M lines
/// (0.03%) are longer than 500, every one of them minified vendor
/// JavaScript or CSS (`jquery.min.js` is one 87 KB line). Before the cap, a
/// search with one line of context around 4 hits in minified files sent
/// 17 MB and took the web UI 2.1 s to show (0.15 s for ordinary files).
pub const DEFAULT_MAX_LINE_BYTES: usize = 500;

/// Result of cutting a line to a window around a match
pub struct TruncatedContent {
    /// The window, with `…` at each end that was cut.
    pub content: String,
    /// Match start within `content`.
    pub match_start: usize,
    /// Match end within `content` (cut at the window's end when the match
    /// itself is longer than the window).
    pub match_end: usize,
    pub was_truncated: bool,
}

/// Cut `line` to at most `max_bytes` bytes (plus a 3-byte `…` at each cut
/// end), centred on the match at `match_start..match_end`; a match longer
/// than the window is shown from its start. `max_bytes == 0` means no cap.
/// The window never splits a UTF-8 character.
#[inline]
pub fn truncate_around_match(
    line: &str,
    match_start: usize,
    match_end: usize,
    max_bytes: usize,
) -> TruncatedContent {
    if max_bytes == 0 || line.len() <= max_bytes {
        return TruncatedContent {
            content: line.to_string(),
            match_start,
            match_end,
            was_truncated: false,
        };
    }
    let len = line.len();
    let match_start = match_start.min(len);
    let match_end = match_end.clamp(match_start, len);
    let match_len = match_end - match_start;
    let (window_start, window_end) = if match_len >= max_bytes {
        (match_start, match_start + max_bytes)
    } else {
        let before = (max_bytes - match_len) / 2;
        let start = match_start.saturating_sub(before);
        let end = (start + max_bytes).min(len);
        // Near the end of the line, spend the unused budget before the match.
        (end.saturating_sub(max_bytes), end)
    };
    let safe_start = find_char_boundary_floor(line, window_start);
    let safe_end = find_char_boundary_ceil(line, window_end);
    windowed(line, safe_start, safe_end, match_start, match_end)
}

/// Cut a line that holds no match (a context line) to its first
/// `max_bytes` bytes, ending in `…`. `max_bytes == 0` means no cap.
pub fn truncate_line_head(line: &str, max_bytes: usize) -> TruncatedContent {
    if max_bytes == 0 || line.len() <= max_bytes {
        return TruncatedContent {
            content: line.to_string(),
            match_start: 0,
            match_end: 0,
            was_truncated: false,
        };
    }
    windowed(line, 0, find_char_boundary_floor(line, max_bytes), 0, 0)
}

/// `line[start..end]` with `…` at each cut end, and the match offsets moved
/// into it (clamped to the window).
fn windowed(
    line: &str,
    start: usize,
    end: usize,
    match_start: usize,
    match_end: usize,
) -> TruncatedContent {
    const ELLIPSIS_BYTE_LEN: usize = '…'.len_utf8(); // 3
    let prefix_truncated = start > 0;
    let suffix_truncated = end < line.len();
    let mut content = String::with_capacity(end - start + 2 * ELLIPSIS_BYTE_LEN);
    if prefix_truncated {
        content.push('…');
    }
    content.push_str(&line[start..end]);
    if suffix_truncated {
        content.push('…');
    }
    let shift = |pos: usize| {
        pos.clamp(start, end) - start
            + if prefix_truncated {
                ELLIPSIS_BYTE_LEN
            } else {
                0
            }
    };
    TruncatedContent {
        content,
        match_start: shift(match_start),
        match_end: shift(match_end),
        was_truncated: prefix_truncated || suffix_truncated,
    }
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

/// Fast ASCII-oriented `str::trim_start()`: skips spaces and tabs in a tight
/// byte loop and falls back to `str::trim_start()` only for control or
/// non-ASCII bytes.
#[inline]
pub(super) fn trim_start_ascii_fast(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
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
    fn line_slice(&mut self, line: usize) -> &'a [crate::symbols::store::PackedSymbol] {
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

    /// Whether `line` (0-based, with its current text) holds a definition.
    /// Symbols are captured at index time; when the file has changed on
    /// disk since (file watching off, or not caught up) a recorded line may
    /// now hold something else. It only counts while a symbol name
    /// recorded for it is still on it, so an edit above a definition drops
    /// the boost instead of moving it onto an unrelated line.
    #[inline]
    pub(super) fn is_definition_line(&mut self, line: usize, text: &str) -> bool {
        let slice = self.line_slice(line);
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
                    && contains_bytes_fast(text_bytes, self.symbols.name(s.name).as_bytes())
            })
    }

    #[inline]
    pub(super) fn any_name_on_line(
        &mut self,
        line: usize,
        mut pred: impl FnMut(&str) -> bool,
    ) -> bool {
        let slice = self.line_slice(line);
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
fn select_rare_pair(needle: &[u8]) -> (usize, usize) {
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
fn find_ascii_ci_from(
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

    // Process 32 start positions per iteration while `i + 31 <= max_start`
    // (guarantees `i + pos2 + 32 <= bytes.len()` since `pos2 < nlen`).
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
            line_num += memchr::memchr_iter(b'\n', &bytes[counted_upto..line_start]).count();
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

/// Whole-word test for a match at `[start, end)` within `line`.
#[inline]
pub(super) fn is_whole_word(line: &str, start: usize, end: usize) -> bool {
    let b = line.as_bytes();
    let before = prev_char_start(b, start).is_some_and(|i| is_word_char_at(b, i));
    !before && !is_word_char_at(b, end)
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
    (match_start, match_end): (usize, usize),
    original_query: &str,
    query_lower: &str,
    is_symbol_def: bool,
    is_src_lib: bool,
    is_test_path: bool,
    dependency_boost: f64,
) -> f64 {
    let w = &RankingWeights::DEFAULT;
    let mut score = 1.0;

    // Tests, examples, mocks and fixtures mention everything; demote them.
    if is_test_path {
        score *= w.test_path;
    }

    // Boost for exact case-sensitive matches (using the original un-lowered query).
    // Fast-path: check the matched span first so matching-case hits avoid a full line scan.
    if line.get(match_start..match_end) == Some(original_query)
        || contains_bytes_fast(line.as_bytes(), original_query.as_bytes())
    {
        score *= w.exact_case;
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
    score *= w.line_length_factor(line.len());

    // A public definition is what a reader usually wants first: `pub fn
    // block_on` in runtime.rs over the scheduler's internal `fn block_on`.
    let trimmed = trim_start_ascii_fast(line);
    if is_symbol_def
        && (trimmed.starts_with("pub ")
            || trimmed.starts_with("export ")
            || trimmed.starts_with("public "))
    {
        score *= w.public_definition;
    }

    // Boost for the query appearing at the start of the line, ignoring
    // visibility and other item modifiers: `pub fn block_on` starts with
    // `fn block_on` as far as a reader is concerned.
    let head = strip_item_modifiers(trimmed);
    if head.len() >= query_lower.len()
        && head.as_bytes()[..query_lower.len()].eq_ignore_ascii_case(query_lower.as_bytes())
    {
        score *= w.line_start;
    }

    // What was typed, not the start of a longer name: `class ModelForm`
    // finds `class ModelForm(` before `class ModelFormOptions:`.
    if match_end > match_start && is_whole_word(line, match_start, match_end) {
        score *= w.whole_word;
    }

    // Apply pre-computed dependency boost
    score * dependency_boost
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
    score *= w.line_length_factor(line.len());

    // Boost for matches at the start of the line.
    // `m_start` is the leftmost match in `line`:
    // - If `m_start == leading_ws`, the match starts at offset 0 of `trimmed`.
    // - If `m_start > leading_ws` and the regex has no start/word look-around,
    //   trimming leading whitespace cannot create an earlier match at offset 0.
    let trimmed = trim_start_ascii_fast(line);
    let leading_ws = line.len() - trimmed.len();
    if m_start == leading_ws
        || ((m_start < leading_ws || has_start_look)
            && regex.find(trimmed).is_some_and(|m| m.start() == 0))
    {
        score *= w.line_start;
    }

    // Apply pre-computed dependency boost
    score * dependency_boost
}
