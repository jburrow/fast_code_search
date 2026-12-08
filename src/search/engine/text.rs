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
    line[..byte_offset.min(line.len())].chars().count()
}

/// Per-document symbol lookups built lazily on the first match of a scan.
pub(super) struct SymbolLineMaps<'a> {
    pub(super) def_lines: Vec<usize>,
    pub(super) def_set: FxHashSet<usize>,
    pub(super) use_set: bool,
    pub(super) names_by_line: FxHashMap<usize, Vec<&'a str>>,
}

impl<'a> SymbolLineMaps<'a> {
    pub(super) fn build(symbols: crate::symbols::FileSymbols<'a>) -> Self {
        // The synthetic FileName symbol lives at line 0 and must NOT count as
        // a definition line, otherwise every match on the first line of every
        // file gets the definition boost.
        let def_lines: Vec<usize> = symbols
            .iter()
            .filter(|s| s.is_definition && s.symbol_type != SymbolType::FileName)
            .map(|s| s.line)
            .collect();
        // Linear Vec::contains beats a hash set for the usual handful of
        // definitions; promote to a set only for symbol-dense files.
        let use_set = def_lines.len() > 32;
        let def_set: FxHashSet<usize> = if use_set {
            def_lines.iter().copied().collect()
        } else {
            FxHashSet::default()
        };
        let names_by_line: FxHashMap<usize, Vec<&'a str>> = symbols
            .iter()
            .filter(|s| s.symbol_type != SymbolType::FileName)
            .fold(FxHashMap::default(), |mut map, s| {
                map.entry(s.line).or_default().push(s.name);
                map
            });
        Self {
            def_lines,
            def_set,
            use_set,
            names_by_line,
        }
    }

    /// Whether `line` (0-based, with its current text) holds a definition.
    /// Symbols are captured at index time; when the file has changed on
    /// disk since (file watching off, or not caught up) a recorded line may
    /// now hold something else. It only counts while a symbol name
    /// recorded for it is still on it, so an edit above a definition drops
    /// the boost instead of moving it onto an unrelated line.
    pub(super) fn is_definition_line(&self, line: usize, text: &str) -> bool {
        let recorded = if self.use_set {
            self.def_set.contains(&line)
        } else {
            self.def_lines.contains(&line)
        };
        recorded
            && self
                .names_on_line(line)
                .is_some_and(|names| names.iter().any(|n| text.contains(n)))
    }

    pub(super) fn names_on_line(&self, line: usize) -> Option<&Vec<&'a str>> {
        self.names_by_line.get(&line)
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

/// Find the lines of `content` containing `needle_lower` (ASCII, lowercase),
/// case-insensitively, scanning the whole buffer with `memchr` on the first
/// byte in both cases and only resolving line boundaries at hits. Equivalent
/// to running `find_match_position_case_insensitive` on every `lines()`
/// item, but does no per-line work on the (typically thousands of) lines
/// that do not match.
pub(super) fn ascii_ci_line_hits<'a>(content: &'a str, needle_lower: &str) -> Vec<LineHit<'a>> {
    let mut hits = Vec::new();
    let needle = needle_lower.as_bytes();
    let bytes = content.as_bytes();
    if needle.is_empty() || bytes.len() < needle.len() {
        return hits;
    }
    let first = needle[0];
    let first_upper = first.to_ascii_uppercase();
    let mut line_num = 0usize;
    let mut counted_upto = 0usize; // newlines before this offset are counted in line_num
    let mut skip_until = 0usize; // first occurrence per line only

    for pos in memchr::memchr2_iter(first, first_upper, bytes) {
        if pos < skip_until || pos + needle.len() > bytes.len() {
            continue;
        }
        let window = &bytes[pos..pos + needle.len()];
        if !window
            .iter()
            .zip(needle)
            .skip(1)
            .all(|(&h, &n)| h.to_ascii_lowercase() == n)
        {
            continue;
        }
        let line_start = memchr::memrchr(b'\n', &bytes[..pos]).map_or(0, |i| i + 1);
        let mut line_end = memchr::memchr(b'\n', &bytes[pos..]).map_or(bytes.len(), |i| pos + i);
        skip_until = line_end + 1;
        if line_end > line_start && bytes[line_end - 1] == b'\r' {
            line_end -= 1;
        }
        line_num += memchr::memchr_iter(b'\n', &bytes[counted_upto..line_start]).count();
        counted_upto = line_start;
        // Both bounds sit on newline bytes (or the buffer edges), which are
        // always char boundaries in valid UTF-8.
        let line = &content[line_start..line_end];
        // A needle containing `\n` matches across lines; the hit is reported
        // on the line where it starts, with the range clamped to that line.
        let end = (pos - line_start + needle.len()).min(line.len());
        hits.push(LineHit {
            line_num,
            line,
            start: pos - line_start,
            end,
        });
    }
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
/// - case-insensitive ASCII: `memchr2` on the first byte in both cases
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
        let (first, first_upper) = (nb[0], nb[0].to_ascii_uppercase());
        for pos in memchr::memchr2_iter(first, first_upper, bytes) {
            if pos < skip_until || pos + nb.len() > bytes.len() {
                continue;
            }
            if !bytes[pos..pos + nb.len()]
                .iter()
                .zip(nb)
                .skip(1)
                .all(|(&h, &n)| h.to_ascii_lowercase() == n)
            {
                continue;
            }
            push_hit(
                pos,
                nb.len(),
                &mut line_num,
                &mut counted,
                &mut skip_until,
                &mut hits,
            );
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
pub(super) fn strip_item_modifiers(mut s: &str) -> &str {
    loop {
        let before = s.len();
        for kw in [
            "pub ",
            "export ",
            "public ",
            "private ",
            "protected ",
            "static ",
            "async ",
            "unsafe ",
            "const ",
            "default ",
            "abstract ",
            "final ",
            "override ",
        ] {
            if let Some(rest) = s.strip_prefix(kw) {
                s = rest.trim_start();
            }
        }
        if let Some(rest) = s.strip_prefix("pub(") {
            if let Some(close) = rest.find(')') {
                s = rest[close + 1..].trim_start();
            }
        }
        if let Some(rest) = s.strip_prefix("extern \"") {
            if let Some(close) = rest.find('"') {
                s = rest[close + 1..].trim_start();
            }
        }
        if s.len() == before {
            return s;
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

    // Boost for exact case-sensitive matches (using the original un-lowered query)
    if line.contains(original_query) {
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
    let trimmed = line.trim_start();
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

/// Inline regex scoring function with pre-computed values
#[inline]
pub(super) fn calculate_score_regex_inline(
    line: &str,
    regex: &Regex,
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

    // Boost for matches at the start of the line
    let trimmed = line.trim_start();
    if let Some(m) = regex.find(trimmed) {
        if m.start() == 0 {
            score *= w.line_start;
        }
    }

    // Apply pre-computed dependency boost
    score * dependency_boost
}
