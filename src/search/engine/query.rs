//! Split out of the search engine module; see `engine/mod.rs`.

use super::*;
use crate::search::turns::Turns;
#[cfg(test)]
use crate::symbols::SymbolView;
use std::borrow::Cow;

impl SearchEngine {
    /// Get the metadata for a file
    #[inline]
    pub(super) fn get_file_metadata(&self, file_id: u32) -> &FileMetadata {
        static DEFAULT: std::sync::OnceLock<FileMetadata> = std::sync::OnceLock::new();
        self.file_metadata
            .get(file_id as usize)
            .unwrap_or_else(|| DEFAULT.get_or_init(FileMetadata::default))
    }

    /// Most documents read per parallel step of a scan (see
    /// `run_candidates`).
    const SCAN_CHUNK_MAX: usize = 4096;

    /// Search with configurable ranking mode.
    ///
    /// # Ranking Modes
    /// - `Auto` / `Fast`: reads candidate files best first by pre-computed
    ///   file scores until the match budget is spent, at most
    ///   `limits.max_files` of them
    /// - `Full`: the same order, never limited to `max_files`
    ///
    /// Returns (matches, ranking_info) where ranking_info contains metadata about the search.
    #[tracing::instrument(skip(self), fields(max_results, rank_mode = ?rank_mode))]
    pub fn search_ranked(
        &self,
        query: &str,
        max_results: usize,
        rank_mode: RankMode,
    ) -> (Vec<SearchMatch>, SearchRankingInfo) {
        // Empty / whitespace-only queries match nothing. Without this guard they
        // fall into the short-query branch, pull in ALL documents, and the empty
        // needle "matches" every line — a full-corpus scan returning garbage.
        if query.trim().is_empty() {
            return (Vec::new(), SearchRankingInfo::empty(rank_mode));
        }

        self.search_ranked_with_limits(query, SearchLimits::new(max_results), rank_mode)
    }

    /// [`Self::search_ranked`] with explicit limits (budget, deadline, offset).
    pub fn search_ranked_with_limits(
        &self,
        query: &str,
        limits: SearchLimits,
        rank_mode: RankMode,
    ) -> (Vec<SearchMatch>, SearchRankingInfo) {
        if query.trim().is_empty() {
            return (Vec::new(), SearchRankingInfo::empty(rank_mode));
        }
        let query_lower = fold_str(query).into_owned();
        let candidate_docs = self.text_candidates(&query_lower);
        self.run_text_query(query, &query_lower, &candidate_docs, limits, rank_mode)
    }

    /// Candidate documents for a plain-text query (folded here too, so a
    /// caller holding a lowercased string gets the index's spelling).
    /// 2-byte queries use sound prefix/suffix trigram union plus `short_docs`;
    /// 1-byte queries fall back to all documents.
    pub(super) fn text_candidates(&self, query_lower: &str) -> Cow<'_, roaring::RoaringBitmap> {
        let folded = fold_str(query_lower);
        if folded.len() >= 3 {
            Cow::Owned(self.trigram_index.search(&folded))
        } else if folded.len() == 2 {
            let b = folded.as_bytes();
            let mut docs = self.trigram_index.search_bigram(b[0], b[1]);
            if !self.short_docs.is_empty() {
                docs |= &self.short_docs;
            }
            Cow::Owned(docs)
        } else {
            self.trigram_index.all_documents()
        }
    }

    /// Shared body of the plain-text searches (with or without a path filter).
    pub(super) fn run_text_query(
        &self,
        query: &str,
        query_lower: &str,
        candidates: &roaring::RoaringBitmap,
        limits: SearchLimits,
        rank_mode: RankMode,
    ) -> (Vec<SearchMatch>, SearchRankingInfo) {
        let terms = TermSet::single(query, query_lower);
        self.run_terms(&terms, candidates, limits, rank_mode)
    }

    /// Symbol search opens at least this many files (the best by metadata)
    /// before line-level scoring; more when the page or offset is larger.
    const SYMBOL_PREFILTER_MIN_FILES: usize = 200;
    /// Phase-2 budget per selected file (the per-document cap is 100).
    const SYMBOL_MATCHES_PER_FILE_BUDGET: usize = 20;
    /// Phase-1 weight of a filename match in symbol search: far below any
    /// real symbol, so filename-only files never displace those.
    const FILENAME_ONLY_PREFILTER: f64 = 1e-3;
}

/// Symbol search builds a bitset of the matching interned names (one pass
/// over every name in the index) only once the files it reads hold at least
/// `1 / NAME_BITS_PER_SYMBOL` as many symbols as there are names: a name in
/// that pass costs about a quarter of checking one symbol of a file.
const NAME_BITS_PER_SYMBOL: usize = 4;

/// Does a regex match starting at `at` lie after the file's last line? The
/// end of a file that ends in a newline (or is empty) starts no line, but an
/// empty-matching pattern (`^$`, `x*`) still matches there; reporting it
/// invented a blank line past the end of every such file.
fn past_last_line(text: &str, at: usize) -> bool {
    at == text.len() && (text.is_empty() || text.ends_with('\n'))
}

/// The lines a document's matching symbols sit on, found in one pass that
/// stops at the last of them. `get(n)` returns what `content.lines().nth(n)`
/// would: a trailing `\r` is dropped only before a `\n`, and the end of a
/// file that ends in a newline starts no line.
struct SymbolLines<'a> {
    /// (0-based line number, line), sorted by line number.
    lines: Vec<(usize, &'a str)>,
}

impl<'a> SymbolLines<'a> {
    #[cfg(test)]
    fn new(content: &'a str, symbols: &[SymbolView<'_>]) -> Self {
        let mut wanted: Vec<usize> = symbols
            .iter()
            .filter(|s| s.symbol_type != SymbolType::FileName)
            .map(|s| s.line)
            .collect();
        wanted.sort_unstable();
        wanted.dedup();
        Self::from_sorted_lines(content, &wanted)
    }

    /// Resolve only the requested 0-based line numbers (must be sorted & unique)
    /// in a single pass stopping at the last requested line, skipping intervening
    /// newlines in 128-byte SIMD chunks.
    fn from_sorted_lines(content: &'a str, wanted: &[usize]) -> Self {
        let bytes = content.as_bytes();
        let mut lines = Vec::with_capacity(wanted.len());
        if wanted.is_empty() {
            return Self { lines };
        }
        let (mut line_no, mut start) = (0usize, 0usize);
        for &want in wanted {
            if want > line_no {
                let Some(next_start) = skip_newlines_fast(bytes, start, want - line_no) else {
                    return Self { lines };
                };
                start = next_start;
                line_no = want;
            }
            if start >= bytes.len() {
                break;
            }
            let line = match memchr::memchr(b'\n', &bytes[start..]) {
                Some(rel) => {
                    let nl = start + rel;
                    let line = &content[start..nl];
                    line_no += 1;
                    start = nl + 1;
                    line.strip_suffix('\r').unwrap_or(line)
                }
                None => {
                    let line = &content[start..];
                    line_no += 1;
                    start = bytes.len();
                    line
                }
            };
            lines.push((want, line));
        }
        Self { lines }
    }

    /// Resolve only the requested 0-based line numbers from raw (UTF-8 BOM
    /// stripped) bytes, validating UTF-8 only on those lines. Returns `None` if
    /// any target line is not valid UTF-8 or contains a NUL byte (e.g. UTF-16),
    /// signalling the caller to fall back to full transcoding.
    fn from_sorted_bytes_utf8(bytes: &'a [u8], wanted: &[usize]) -> Option<Self> {
        Self::from_sorted_bytes_utf8_prefix(bytes, wanted, true)
    }

    /// Like [`Self::from_sorted_bytes_utf8`], but when `is_complete` is `false`
    /// (prefix chunk of a larger file), returns `None` whenever any requested
    /// line lies beyond the chunk or lacks a terminating `\n`, signalling the
    /// caller to read the remainder of the file.
    fn from_sorted_bytes_utf8_prefix(
        bytes: &'a [u8],
        wanted: &[usize],
        is_complete: bool,
    ) -> Option<Self> {
        let mut lines = Vec::with_capacity(wanted.len());
        if wanted.is_empty() {
            return Some(Self { lines });
        }
        let (mut line_no, mut start) = (0usize, 0usize);
        for &want in wanted {
            if want > line_no {
                let Some(next_start) = skip_newlines_fast(bytes, start, want - line_no) else {
                    return if is_complete {
                        Some(Self { lines })
                    } else {
                        None
                    };
                };
                start = next_start;
                line_no = want;
            }
            if start >= bytes.len() {
                return if is_complete {
                    Some(Self { lines })
                } else {
                    None
                };
            }
            let raw = match memchr::memchr(b'\n', &bytes[start..]) {
                Some(rel) => {
                    let nl = start + rel;
                    let end = if nl > start && bytes[nl - 1] == b'\r' {
                        nl - 1
                    } else {
                        nl
                    };
                    let slice = &bytes[start..end];
                    line_no += 1;
                    start = nl + 1;
                    slice
                }
                None => {
                    if !is_complete {
                        return None;
                    }
                    let slice = &bytes[start..];
                    line_no += 1;
                    start = bytes.len();
                    slice
                }
            };
            let line = validate_line_utf8(raw)?.0;
            lines.push((want, line));
        }
        Some(Self { lines })
    }

    fn get(&self, line: usize) -> Option<&'a str> {
        self.lines
            .binary_search_by_key(&line, |&(n, _)| n)
            .ok()
            .map(|i| self.lines[i].1)
    }
}

/// Advance `skip` (`>= 1`) newlines starting at `bytes[start..]`, returning the
/// byte offset immediately after the `skip`-th `b'\n'` (or `None` if fewer than
/// `skip` newlines remain).
#[inline]
fn skip_newlines_fast(bytes: &[u8], start: usize, skip: usize) -> Option<usize> {
    if skip == 0 {
        return Some(start);
    }
    if skip == 1 {
        return memchr::memchr(b'\n', &bytes[start..]).map(|rel| start + rel + 1);
    }
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len().saturating_sub(start) >= 64 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 checked above; all loads stay within `bytes`.
            return unsafe { skip_newlines_avx2(bytes, start, skip) };
        }
    }
    skip_newlines_scalar(bytes, start, skip)
}

#[inline]
fn skip_newlines_scalar(bytes: &[u8], start: usize, mut skip: usize) -> Option<usize> {
    for rel in memchr::memchr_iter(b'\n', &bytes[start..]) {
        skip -= 1;
        if skip == 0 {
            return Some(start + rel + 1);
        }
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn skip_newlines_avx2(bytes: &[u8], start: usize, mut skip: usize) -> Option<usize> {
    use std::arch::x86_64::*;
    let nl = _mm256_set1_epi8(b'\n' as i8);
    let ptr = bytes.as_ptr();
    let len = bytes.len();
    let mut i = start;

    if skip >= 64 && i + 256 <= len {
        let zero = _mm256_setzero_si256();
        while skip >= 64 && i + 256 <= len {
            let mut acc = _mm256_setzero_si256();
            acc = _mm256_sub_epi8(
                acc,
                _mm256_cmpeq_epi8(_mm256_loadu_si256(ptr.add(i) as *const __m256i), nl),
            );
            acc = _mm256_sub_epi8(
                acc,
                _mm256_cmpeq_epi8(_mm256_loadu_si256(ptr.add(i + 32) as *const __m256i), nl),
            );
            acc = _mm256_sub_epi8(
                acc,
                _mm256_cmpeq_epi8(_mm256_loadu_si256(ptr.add(i + 64) as *const __m256i), nl),
            );
            acc = _mm256_sub_epi8(
                acc,
                _mm256_cmpeq_epi8(_mm256_loadu_si256(ptr.add(i + 96) as *const __m256i), nl),
            );
            acc = _mm256_sub_epi8(
                acc,
                _mm256_cmpeq_epi8(_mm256_loadu_si256(ptr.add(i + 128) as *const __m256i), nl),
            );
            acc = _mm256_sub_epi8(
                acc,
                _mm256_cmpeq_epi8(_mm256_loadu_si256(ptr.add(i + 160) as *const __m256i), nl),
            );
            acc = _mm256_sub_epi8(
                acc,
                _mm256_cmpeq_epi8(_mm256_loadu_si256(ptr.add(i + 192) as *const __m256i), nl),
            );
            acc = _mm256_sub_epi8(
                acc,
                _mm256_cmpeq_epi8(_mm256_loadu_si256(ptr.add(i + 224) as *const __m256i), nl),
            );
            let sad = _mm256_sad_epu8(acc, zero);
            let cnt = (_mm256_extract_epi64(sad, 0) as u64
                + _mm256_extract_epi64(sad, 1) as u64
                + _mm256_extract_epi64(sad, 2) as u64
                + _mm256_extract_epi64(sad, 3) as u64) as usize;
            if cnt < skip {
                skip -= cnt;
                i += 256;
            } else {
                break;
            }
        }
    }

    while i + 128 <= len {
        let m0 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(
            _mm256_loadu_si256(ptr.add(i) as *const __m256i),
            nl,
        )) as u32;
        let m1 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(
            _mm256_loadu_si256(ptr.add(i + 32) as *const __m256i),
            nl,
        )) as u32;
        let m2 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(
            _mm256_loadu_si256(ptr.add(i + 64) as *const __m256i),
            nl,
        )) as u32;
        let m3 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(
            _mm256_loadu_si256(ptr.add(i + 96) as *const __m256i),
            nl,
        )) as u32;
        let lo = (m0 as u64) | ((m1 as u64) << 32);
        let hi = (m2 as u64) | ((m3 as u64) << 32);
        let c_lo = lo.count_ones() as usize;
        let cnt = c_lo + hi.count_ones() as usize;
        if cnt < skip {
            skip -= cnt;
            i += 128;
        } else {
            let mut mask64 = if c_lo >= skip {
                lo
            } else {
                skip -= c_lo;
                i += 64;
                hi
            };
            for _ in 1..skip {
                mask64 &= mask64 - 1;
            }
            return Some(i + mask64.trailing_zeros() as usize + 1);
        }
    }

    while i + 32 <= len {
        let v = _mm256_loadu_si256(ptr.add(i) as *const __m256i);
        let mut mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, nl)) as u32;
        let cnt = mask.count_ones() as usize;
        if cnt < skip {
            skip -= cnt;
            i += 32;
        } else {
            // `skip >= 1` and `cnt >= skip`: clear the first `skip - 1` set bits.
            for _ in 1..skip {
                mask &= mask - 1;
            }
            return Some(i + mask.trailing_zeros() as usize + 1);
        }
    }
    skip_newlines_scalar(bytes, i, skip)
}

/// Candidate files best first (score descending, then id), sorted only as
/// far as [`Self::upto`] has asked: each call settles at least twice the
/// sorted prefix so far with one `select_nth_unstable`, then sorts just
/// that part. The prefix always equals the same prefix of a full sort.
struct LazyOrder {
    scored: Vec<(u32, f32)>,
    /// Candidates past this are never read (a file cap).
    len: usize,
    sorted: usize,
}

impl LazyOrder {
    /// The first sort settles at least this many: below it a full sort of
    /// the part is as cheap as selecting it.
    const MIN_STEP: usize = 1024;

    fn new(scored: Vec<(u32, f32)>, cap: usize) -> Self {
        let len = scored.len().min(cap);
        Self {
            scored,
            len,
            sorted: 0,
        }
    }

    /// Already in order (discovery order, no metadata yet).
    fn in_order(ids: Vec<u32>) -> Self {
        let len = ids.len();
        Self {
            scored: ids.into_iter().map(|id| (id, 0.0)).collect(),
            len,
            sorted: len,
        }
    }

    fn len(&self) -> usize {
        self.len
    }

    fn cmp(a: &(u32, f32), b: &(u32, f32)) -> std::cmp::Ordering {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    }

    /// The first `end` candidates in order.
    fn upto(&mut self, end: usize) -> &[(u32, f32)] {
        let end = end.min(self.len);
        if end > self.sorted {
            let target = end
                .max(self.sorted.saturating_mul(2))
                .max(faults::limit(Limit::OrderStep, Self::MIN_STEP))
                .min(self.len);
            let rest = &mut self.scored[self.sorted..];
            let take = target - self.sorted;
            if take < rest.len() {
                rest.select_nth_unstable_by(take - 1, Self::cmp);
            }
            rest[..take].sort_unstable_by(Self::cmp);
            self.sorted = target;
        }
        &self.scored[..end]
    }
}

impl SearchEngine {
    /// Run a plain-text search for `terms` over `candidates`.
    pub(super) fn run_terms(
        &self,
        terms: &TermSet,
        candidates: &roaring::RoaringBitmap,
        limits: SearchLimits,
        rank_mode: RankMode,
    ) -> (Vec<SearchMatch>, SearchRankingInfo) {
        let primary_lower = terms.term.1.as_str();
        let sym_ci =
            if !candidates.is_empty() && primary_lower.is_ascii() && !primary_lower.is_empty() {
                let ql_bytes = primary_lower.as_bytes();
                let all_ascii = self.symbol_cache.names_all_ascii();
                Some((
                    AsciiCiNeedle::new(ql_bytes),
                    !all_ascii && (ql_bytes.contains(&b's') || ql_bytes.contains(&b'k')),
                ))
            } else {
                None
            };
        let sym_ci_ref = sym_ci.as_ref().map(|(n, sk)| (n, *sk));
        self.run_candidates_ex(
            candidates,
            rank_mode,
            limits,
            true,
            |_, meta| meta.query_score(primary_lower),
            |doc_id, run| self.search_in_document_terms(doc_id, terms, sym_ci_ref, run),
        )
    }

    /// Search with the query syntax (`file:`, `lang:`, `case:`, `word:`;
    /// the rest of the query is one literal). `include_patterns` /
    /// `exclude_patterns` are merged with the globs from the query.
    pub fn search_parsed(
        &self,
        parsed: &ParsedQuery,
        include_patterns: &str,
        exclude_patterns: &str,
        limits: SearchLimits,
        rank_mode: RankMode,
    ) -> Result<(Vec<SearchMatch>, SearchRankingInfo)> {
        if parsed.text.trim().is_empty() {
            return Ok((Vec::new(), SearchRankingInfo::empty(rank_mode)));
        }
        let limits = self.limits_with_query_scope(parsed, limits)?;
        let path_filter = merged_path_filter(parsed, include_patterns, exclude_patterns)?;
        // The index is lowercased, so candidate selection is
        // case-insensitive even for a case-sensitive search; verification
        // does the exact comparison.
        let candidates = self.apply_path_filter(self.text_candidates(&parsed.text), &path_filter);
        let terms = TermSet::from_parsed(parsed);
        Ok(self.run_terms(&terms, &candidates, limits, rank_mode))
    }

    /// Whether a single live file passes `path_filter` (using precomputed
    /// `FileMetadata::qualified_path()` when available).
    #[inline]
    fn matches_path_filter(&self, doc_id: u32, path_filter: &PathFilter) -> bool {
        if path_filter.is_empty() {
            return true;
        }
        match self.file_metadata.get(doc_id as usize) {
            Some(meta) if meta.is_computed() => path_filter.matches(meta.qualified_path()),
            _ => self
                .file_store
                .get(doc_id)
                .map(|f| path_filter.matches(&self.root_qualified_path(&f.path)))
                .unwrap_or(false),
        }
    }

    /// Symbol search honouring the query's globs and matching options
    /// (case-sensitive compares names exactly; whole-word requires the name
    /// to equal the term).
    pub fn search_symbols_parsed(
        &self,
        parsed: &ParsedQuery,
        include_patterns: &str,
        exclude_patterns: &str,
        limits: SearchLimits,
    ) -> Result<(Vec<SearchMatch>, SearchRankingInfo)> {
        self.search_symbols_parsed_inner(parsed, include_patterns, exclude_patterns, limits, true)
    }

    fn search_symbols_parsed_inner(
        &self,
        parsed: &ParsedQuery,
        include_patterns: &str,
        exclude_patterns: &str,
        limits: SearchLimits,
        exact_total: bool,
    ) -> Result<(Vec<SearchMatch>, SearchRankingInfo)> {
        let query = parsed.primary();
        if query.trim().is_empty() {
            return Ok((Vec::new(), SearchRankingInfo::empty(RankMode::Full)));
        }
        let limits = self.limits_with_query_scope(parsed, limits)?;
        let path_filter = merged_path_filter(parsed, include_patterns, exclude_patterns)?;
        let query_lower = fold_str(query).into_owned();
        let opts = parsed.options;

        // Phase 1, no I/O: score every matching symbol from the cache alone
        // (name match quality, kind, file metadata) and keep the files
        // holding the best ones. Reading every file with a substring match
        // — thousands for a short name — burned the match budget on
        // `FieldInfo` and `Fieldset` before the file defining `Field` was
        // opened.
        let w = &RankingWeights::DEFAULT;
        let name_factor = |lower: &str| {
            if lower == query_lower {
                w.symbol_exact_name
            } else if lower.starts_with(&query_lower) {
                w.symbol_prefix_name
            } else {
                1.0
            }
        };
        let name_factor_raw = |raw: &str| -> f64 {
            if raw.is_ascii() && query_lower.is_ascii() {
                if raw.len() == query_lower.len() && raw.eq_ignore_ascii_case(&query_lower) {
                    w.symbol_exact_name
                } else if raw.len() > query_lower.len()
                    && raw.as_bytes()[..query_lower.len()]
                        .eq_ignore_ascii_case(query_lower.as_bytes())
                {
                    w.symbol_prefix_name
                } else {
                    1.0
                }
            } else {
                name_factor(&fold_str(raw))
            }
        };
        let kind_factor = |kind: &SymbolType| match kind {
            SymbolType::Variable | SymbolType::Constant => w.symbol_value_kind,
            // A file whose only match is its name is still a result (phase 2
            // reports it as a filename hit), but it is opened after files
            // defining a matching symbol.
            SymbolType::FileName => Self::FILENAME_ONLY_PREFILTER,
            _ => 1.0,
        };
        let score = |name_factor: f64, kind: f64, id: u32| {
            (name_factor * kind) as f32 * self.get_file_metadata(id).base_score.max(0.1)
        };
        let ql_bytes = query_lower.as_bytes();
        let oq_bytes = query.as_bytes();
        let query_is_ascii = query_lower.is_ascii() && !ql_bytes.is_empty();
        let query_has_sk = query_is_ascii && (ql_bytes.contains(&b's') || ql_bytes.contains(&b'k'));
        let ascii_needle = AsciiCiNeedle::new(ql_bytes);
        let name_matches = |name: &str| -> bool {
            match (opts.case_sensitive, opts.whole_word) {
                (true, true) => name == query,
                (true, false) => contains_bytes_fast(name.as_bytes(), oq_bytes),
                (false, true) => {
                    name.eq_ignore_ascii_case(query) || *fold_str(name) == *query_lower
                }
                (false, false) => {
                    if query_is_ascii && (!query_has_sk || name.is_ascii()) {
                        ascii_needle.contains_bytes(name.as_bytes())
                    } else {
                        contains_case_insensitive(name, &query_lower)
                    }
                }
            }
        };
        // Symbol by symbol: files the name dictionary does not describe, and
        // every case-sensitive search (the dictionary holds folded names).
        // Returns `(phase1_score, file_id, max_non_fn_name_x_kind, has_filename_hit)`.
        let score_file = |id: u32| -> Option<(f32, u32, f32, bool)> {
            let syms = self.symbol_cache.get(id)?;
            let mut best: Option<f32> = None;
            let mut max_non_fn_nk = 0.0f32;
            let mut has_fn = false;
            for s in syms.packed() {
                let name = syms.name(s.name);
                if name_matches(name) {
                    let kind = SymbolType::from_index(s.kind());
                    let nf = name_factor_raw(name);
                    let kf = kind_factor(&kind);
                    if kind == SymbolType::FileName {
                        has_fn = true;
                    } else {
                        max_non_fn_nk = max_non_fn_nk.max((nf * kf) as f32);
                    }
                    let v = score(nf, kf, id);
                    best = Some(best.map_or(v, |a| a.max(v)));
                }
            }
            best.map(|b| (b, id, max_non_fn_nk, has_fn))
        };
        let num_files = self.symbol_cache.len();
        let hits = self.symbol_names.matching_names(&query_lower);
        let mut scored: Vec<(f32, u32, f32, bool)> = match hits {
            // Case-insensitive: the name dictionary already indexes every
            // folded symbol name, so we skip the trigram index completely and
            // only check liveness, scope and path filter on matching files.
            Some(hits) if !opts.case_sensitive => {
                let unindexed = self.symbol_names.unindexed(num_files);
                let has_unindexed = !unindexed.is_empty();
                let has_filter = !path_filter.is_empty();
                let has_scope = limits.scope.is_some();
                let simple_eligible = !has_unindexed && !has_filter && !has_scope;
                let is_eligible = |id: u32| -> bool {
                    self.file_store.is_live(id)
                        && limits.scope.as_ref().is_none_or(|s| s.allows(id))
                        && (!has_filter || self.matches_path_filter(id, &path_filter))
                };
                let mut scored: Vec<(f32, u32, f32, bool)> = if hits.len() == 1 {
                    let hit = &hits[0];
                    if opts.whole_word && hit.name != query_lower {
                        Vec::new()
                    } else {
                        let factor = name_factor(hit.name);
                        let mut out = Vec::with_capacity(hit.files.len());
                        for (&id, &kinds) in hit.files.iter().zip(hit.kinds) {
                            let ok = if simple_eligible {
                                self.file_store.is_live(id)
                            } else {
                                !(has_unindexed && unindexed.contains(id)) && is_eligible(id)
                            };
                            if !ok {
                                continue;
                            }
                            let non_fn_kf = if kinds & symbol_names::KIND_OTHER != 0 {
                                1.0
                            } else if kinds & symbol_names::KIND_VALUE != 0 {
                                w.symbol_value_kind
                            } else {
                                0.0
                            };
                            let has_fn = (kinds & symbol_names::KIND_FILE_NAME) != 0;
                            let phase1_kf = if non_fn_kf > 0.0 {
                                non_fn_kf
                            } else {
                                Self::FILENAME_ONLY_PREFILTER
                            };
                            let nk = (factor * non_fn_kf) as f32;
                            let v = score(factor, phase1_kf, id);
                            out.push((v, id, nk, has_fn));
                        }
                        out
                    }
                } else {
                    // `(phase1_score, max_non_fn_name_x_kind, has_filename_hit)`
                    let est_files = hits
                        .iter()
                        .filter(|h| !opts.whole_word || h.name == query_lower)
                        .map(|h| h.files.len())
                        .sum::<usize>()
                        .min(num_files);
                    let mut best: FxHashMap<u32, (f32, f32, bool)> =
                        FxHashMap::with_capacity_and_hasher(est_files, Default::default());
                    for hit in hits {
                        if opts.whole_word && hit.name != query_lower {
                            continue;
                        }
                        let factor = name_factor(hit.name);
                        for (&id, &kinds) in hit.files.iter().zip(hit.kinds) {
                            let ok = if simple_eligible {
                                self.file_store.is_live(id)
                            } else {
                                !(has_unindexed && unindexed.contains(id)) && is_eligible(id)
                            };
                            if !ok {
                                continue;
                            }
                            let non_fn_kf = if kinds & symbol_names::KIND_OTHER != 0 {
                                1.0
                            } else if kinds & symbol_names::KIND_VALUE != 0 {
                                w.symbol_value_kind
                            } else {
                                0.0
                            };
                            let has_fn = (kinds & symbol_names::KIND_FILE_NAME) != 0;
                            let phase1_kf = if non_fn_kf > 0.0 {
                                non_fn_kf
                            } else {
                                Self::FILENAME_ONLY_PREFILTER
                            };
                            let nk = (factor * non_fn_kf) as f32;
                            let v = score(factor, phase1_kf, id);
                            best.entry(id)
                                .and_modify(|e| {
                                    e.0 = e.0.max(v);
                                    e.1 = e.1.max(nk);
                                    e.2 |= has_fn;
                                })
                                .or_insert((v, nk, has_fn));
                        }
                    }
                    best.into_iter()
                        .map(|(id, (v, nk, has_fn))| (v, id, nk, has_fn))
                        .collect()
                };
                if has_unindexed {
                    scored.extend(
                        unindexed
                            .iter()
                            .filter(|&id| is_eligible(id))
                            .filter_map(score_file),
                    );
                }
                scored
            }
            // Case-sensitive: the dictionary narrows the files to test.
            Some(_) => {
                let defining = self
                    .symbol_names
                    .files_matching(&query_lower, num_files)
                    .expect("matching_names returned names");
                defining
                    .iter()
                    .filter(|&id| {
                        self.file_store.is_live(id)
                            && limits.scope.as_ref().is_none_or(|s| s.allows(id))
                            && self.matches_path_filter(id, &path_filter)
                    })
                    .filter_map(score_file)
                    .collect()
            }
            None => {
                let mut candidates =
                    self.apply_path_filter(self.text_candidates(&query_lower), &path_filter);
                if let Some(scope) = &limits.scope {
                    candidates = Cow::Owned(scope.restrict(&candidates));
                }
                candidates.iter().filter_map(score_file).collect()
            }
        };
        // The best files by default; an explicit file limit (the web UI's
        // SEARCH ALL FILES, MCP's `max_files`) widens it, and full ranking
        // reads them all.
        let mut keep = (limits.offset.saturating_add(limits.max_results))
            .saturating_mul(8)
            .max(Self::SYMBOL_PREFILTER_MIN_FILES);
        if limits.every_file {
            keep = usize::MAX;
        } else if limits.max_files != usize::MAX {
            keep = keep.max(limits.max_files);
        }
        // What could have been read: the files holding a matching symbol.
        let total_candidates = scored.len();
        let need = limits.offset.saturating_add(limits.max_results);
        let file_capped = scored.len() > keep;

        // Only sort/partition `scored` when FileCap needs to select the top `keep`
        // files (ties break by path so selection is deterministic across machines).
        if file_capped {
            scored.select_nth_unstable_by(keep - 1, |a, b| {
                b.0.partial_cmp(&a.0)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| {
                        self.get_file_metadata(a.1)
                            .qualified_bytes()
                            .cmp(self.get_file_metadata(b.1).qualified_bytes())
                    })
                    .then_with(|| a.1.cmp(&b.1))
            });
        }

        let selected_count = scored.len().min(keep);

        // When exact `total_matches` is not needed (either FileCap already
        // truncated the candidate set, or the caller discards `SearchRankingInfo`),
        // sort the selected files by an exact O(1) Phase-2 score upper bound
        // computed directly from Phase-1 name/kind factors + file metadata (no
        // I/O and no per-file `symbols.packed()` scan) and stop opening lower-bound
        // files as soon as `>= need` hits are strictly above every unopened file's
        // upper bound — producing bit-for-bit identical top results while opening
        // far fewer files.
        if (file_capped || !exact_total) && need > 0 {
            let pub_min_len = if query_lower.len() > 7
                || (!"public ".contains(&query_lower) && !"export ".contains(&query_lower))
            {
                query_lower.len() + 4
            } else {
                query_lower.len().max(4)
            };
            let max_len_and_pub = (w.public_definition * w.line_length_factor(pub_min_len))
                .max(w.line_length_factor(query_lower.len()));
            let max_non_fn_base =
                w.exact_case * w.symbol_definition * w.line_start * w.whole_word * max_len_and_pub;
            let boost = |id: u32| limits.scope.as_ref().map_or(1.0, |s| s.boost(id));
            let mut upper_ranked: Vec<(f64, u32)> = scored[..selected_count]
                .iter()
                .map(|&(_, id, max_non_fn_nk, has_fn)| {
                    let dep_boost = w.dependency_boost(self.dependency_index.get_import_count(id));
                    let (is_src_lib, is_test_path) = match self.file_metadata.get(id as usize) {
                        Some(m) if m.is_computed() => (m.is_src_lib, m.is_test_path),
                        _ => self
                            .file_store
                            .get(id)
                            .map_or((false, false), |f| self.path_signals_for(id, &f.path)),
                    };
                    let path_factor = (if is_test_path { w.test_path } else { 1.0 })
                        * (if is_src_lib { w.src_lib_dir } else { 1.0 });
                    let mut doc_upper =
                        max_non_fn_base * path_factor * dep_boost * f64::from(max_non_fn_nk);
                    if has_fn {
                        doc_upper = doc_upper.max(w.filename_hit * dep_boost);
                    }
                    // Tiny safety margin for floating-point multiplication order.
                    (doc_upper * boost(id) * (1.0 + 1e-9), id)
                })
                .collect();
            upper_ranked.sort_unstable_by(|a, b| {
                b.0.partial_cmp(&a.0)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.1.cmp(&b.1))
            });

            let phase2 = limits.clone().with_match_budget(
                limits
                    .match_budget
                    .max(selected_count * Self::SYMBOL_MATCHES_PER_FILE_BUDGET),
            );
            let base_cap = phase2.doc_cap();
            let mut budget = phase2.match_budget;
            let mut budget_cut = false;
            let mut hit_limits = std::collections::BTreeSet::new();
            if file_capped {
                hit_limits.insert(SearchLimit::FileCap);
            }
            let mut file_groups: Vec<(u32, DocHits, bool)> = Vec::new();
            let mut best_scores: Vec<(f64, usize)> = Vec::new();
            let mut batch_size = (rayon::current_num_threads().max(1) * 4).clamp(8, 16);
            let mut idx = 0usize;
            // Build the symbol-name bitset only once the files already opened
            // held a quarter as many symbols as the name pool has names: the
            // bitset is one pass over every interned name in the index, which
            // costs about a quarter as much per name as checking a file's
            // symbols one by one. Before that point direct checks are
            // cheaper. (At 302,000 files the pool holds millions of names:
            // building it on every search made symbol search ~60% slower;
            // [`NAME_BITS_PER_SYMBOL`] 1, 4 and 16 were measured there and on
            // tokio + Django, and 4 was within noise of the best on both.)
            let mut name_bits: Option<Option<Vec<u64>>> = None;
            let name_count = self.symbol_cache.name_count();
            let mut scanned_syms = 0usize;
            let hoisted_needle =
                (!opts.case_sensitive && !opts.whole_word && query_lower.is_ascii())
                    .then(|| AsciiCiNeedle::new(query_lower.as_bytes()));

            let mut turns = Turns::new();
            'prune: while idx < upper_ranked.len() {
                if name_bits.is_none()
                    && scanned_syms * NAME_BITS_PER_SYMBOL >= name_count
                    && upper_ranked.len() - idx >= 64
                {
                    name_bits = Some(self.symbol_cache.matching_name_bits(
                        query,
                        &query_lower,
                        opts.case_sensitive,
                        opts.whole_word,
                    ));
                }
                let name_bits_ref = name_bits.as_ref().and_then(|o| o.as_deref());
                let chunk_cap = base_cap.min(budget.saturating_add(1));
                let doc_run = QueryRun::new(
                    &phase2
                        .clone()
                        .with_match_budget(usize::MAX)
                        .with_per_doc_cap(chunk_cap),
                );
                if doc_run.exhausted() {
                    hit_limits.insert(SearchLimit::Deadline);
                    break;
                }
                let end = (idx + batch_size).min(upper_ranked.len());
                if name_bits.is_none() {
                    scanned_syms += upper_ranked[idx..end]
                        .iter()
                        .map(|&(_, id)| self.symbol_cache.count(id))
                        .sum::<usize>();
                }
                let step = || {
                    upper_ranked[idx..end]
                        .par_iter()
                        .map(|&(_, doc_id)| {
                            if doc_run.exhausted() {
                                return (doc_id, None);
                            }
                            (
                                doc_id,
                                self.search_symbols_in_document_with_filter(
                                    doc_id,
                                    query,
                                    &query_lower,
                                    opts,
                                    name_bits_ref,
                                    hoisted_needle.as_ref(),
                                    &doc_run,
                                ),
                            )
                        })
                        .collect()
                };
                let per: Vec<(u32, Option<DocHits>)> = turns.step(step);
                let stopped = doc_run.stopped_by();
                if stopped & QueryRun::DEADLINE != 0 {
                    hit_limits.insert(SearchLimit::Deadline);
                }
                if stopped & QueryRun::CAP != 0 && base_cap <= budget {
                    hit_limits.insert(SearchLimit::PerFileCap);
                }
                if stopped & QueryRun::BUDGET != 0 {
                    hit_limits.insert(SearchLimit::MatchBudget);
                }
                for (doc_id, maybe_hits) in per {
                    let Some(mut doc) = maybe_hits else {
                        continue;
                    };
                    let b = boost(doc_id);
                    if b != 1.0 {
                        for m in &mut doc.hits {
                            m.score *= b;
                        }
                    }
                    let capped = doc.len() >= chunk_cap || doc.len() > budget;
                    if doc.len() > budget {
                        sort_doc_hits(&mut doc.hits);
                        doc.truncate(budget);
                        let best = doc
                            .hits
                            .iter()
                            .map(|m| m.score)
                            .fold(f64::NEG_INFINITY, f64::max);
                        best_scores.push((best, doc.len()));
                        file_groups.push((doc_id, doc, true));
                        budget_cut = true;
                        break 'prune;
                    }
                    budget -= doc.len();
                    let best = doc
                        .hits
                        .iter()
                        .map(|m| m.score)
                        .fold(f64::NEG_INFINITY, f64::max);
                    best_scores.push((best, doc.len()));
                    file_groups.push((doc_id, doc, capped));
                }
                idx = end;
                if idx < upper_ranked.len() {
                    let next_upper = upper_ranked[idx].0;
                    let (certified_files, certified) = best_scores
                        .iter()
                        .filter(|&&(best, _)| best > next_upper)
                        .fold((0, 0), |(files, hits), &(_, cnt)| (files + 1, hits + cnt));
                    if certified >= need && certified_files >= limits.hit_files {
                        break;
                    }
                }
                batch_size = (batch_size * 2).min(256);
            }
            if budget_cut {
                hit_limits.insert(SearchLimit::MatchBudget);
            }
            let (matches, hit_files) = self.sort_and_page(file_groups, &limits);
            return Ok((
                matches,
                SearchRankingInfo {
                    mode: RankMode::Full,
                    total_candidates,
                    candidates_searched: selected_count,
                    truncated_by_budget: file_capped || budget_cut,
                    total_matches: None,
                    limits_hit: hit_limits.into_iter().collect(),
                    hit_files,
                },
            ));
        }

        let name_bits = if selected_count >= 48 {
            let total_syms: usize = scored[..selected_count]
                .iter()
                .map(|&(_, id, _, _)| self.symbol_cache.of(id).packed().len())
                .sum();
            // One pass over the whole name pool pays only when the files
            // read hold enough symbols (see `NAME_BITS_PER_SYMBOL`).
            if total_syms >= 4096
                && total_syms * NAME_BITS_PER_SYMBOL >= self.symbol_cache.name_count()
            {
                self.symbol_cache.matching_name_bits(
                    query,
                    &query_lower,
                    opts.case_sensitive,
                    opts.whole_word,
                )
            } else {
                None
            }
        } else {
            None
        };
        let name_bits_ref = name_bits.as_deref();
        let hoisted_needle = (name_bits_ref.is_none()
            && !opts.case_sensitive
            && !opts.whole_word
            && query_lower.is_ascii())
        .then(|| AsciiCiNeedle::new(query_lower.as_bytes()));

        let selected: roaring::RoaringBitmap =
            scored.iter().take(keep).map(|&(_, id, _, _)| id).collect();

        // Phase 2: read only the selected files and score their lines. The
        // file set is already bounded, so the budget is sized to cover every
        // symbol in it rather than letting the scan order decide which of
        // the selected files get read.
        let phase2 = limits.clone().with_match_budget(
            limits
                .match_budget
                .max(selected.len() as usize * Self::SYMBOL_MATCHES_PER_FILE_BUDGET),
        );
        let (matches, mut info) = self.run_candidates(
            &selected,
            RankMode::Full,
            phase2,
            |_, meta| meta.base_score,
            |doc_id, run| {
                self.search_symbols_in_document_with_filter(
                    doc_id,
                    query,
                    &query_lower,
                    opts,
                    name_bits_ref,
                    hoisted_needle.as_ref(),
                    run,
                )
            },
        );
        info.total_candidates = total_candidates;
        // Files holding a matching symbol beyond the ones read were never
        // opened: say so, rather than report a total that looks complete.
        // The total is then unknown: those files may hold more.
        info.candidates_searched = selected.len() as usize;
        if scored.len() > selected.len() as usize {
            if !info.limits_hit.contains(&SearchLimit::FileCap) {
                info.limits_hit.push(SearchLimit::FileCap);
                info.limits_hit.sort();
            }
            info.total_matches = None;
            info.truncated_by_budget = true;
        }
        Ok((matches, info))
    }

    /// The one place every search goes through: orders the candidates best
    /// first, runs `per_doc` in parallel under the budget/deadline, then
    /// orders and pages the results deterministically.
    ///
    /// `fast_score` ranks candidate files by metadata alone (no I/O). Every
    /// mode reads files in that order, so when the budget stops the scan,
    /// the hits ranked are those of the best-looking files rather than of
    /// the first folders discovered (measured on a 372k-file corpus: 81%
    /// against 31% of the exhaustive top 50 at the same budget). Fast and
    /// auto ranking also stop after `limits.max_files` files when one is
    /// set.
    pub(super) fn run_candidates<S, F>(
        &self,
        candidates: &roaring::RoaringBitmap,
        rank_mode: RankMode,
        limits: SearchLimits,
        fast_score: S,
        per_doc: F,
    ) -> (Vec<SearchMatch>, SearchRankingInfo)
    where
        S: Fn(u32, &FileMetadata) -> f32 + Sync,
        F: Fn(u32, &QueryRun) -> Option<DocHits> + Sync,
    {
        self.run_candidates_ex(candidates, rank_mode, limits, false, fast_score, per_doc)
    }

    pub(super) fn run_candidates_ex<S, F>(
        &self,
        candidates: &roaring::RoaringBitmap,
        rank_mode: RankMode,
        limits: SearchLimits,
        parallel_score: bool,
        fast_score: S,
        per_doc: F,
    ) -> (Vec<SearchMatch>, SearchRankingInfo)
    where
        S: Fn(u32, &FileMetadata) -> f32 + Sync,
        F: Fn(u32, &QueryRun) -> Option<DocHits> + Sync,
    {
        let scoped;
        let candidates = match &limits.scope {
            Some(scope) => {
                scoped = scope.restrict(candidates);
                &scoped
            }
            None => candidates,
        };
        let boost = |id: u32| limits.scope.as_ref().map_or(1.0, |s| s.boost(id));
        let total_candidates = candidates.len() as usize;
        let use_fast = match rank_mode {
            RankMode::Fast | RankMode::Auto => true,
            RankMode::Full => false,
        };
        let effective_mode = if use_fast {
            RankMode::Fast
        } else {
            RankMode::Full
        };
        let file_cap = if use_fast {
            limits.max_files
        } else {
            usize::MAX
        };

        // Order by file metadata (no reads); fast ranking opens at most the
        // top `max_files`. The order is settled only as far as the scan
        // reads: sorting every candidate took 31 ms of a 112 ms full-scan
        // regex at 302,000 files, and the budget usually stops the scan a
        // few thousand files in.
        let mut turns = Turns::new();
        let mut doc_ids = if !self.file_metadata.is_empty() {
            let scored: Vec<(u32, f32)> =
                if parallel_score && total_candidates >= 32_768 && rayon::current_num_threads() > 1
                {
                    let mut ids = Vec::with_capacity(total_candidates);
                    ids.extend(candidates.iter());
                    let has_scope = limits.scope.is_some();
                    turns.step(|| {
                        ids.par_iter()
                            .map(|&id| {
                                let s = fast_score(id, self.get_file_metadata(id));
                                let score = if has_scope { s * boost(id) as f32 } else { s };
                                (id, score)
                            })
                            .collect()
                    })
                } else {
                    let mut scored = Vec::with_capacity(total_candidates);
                    if limits.scope.is_some() {
                        for id in candidates.iter() {
                            let score = fast_score(id, self.get_file_metadata(id));
                            scored.push((id, score * boost(id) as f32));
                        }
                    } else {
                        for id in candidates.iter() {
                            let score = fast_score(id, self.get_file_metadata(id));
                            scored.push((id, score));
                        }
                    }
                    scored
                };
            LazyOrder::new(scored, file_cap)
        } else {
            // No metadata yet (freshly loaded index): discovery order.
            LazyOrder::in_order(candidates.iter().take(file_cap).collect())
        };
        let candidates_searched = doc_ids.len();

        // Deterministic scan: documents are read in parallel in chunks, but
        // their hits are taken in candidate order, so the match budget always
        // keeps the same prefix of documents. Hits stay grouped per file so
        // `sort_and_page` needs no `FxHashMap` and `file_path` is only
        // materialized for the returned page.
        let base_cap = limits.doc_cap();
        let mut budget = limits.match_budget;
        let mut budget_cut = false;
        let mut hit = std::collections::BTreeSet::new();
        if use_fast && candidates_searched < total_candidates {
            hit.insert(SearchLimit::FileCap);
        }
        // `(file_id, hits, capped)`
        let mut file_groups: Vec<(u32, DocHits, bool)> = Vec::new();
        let mut found = 0usize;
        let threads = rayon::current_num_threads().max(1);
        // Any prefix of `budget / base_cap` documents can emit at most `budget`
        // hits total, so starting at that width skips tiny initial Rayon barriers
        // without ever scanning past the match budget.
        let chunk_max = faults::limit(Limit::ScanChunk, Self::SCAN_CHUNK_MAX);
        let threads = threads.min(chunk_max.max(1));
        let safe_initial = (budget / base_cap.max(1)).clamp(threads, chunk_max.max(1));
        let (mut i, mut chunk) = (0usize, safe_initial);
        let (mut docs_read, mut hits_seen) = (0usize, 0usize);
        'scan: while i < doc_ids.len() {
            // No document in this chunk can usefully emit more than the
            // budget left at its start (plus one, to learn that it had
            // more); fixed per chunk, so it is deterministic.
            let chunk_cap = base_cap.min(budget.saturating_add(1));
            let doc_run = QueryRun::new(
                &limits
                    .clone()
                    .with_match_budget(usize::MAX)
                    .with_per_doc_cap(chunk_cap),
            );
            if doc_run.exhausted() {
                hit.insert(SearchLimit::Deadline);
                break;
            }
            let end = (i + chunk).min(doc_ids.len());
            let per: Vec<(u32, Option<DocHits>)> = if end - i <= 1 {
                let doc_id = doc_ids.upto(end)[i].0;
                vec![(doc_id, per_doc(doc_id, &doc_run))]
            } else {
                let slice = &doc_ids.upto(end)[i..end];
                turns.step(|| {
                    slice
                        .par_iter()
                        .map(|&(doc_id, _)| {
                            if doc_run.exhausted() {
                                return (doc_id, None);
                            }
                            (doc_id, per_doc(doc_id, &doc_run))
                        })
                        .collect()
                })
            };
            let stopped = doc_run.stopped_by();
            if stopped & QueryRun::DEADLINE != 0 {
                hit.insert(SearchLimit::Deadline);
            }
            // A file stopped at a cap below the per-file cap was cut by the
            // budget, which `budget_cut` reports below.
            if stopped & QueryRun::CAP != 0 && base_cap <= budget {
                hit.insert(SearchLimit::PerFileCap);
            }
            if stopped & QueryRun::BUDGET != 0 {
                hit.insert(SearchLimit::MatchBudget);
            }
            docs_read += end - i;
            for (doc_id, maybe_hits) in per {
                let Some(mut doc) = maybe_hits else {
                    continue;
                };
                let capped = doc.len() >= chunk_cap || doc.len() > budget;
                if doc.len() > budget {
                    // The file's best hits, not its first ones.
                    sort_doc_hits(&mut doc.hits);
                    doc.truncate(budget);
                    found += doc.len();
                    file_groups.push((doc_id, doc, true));
                    budget_cut = true;
                    break 'scan;
                }
                budget -= doc.len();
                hits_seen += doc.len();
                found += doc.len();
                file_groups.push((doc_id, doc, capped));
            }
            i = end;
            // Size the next step to what should fill the remaining budget at
            // the hit rate so far (hits past the budget are work thrown
            // away), at most double the last step (an early low hit rate
            // must not read thousands of files the budget never needed),
            // at least one document per thread.
            let grow = chunk.saturating_mul(2);
            let wanted = budget
                .saturating_mul(docs_read)
                .checked_div(hits_seen)
                .map_or(grow, |n| n.saturating_add(1).min(grow));
            chunk = wanted.clamp(threads, chunk_max.max(1));
        }
        if limits.scope.is_some() {
            for (doc_id, doc, _) in &mut file_groups {
                let b = boost(*doc_id);
                if b != 1.0 {
                    for m in doc.hits.iter_mut() {
                        m.score *= b;
                    }
                }
            }
        }
        let (matches, hit_files) = self.sort_and_page(file_groups, &limits);

        if budget_cut {
            hit.insert(SearchLimit::MatchBudget);
        }
        // The file cap leaves the total exact for the files that were
        // opened; every other limit makes it unknown.
        let truncated = hit.iter().any(|l| *l != SearchLimit::FileCap);
        (
            matches,
            SearchRankingInfo {
                mode: effective_mode,
                total_candidates,
                candidates_searched,
                truncated_by_budget: truncated,
                total_matches: if truncated { None } else { Some(found) },
                limits_hit: hit.into_iter().collect(),
                hit_files,
            },
        )
    }

    /// Borrowed display path for `file_id` (zero-allocation when finalized).
    #[inline]
    fn display_path_cow(&self, file_id: u32) -> Cow<'_, str> {
        match self.file_metadata.get(file_id as usize) {
            Some(m) if m.is_computed() => Cow::Borrowed(m.shown_path()),
            _ => match self.file_store.get(file_id) {
                Some(f) => Cow::Owned(self.make_display_path(&f.path)),
                None => Cow::Borrowed(""),
            },
        }
    }

    /// Deterministic ordering and paging by `offset`/`max_results`.
    ///
    /// Plain rank order, with each file's hits kept together: files in the
    /// order of their best hit, and within a file every hit by score. No hit
    /// waits behind other files' hits. Ties break on the display path then
    /// line, so page N+1 never repeats or skips a result from page N.
    ///
    /// Every hit on the page carries how many hits its file has in the whole
    /// result (`file_hits`), so a file cut at a page boundary does not read
    /// as a file with only the hits shown. The second value lists the first
    /// `limits.hit_files` files in the same order, when asked for.
    pub(super) fn sort_and_page(
        &self,
        file_groups: Vec<(u32, DocHits, bool)>,
        limits: &SearchLimits,
    ) -> (Vec<SearchMatch>, Option<HitFiles>) {
        // Each file's place is where its best hit ranks; its other hits
        // follow it, still in score order. Only the files that reach the
        // returned page have their hits sorted and `SearchMatch` materialized.
        let mut ranked: Vec<(f64, usize, u32, DocHits, bool)> = file_groups
            .into_iter()
            .filter_map(|(file_id, doc, capped)| {
                let mut best_score = f64::NEG_INFINITY;
                let mut best_line = usize::MAX;
                for m in &doc.hits {
                    if m.score > best_score || (m.score == best_score && m.line_number < best_line)
                    {
                        best_score = m.score;
                        best_line = m.line_number;
                    }
                }
                if doc.is_empty() {
                    return None;
                }
                Some((best_score, best_line, file_id, doc, capped))
            })
            .collect();

        let start = limits.offset;
        let end = start.saturating_add(limits.max_results);
        let total_files = ranked.len();
        if end == 0 || ranked.is_empty() {
            return (Vec::new(), (limits.hit_files > 0).then(HitFiles::default));
        }

        // Ties break on the display path, then line, then file id. Display
        // paths are looked up lazily only when two files tie on best_score.
        let cmp = |a: &(f64, usize, u32, DocHits, bool), b: &(f64, usize, u32, DocHits, bool)| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    self.display_path_cow(a.2)
                        .as_ref()
                        .cmp(self.display_path_cow(b.2).as_ref())
                })
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        };

        // Every entry in `ranked` has >= 1 hit, so at most the top `end` files
        // can ever contribute a hit to `0..end`. Partition in O(N) and sort
        // only those top `end` files instead of sorting thousands of files
        // (or as many as the file list wants, if that is more).
        let keep = end.max(limits.hit_files);
        if ranked.len() > keep {
            ranked.select_nth_unstable_by(keep - 1, cmp);
            ranked.truncate(keep);
        }
        ranked.sort_unstable_by(cmp);
        let hit_files = (limits.hit_files > 0).then(|| HitFiles {
            files: ranked
                .iter()
                .take(limits.hit_files)
                .map(|(_, _, file_id, doc, capped)| HitFile {
                    file_path: self.display_path_cow(*file_id).into_owned(),
                    hits: doc.len() as u32,
                    capped: *capped,
                })
                .collect(),
            total: total_files,
        });

        let mut page: Vec<SearchMatch> = Vec::with_capacity(limits.max_results.min(64));
        let mut pos = 0usize;
        for (_, _, file_id, mut doc, capped) in ranked {
            if pos >= end {
                break;
            }
            let file_hits = doc.len();
            if pos + file_hits <= start {
                pos += file_hits;
                continue;
            }
            sort_doc_hits(&mut doc.hits);
            let path = self.display_path_cow(file_id);
            let path_str = path.as_ref();
            for raw in doc.hits {
                if pos >= end {
                    break;
                }
                if pos >= start {
                    page.push(raw.into_search_match(
                        &doc.text,
                        file_id,
                        path_str.to_string(),
                        file_hits as u32,
                        capped,
                    ));
                }
                pos += 1;
            }
        }
        (page, hit_files)
    }

    /// Search for a query using parallel processing (uses Auto ranking mode).
    /// For explicit control over ranking, use `search_ranked()`.
    #[tracing::instrument(skip(self))]
    pub fn search(&self, query: &str, max_results: usize) -> Vec<SearchMatch> {
        let (matches, _info) = self.search_ranked(query, max_results, RankMode::Auto);
        matches
    }

    /// Search with path filtering using include/exclude glob patterns.
    ///
    /// This extends the basic search with additional path-based filtering:
    /// 1. Trigram index narrows candidates based on query content
    /// 2. Path filter further narrows based on file paths
    /// 3. Uses fast or full ranking based on candidate count
    ///
    /// # Arguments
    /// * `query` - The search query string
    /// * `include_patterns` - Semicolon-delimited glob patterns to include
    /// * `exclude_patterns` - Semicolon-delimited glob patterns to exclude
    /// * `max_results` - Maximum number of results to return
    #[tracing::instrument(skip(self))]
    pub fn search_with_filter(
        &self,
        query: &str,
        include_patterns: &str,
        exclude_patterns: &str,
        max_results: usize,
    ) -> Result<Vec<SearchMatch>> {
        let (matches, _) = self.search_with_filter_ranked(
            query,
            include_patterns,
            exclude_patterns,
            max_results,
            RankMode::Auto,
        )?;
        Ok(matches)
    }

    /// Search with path filtering and explicit ranking mode control.
    #[tracing::instrument(skip(self), fields(rank_mode = ?rank_mode))]
    pub fn search_with_filter_ranked(
        &self,
        query: &str,
        include_patterns: &str,
        exclude_patterns: &str,
        max_results: usize,
        rank_mode: RankMode,
    ) -> Result<(Vec<SearchMatch>, SearchRankingInfo)> {
        // Empty / whitespace-only queries match nothing (see search_ranked).
        if query.trim().is_empty() {
            return Ok((Vec::new(), SearchRankingInfo::empty(rank_mode)));
        }

        self.search_with_filter_ranked_limits(
            query,
            include_patterns,
            exclude_patterns,
            SearchLimits::new(max_results),
            rank_mode,
        )
    }

    /// [`Self::search_with_filter_ranked`] with explicit limits.
    pub fn search_with_filter_ranked_limits(
        &self,
        query: &str,
        include_patterns: &str,
        exclude_patterns: &str,
        limits: SearchLimits,
        rank_mode: RankMode,
    ) -> Result<(Vec<SearchMatch>, SearchRankingInfo)> {
        if query.trim().is_empty() {
            return Ok((Vec::new(), SearchRankingInfo::empty(rank_mode)));
        }
        let path_filter = PathFilter::from_delimited(include_patterns, exclude_patterns)?;
        let query_lower = fold_str(query).into_owned();
        let candidates = self.apply_path_filter(self.text_candidates(&query_lower), &path_filter);
        Ok(self.run_text_query(query, &query_lower, &candidates, limits, rank_mode))
    }

    /// Narrow a candidate set by include/exclude globs on display paths.
    pub(super) fn apply_path_filter<'a>(
        &self,
        candidates: Cow<'a, roaring::RoaringBitmap>,
        path_filter: &PathFilter,
    ) -> Cow<'a, roaring::RoaringBitmap> {
        if path_filter.is_empty() {
            return candidates;
        }
        let len = candidates.len() as usize;
        if len >= 4096 && rayon::current_num_threads() > 1 {
            let mut ids = Vec::with_capacity(len);
            ids.extend(candidates.iter());
            let filter = || {
                ids.par_chunks(2048)
                    .map(|chunk| {
                        let mut kept = Vec::new();
                        for &doc_id in chunk {
                            if self.matches_path_filter(doc_id, path_filter) {
                                kept.push(doc_id);
                            }
                        }
                        kept
                    })
                    .collect()
            };
            let chunks: Vec<Vec<u32>> = Turns::new().step(filter);
            let result = roaring::RoaringBitmap::from_sorted_iter(chunks.into_iter().flatten())
                .expect("candidates are strictly ascending");
            return Cow::Owned(result);
        }
        // Precomputed display paths (no allocation) when metadata exists for
        // the id; otherwise (fresh index before finalize) build it.
        let result = roaring::RoaringBitmap::from_sorted_iter(
            candidates
                .iter()
                .filter(|&doc_id| self.matches_path_filter(doc_id, path_filter)),
        )
        .expect("candidates are strictly ascending");
        Cow::Owned(result)
    }

    /// Display path for a file id: precomputed when available.
    /// `ranking::path_signals` of the file, from its metadata when that
    /// has been computed: working them out means a path prefix walk per
    /// candidate file per search.
    pub(super) fn path_signals_for(&self, doc_id: u32, path: &Path) -> (bool, bool) {
        match self.file_metadata.get(doc_id as usize) {
            Some(meta) if meta.is_computed() => (meta.is_src_lib, meta.is_test_path),
            _ => crate::search::ranking::path_signals(&self.root_relative_path(path)),
        }
    }

    pub(super) fn display_path_for(&self, doc_id: u32, path: &Path) -> String {
        match self.file_metadata.get(doc_id as usize) {
            Some(meta) if meta.is_computed() => meta.shown_path().to_string(),
            _ => self.make_display_path(path),
        }
    }

    /// Search using a regex pattern with trigram acceleration.
    ///
    /// This method:
    /// 1. Parses the regex and extracts literal strings
    /// 2. Uses extracted literals for trigram pre-filtering (if available)
    /// 3. Falls back to full scan if no literals can be extracted
    /// 4. Runs regex matching only on candidate documents
    ///
    /// # Arguments
    /// Compile (or fetch from the small LRU) the analysis for `pattern`.
    pub(super) fn cached_regex(&self, pattern: &str) -> Result<std::sync::Arc<RegexAnalysis>> {
        if let Ok(mut cache) = self.regex_cache.lock() {
            if let Some(a) = cache.get(pattern) {
                return Ok(a);
            }
        }
        let analysis = std::sync::Arc::new(RegexAnalysis::analyze(pattern)?);
        if let Ok(mut cache) = self.regex_cache.lock() {
            cache.put(pattern, analysis.clone());
        }
        Ok(analysis)
    }

    /// Compute candidate documents for a regex from its sound literal constraints.
    ///
    /// Returns `None` when the regex has no usable constraints (caller should fall
    /// back to a full scan). Otherwise returns the intersection across constraints
    /// of the union of each constraint's per-literal trigram matches.
    ///
    /// The second value is the literal to look for before running the regex
    /// on a line: of those every matching line must hold, the one in the
    /// fewest files. `None` when there is none, or when the
    /// pattern starts with it, which the regex engine looks for by itself.
    pub(super) fn regex_candidate_docs<'a>(
        &self,
        analysis: &'a RegexAnalysis,
    ) -> (Option<roaring::RoaringBitmap>, Option<&'a str>) {
        if analysis.constraints.is_empty() {
            return (None, None);
        }
        let mut rarest: Option<(u64, &str)> = None;
        let mut result: Option<roaring::RoaringBitmap> = None;
        for group in &analysis.constraints {
            // Union of trigram matches for the alternatives in this constraint.
            let mut group_docs = roaring::RoaringBitmap::new();
            for literal in group {
                // Trigram index stores lowercased content.
                group_docs |= &*self.text_candidates(literal);
            }
            if let [literal] = group.as_slice() {
                let files = group_docs.len();
                if analysis.lines_must_hold(literal) && rarest.is_none_or(|(n, _)| files < n) {
                    rarest = Some((files, literal));
                }
            }
            result = Some(match result {
                Some(acc) => acc & group_docs,
                None => group_docs,
            });
            if result.as_ref().is_some_and(|r| r.is_empty()) {
                break; // intersection already empty
            }
        }
        let literal = rarest
            .map(|(_, l)| l)
            .filter(|l| !analysis.starts_with_literal(l));
        (result, literal)
    }

    #[tracing::instrument(skip(self))]
    pub fn search_regex(
        &self,
        pattern: &str,
        include_patterns: &str,
        exclude_patterns: &str,
        max_results: usize,
    ) -> Result<Vec<SearchMatch>> {
        let (m, _) = self.search_regex_with_limits(
            pattern,
            include_patterns,
            exclude_patterns,
            SearchLimits::new(max_results),
            RankMode::Auto,
        )?;
        Ok(m)
    }

    /// [`Self::search_regex`] with explicit limits and ranking mode.
    pub fn search_regex_with_limits(
        &self,
        pattern: &str,
        include_patterns: &str,
        exclude_patterns: &str,
        limits: SearchLimits,
        rank_mode: RankMode,
    ) -> Result<(Vec<SearchMatch>, SearchRankingInfo)> {
        let analysis = self.cached_regex(pattern)?;
        let path_filter = PathFilter::from_delimited(include_patterns, exclude_patterns)?;

        // The candidate set is the INTERSECTION across constraints, and the UNION
        // of the trigram matches within each constraint. This keeps alternations
        // correct (e.g. `hello|world` keeps files that contain only `world`).
        let (accelerated, line_literal) = self.regex_candidate_docs(&analysis);
        let candidate_docs = match accelerated {
            Some(docs) => {
                tracing::debug!(pattern = %pattern, "Using trigram acceleration for regex");
                Cow::Owned(docs)
            }
            None => {
                tracing::debug!(pattern = %pattern, "Regex has no sound literal constraints - full scan");
                self.trigram_index.all_documents()
            }
        };
        let candidates = self.apply_path_filter(candidate_docs, &path_filter);
        let all_ascii = self.symbol_cache.names_all_ascii();
        let exact_ci = match &analysis.fast_path {
            Some(crate::search::regex_search::FastRegexPath::ExactAsciiCi { lower })
                if !lower.is_empty() =>
            {
                let lb = lower.as_bytes();
                Some((
                    AsciiCiNeedle::new(lb),
                    !all_ascii && (lb.contains(&b's') || lb.contains(&b'k')),
                    lower.as_str(),
                ))
            }
            _ => None,
        };
        let exact_ci_ref = exact_ci.as_ref().map(|(n, sk, lo)| (n, *sk, *lo));
        Ok(self.run_candidates(
            &candidates,
            rank_mode,
            limits,
            |_, meta| meta.base_score,
            |doc_id, run| {
                self.search_in_document_regex(doc_id, &analysis, exact_ci_ref, line_literal, run)
            },
        ))
    }

    /// Search only in discovered symbols (functions, classes, methods, types, etc.).
    ///
    /// This method searches only in the symbol cache, returning matches where
    /// symbol names (functions, classes, methods, types, etc.) match the query.
    /// Filename matches are included as synthetic symbol results.
    /// This is much faster than full-text search when you're looking for definitions.
    ///
    /// # Arguments
    /// * `query` - The search query string
    /// * `include_patterns` - Semicolon-delimited glob patterns to include
    /// * `exclude_patterns` - Semicolon-delimited glob patterns to exclude
    /// * `max_results` - Maximum number of results to return
    #[tracing::instrument(skip(self))]
    pub fn search_symbols(
        &self,
        query: &str,
        include_patterns: &str,
        exclude_patterns: &str,
        max_results: usize,
    ) -> Result<Vec<SearchMatch>> {
        let parsed = ParsedQuery {
            text: query.to_string(),
            ..Default::default()
        };
        let (m, _) = self.search_symbols_parsed_inner(
            &parsed,
            include_patterns,
            exclude_patterns,
            SearchLimits::new(max_results),
            false,
        )?;
        Ok(m)
    }

    /// [`Self::search_symbols`] with explicit limits: the query as literal
    /// text (no operators), searched exactly as the web API, gRPC, MCP and
    /// `fcs` search symbols ([`Self::search_symbols_parsed`]). It used to
    /// run its own single-pass search, so the corpus benchmark and the
    /// validator timed a symbol search that no front end ran.
    pub fn search_symbols_with_limits(
        &self,
        query: &str,
        include_patterns: &str,
        exclude_patterns: &str,
        limits: SearchLimits,
    ) -> Result<(Vec<SearchMatch>, SearchRankingInfo)> {
        let parsed = ParsedQuery {
            text: query.to_string(),
            ..Default::default()
        };
        self.search_symbols_parsed(&parsed, include_patterns, exclude_patterns, limits)
    }

    /// Symbol references: the lines where the identifier `name` is used
    /// (called, mentioned as a type, implemented), as reported by the
    /// grammars' tags queries. Exact, case-sensitive identifier match;
    /// definitions are not included (symbol search finds those). One result
    /// per line, ordered by file score then position.
    pub fn search_references(
        &self,
        name: &str,
        include_patterns: &str,
        exclude_patterns: &str,
        limits: SearchLimits,
    ) -> Result<(Vec<SearchMatch>, SearchRankingInfo)> {
        let path_filter = PathFilter::from_delimited(include_patterns, exclude_patterns)?;
        Ok(self.run_references(name, None, path_filter, limits))
    }

    /// [`Self::search_references`] for a parsed query: the text is the
    /// identifier, `file:` / `lang:` operators narrow the files and `kind:`
    /// the kinds of reference.
    pub fn search_references_parsed(
        &self,
        parsed: &ParsedQuery,
        include_patterns: &str,
        exclude_patterns: &str,
        limits: SearchLimits,
    ) -> Result<(Vec<SearchMatch>, SearchRankingInfo)> {
        let name = parsed.text.trim();
        if name.is_empty() {
            return Ok((Vec::new(), SearchRankingInfo::empty(RankMode::Full)));
        }
        let limits = self.limits_with_query_scope(parsed, limits)?;
        let path_filter = merged_path_filter(parsed, include_patterns, exclude_patterns)?;
        Ok(self.run_references(name, parsed.ref_kinds, path_filter, limits))
    }

    fn run_references(
        &self,
        name: &str,
        kinds: Option<u8>,
        path_filter: PathFilter,
        limits: SearchLimits,
    ) -> (Vec<SearchMatch>, SearchRankingInfo) {
        let name = name.trim();
        let Some(name_id) = (!name.is_empty())
            .then(|| self.reference_name_id(name))
            .flatten()
        else {
            return (Vec::new(), SearchRankingInfo::empty(RankMode::Full));
        };
        // The identifier's text must occur in the file, so the trigram index
        // narrows the candidates before any reference list is scanned.
        let candidates = self.apply_path_filter(self.text_candidates(name), &path_filter);
        self.run_candidates(
            &candidates,
            RankMode::Full,
            limits,
            |_, meta| meta.base_score,
            |doc_id, run| self.references_in_document(doc_id, name_id, name, kinds, run),
        )
    }

    /// Reference hits of `name` (interned as `name_id`) in one document.
    ///
    /// Positions were captured by tree-sitter at index time; the file may
    /// have changed on disk since (watching off, or the watcher has not
    /// caught up). A recorded position is only reported when the current
    /// line still holds `name` exactly there, so a stale column can neither
    /// slice mid-character (a panic that turned the whole request into a
    /// 500) nor highlight unrelated text.
    fn references_in_document(
        &self,
        doc_id: u32,
        name_id: u32,
        name: &str,
        kinds: Option<u8>,
        run: &QueryRun,
    ) -> Option<DocHits> {
        // Consult the reference list before touching file content: most
        // candidates mention the text without referencing the symbol.
        let refs = self.references_of(doc_id);
        let mut matched_refs: Vec<(usize, usize, crate::symbols::extractor::RefKind)> = Vec::new();
        let mut wanted_lines: Vec<usize> = Vec::new();
        for r in refs.iter() {
            if r.name == name_id && kinds.is_none_or(|k| k & r.kind().bit() != 0) {
                let ln = r.line as usize;
                matched_refs.push((ln, r.column() as usize, r.kind()));
                if wanted_lines.last() != Some(&ln) {
                    wanted_lines.push(ln);
                }
            }
        }
        if matched_refs.is_empty() {
            return None;
        }
        if !wanted_lines.is_sorted() {
            wanted_lines.sort_unstable();
            wanted_lines.dedup();
        }
        if !self.file_store.is_live(doc_id) {
            return None;
        }
        let dependency_count = self.dependency_index.get_import_count(doc_id);
        // Every hit is an equally good reference, so the file decides: the
        // precomputed score carries the dependency boost and the test,
        // example and fixture penalty, which puts a call site in shipped
        // code above the same call in a test. A flat score would leave the
        // order to file ids, which follow discovery order and differ
        // between machines.
        let score = f64::from(self.get_file_metadata(doc_id).base_score.max(f32::EPSILON));
        let build_matches = |lines: &SymbolLines<'_>| -> DocHits {
            let mut matches = DocHits::with_capacity(wanted_lines.len(), wanted_lines.len() * 64);
            let mut last_line = usize::MAX;
            for &(line_num, start, kind) in &matched_refs {
                if line_num == last_line {
                    continue; // one result per line
                }
                let Some(line) = lines.get(line_num) else {
                    continue; // file changed under us; the watcher will refresh it
                };
                // tree-sitter columns are byte offsets into the line as indexed.
                let end = start + name.len();
                if line.get(start..end) != Some(name) {
                    continue; // stale position: the content moved under it
                }
                if !run.take_match() {
                    break;
                }
                last_line = line_num;
                matches.push_truncated(
                    line_num + 1,
                    line,
                    start,
                    end,
                    score,
                    false,
                    true,
                    Some(kind),
                    dependency_count,
                );
            }
            matches
        };
        let expected_size = self.expected_size_hint(doc_id);
        let last_line = wanted_lines.last().copied().unwrap_or(usize::MAX);
        let matches = if last_line < 300 {
            let prefix_bytes = ((last_line + 1) * 96).clamp(4096, 32768);
            self.file_store
                .with_partial_bytes_hint(
                    doc_id,
                    expected_size,
                    prefix_bytes,
                    |raw, is_complete| {
                        SymbolLines::from_sorted_bytes_utf8_prefix(raw, &wanted_lines, is_complete)
                            .map(|lines| build_matches(&lines))
                    },
                    |content| {
                        build_matches(&SymbolLines::from_sorted_lines(content, &wanted_lines))
                    },
                )
                .ok()?
        } else {
            self.file_store
                .with_utf8_or_raw_hint(
                    doc_id,
                    expected_size,
                    |raw| {
                        SymbolLines::from_sorted_bytes_utf8(raw, &wanted_lines)
                            .map(|lines| build_matches(&lines))
                    },
                    |content| {
                        build_matches(&SymbolLines::from_sorted_lines(content, &wanted_lines))
                    },
                )
                .ok()?
        };
        (!matches.is_empty()).then_some(matches)
    }

    /// Search for symbols matching the query in a document.
    /// Returns matches only for lines where a symbol name matches.
    #[allow(dead_code)]
    pub(super) fn search_symbols_in_document_opts(
        &self,
        doc_id: u32,
        original_query: &str,
        query_lower: &str,
        opts: SearchOptions,
        run: &QueryRun,
    ) -> Option<DocHits> {
        self.search_symbols_in_document_with_filter(
            doc_id,
            original_query,
            query_lower,
            opts,
            None,
            None,
            run,
        )
    }

    /// [`Self::search_symbols_in_document_opts`], optionally using a precomputed
    /// `name_bits` bitset (from [`crate::symbols::SymbolStore::matching_name_bits`])
    /// to test each [`crate::symbols::PackedSymbol::name`] in O(1) without
    /// scanning symbol name text per file, or a hoisted [`AsciiCiNeedle`].
    #[allow(clippy::too_many_arguments)]
    fn search_symbols_in_document_with_filter(
        &self,
        doc_id: u32,
        original_query: &str,
        query_lower: &str,
        opts: SearchOptions,
        name_bits: Option<&[u64]>,
        hoisted_needle: Option<&AsciiCiNeedle<'_>>,
        run: &QueryRun,
    ) -> Option<DocHits> {
        // Consult the symbol cache BEFORE touching file content: most
        // candidates have no matching symbol and must cost no I/O.
        let symbols = self.symbol_cache.get(doc_id)?;
        let packed = symbols.packed();
        let mut matching_symbols: Vec<(&str, SymbolType, usize, usize)> = Vec::new();
        let mut wanted_lines: Vec<usize> = Vec::new();
        if let Some(bits) = name_bits {
            for s in packed {
                let nid = s.name as usize;
                let word = bits.get(nid >> 6).copied().unwrap_or(0);
                if (word >> (nid & 63)) & 1 != 0 {
                    let name = symbols.name(s.name);
                    let kind = SymbolType::from_index(s.kind());
                    let line = s.line as usize;
                    matching_symbols.push((name, kind, line, s.column() as usize));
                    if kind != SymbolType::FileName && wanted_lines.last() != Some(&line) {
                        wanted_lines.push(line);
                    }
                }
            }
        } else {
            let ql_bytes = query_lower.as_bytes();
            let oq_bytes = original_query.as_bytes();
            let query_is_ascii = query_lower.is_ascii() && !ql_bytes.is_empty();
            let all_ascii = self.symbol_cache.names_all_ascii();
            let query_has_sk = !all_ascii
                && query_is_ascii
                && (ql_bytes.contains(&b's') || ql_bytes.contains(&b'k'));
            let local_needle;
            let ascii_needle = match hoisted_needle {
                Some(n) => n,
                None => {
                    local_needle = AsciiCiNeedle::new(ql_bytes);
                    &local_needle
                }
            };
            let name_matches = |name: &str| -> bool {
                match (opts.case_sensitive, opts.whole_word) {
                    (true, true) => name == original_query,
                    (true, false) => contains_bytes_fast(name.as_bytes(), oq_bytes),
                    (false, true) => {
                        name.eq_ignore_ascii_case(query_lower)
                            || (!all_ascii && *fold_str(name) == *query_lower)
                    }
                    (false, false) => {
                        if query_is_ascii && (!query_has_sk || name.is_ascii()) {
                            ascii_needle.contains_bytes(name.as_bytes())
                        } else {
                            contains_case_insensitive(name, query_lower)
                        }
                    }
                }
            };
            for s in packed {
                let name = symbols.name(s.name);
                if name_matches(name) {
                    let kind = SymbolType::from_index(s.kind());
                    let line = s.line as usize;
                    matching_symbols.push((name, kind, line, s.column() as usize));
                    if kind != SymbolType::FileName && wanted_lines.last() != Some(&line) {
                        wanted_lines.push(line);
                    }
                }
            }
        }
        if matching_symbols.is_empty() {
            return None;
        }
        if !wanted_lines.is_sorted() {
            wanted_lines.sort_unstable();
            wanted_lines.dedup();
        }

        let file = self.file_store.get(doc_id)?;

        // Get dependency count for this file
        let dependency_count = self.dependency_index.get_import_count(doc_id);

        // Pre-compute dependency boost
        let dependency_boost = RankingWeights::DEFAULT.dependency_boost(dependency_count);

        let (is_src_lib, is_test_path) = self.path_signals_for(doc_id, &file.path);
        let query_ascii = query_lower.is_ascii();

        let build_matches = |lines: &SymbolLines<'_>| -> DocHits {
            let mut matches =
                DocHits::with_capacity(matching_symbols.len(), matching_symbols.len() * 64);

            for &(sym_name, sym_type, sym_line, sym_col) in &matching_symbols {
                if !run.take_match() {
                    break;
                }
                // FileName symbols are synthetic (not from file content) — show the file path
                if sym_type == SymbolType::FileName {
                    let display = self.display_path_for(doc_id, &file.path);
                    let (match_start, match_end) =
                        find_match_position_case_insensitive(&display, query_lower)
                            .unwrap_or((0, 0));
                    matches.push_untruncated(
                        0,
                        &display,
                        match_start,
                        match_end,
                        RankingWeights::DEFAULT.filename_hit * dependency_boost,
                        true,
                        dependency_count,
                    );
                    continue;
                }

                // Get the line content (sym_line is 0-based)
                let line = match lines.get(sym_line) {
                    Some(l) => l,
                    None => continue,
                };
                // Symbols are captured at index time. If the file changed on
                // disk since (watching off, or not caught up), the recorded line
                // may now hold something else: report the definition only while
                // its name is still on that line, never an unrelated line.
                if !line_has_symbol_at_col(line.as_bytes(), sym_name.as_bytes(), sym_col) {
                    continue;
                }

                // Find where the symbol name appears in the line
                let (match_start, match_end) =
                    match find_match_position_case_insensitive(line, query_lower) {
                        Some(pos) => pos,
                        None => {
                            let name_lower = fold_str(sym_name);
                            find_match_position_case_insensitive(line, &name_lower)
                                .unwrap_or((0, 0))
                        }
                    };

                // Calculate score - symbols always get the symbol definition boost
                let base_score = calculate_score_inline(
                    line,
                    (match_start, match_end),
                    original_query,
                    query_lower,
                    true,
                    is_src_lib,
                    is_test_path,
                    dependency_boost,
                );

                // exact > prefix > substring, and definitions of types/functions
                // slightly above variables/constants with the same match quality.
                let w = &RankingWeights::DEFAULT;
                let name_factor = if query_ascii && sym_name.is_ascii() {
                    if sym_name.len() == query_lower.len()
                        && sym_name.eq_ignore_ascii_case(query_lower)
                    {
                        w.symbol_exact_name
                    } else if sym_name.len() > query_lower.len()
                        && sym_name.as_bytes()[..query_lower.len()]
                            .eq_ignore_ascii_case(query_lower.as_bytes())
                    {
                        w.symbol_prefix_name
                    } else {
                        1.0
                    }
                } else {
                    let name_lower = fold_str(sym_name);
                    if name_lower.as_ref() == query_lower {
                        w.symbol_exact_name
                    } else if name_lower.starts_with(query_lower) {
                        w.symbol_prefix_name
                    } else {
                        1.0
                    }
                };
                let kind_factor = match sym_type {
                    SymbolType::Variable | SymbolType::Constant => w.symbol_value_kind,
                    // `impl Runtime {` is a definition too, but the reader asking
                    // for `Runtime` wants the struct first.
                    _ if {
                        let t = trim_start_ascii_fast(line);
                        let t = trim_start_ascii_fast(t.strip_prefix("unsafe ").unwrap_or(t));
                        t.starts_with("impl ") || t.starts_with("impl<")
                    } =>
                    {
                        w.symbol_impl_kind
                    }
                    _ => 1.0,
                };
                let score = base_score * name_factor * kind_factor;

                // One row per line: several symbols on one line (e.g. a struct and
                // its impl, or a re-exported alias) keep the best-scoring one.
                if let Some(existing) = matches
                    .hits
                    .iter_mut()
                    .find(|m: &&mut RawMatch| m.line_number == sym_line + 1)
                {
                    if score > existing.score {
                        existing.score = score;
                    }
                    continue;
                }

                // Truncate long lines around the match
                matches.push_truncated(
                    sym_line + 1, // 1-based line numbers
                    line,
                    match_start,
                    match_end,
                    score,
                    true,
                    false,
                    None,
                    dependency_count,
                );
            }

            matches
        };

        // Filename-only matches need no file content at all.
        let matches = if wanted_lines.is_empty() {
            build_matches(&SymbolLines { lines: Vec::new() })
        } else {
            let expected_size = self.expected_size_hint(doc_id);
            let last_line = wanted_lines.last().copied().unwrap_or(usize::MAX);
            if last_line < 300 {
                let prefix_bytes = ((last_line + 1) * 96).clamp(4096, 32768);
                self.file_store
                    .with_partial_bytes_hint(
                        doc_id,
                        expected_size,
                        prefix_bytes,
                        |raw, is_complete| {
                            SymbolLines::from_sorted_bytes_utf8_prefix(
                                raw,
                                &wanted_lines,
                                is_complete,
                            )
                            .map(|lines| build_matches(&lines))
                        },
                        |content| {
                            build_matches(&SymbolLines::from_sorted_lines(content, &wanted_lines))
                        },
                    )
                    .ok()?
            } else {
                self.file_store
                    .with_utf8_or_raw_hint(
                        doc_id,
                        expected_size,
                        |raw| {
                            SymbolLines::from_sorted_bytes_utf8(raw, &wanted_lines)
                                .map(|lines| build_matches(&lines))
                        },
                        |content| {
                            build_matches(&SymbolLines::from_sorted_lines(content, &wanted_lines))
                        },
                    )
                    .ok()?
            }
        };

        if matches.is_empty() {
            None
        } else {
            Some(matches)
        }
    }

    /// Search in a document using regex matching
    pub(super) fn search_in_document_regex(
        &self,
        doc_id: u32,
        analysis: &RegexAnalysis,
        exact_ci_matcher: Option<(&AsciiCiNeedle<'_>, bool, &str)>,
        line_literal: Option<&str>,
        run: &QueryRun,
    ) -> Option<DocHits> {
        use crate::search::regex_search::FastRegexPath;

        let file = self.file_store.get(doc_id)?;
        let regex = &analysis.regex;
        let multiline = analysis.multiline;
        let has_start_look = analysis.has_start_look;

        // Symbols for this file. The cache slot may be missing (index loaded
        // without symbols, or a file added before its symbols were stored);
        // the text path treats that as "no symbols" and so must this one,
        // otherwise every regex hit in such a file is silently dropped.
        let symbols = self.symbol_cache.of(doc_id);

        // Get dependency count for this file (cached lookup - done once per document)
        let dependency_count = self.dependency_index.get_import_count(doc_id);

        // Pre-compute dependency boost (done once per document, not per match)
        let dependency_boost = RankingWeights::DEFAULT.dependency_boost(dependency_count);
        let expected_size = self.expected_size_hint(doc_id);

        let exact_ci_matches = |name: &str| -> bool {
            if let Some((needle, has_sk, lower)) = exact_ci_matcher {
                if !has_sk || name.is_ascii() {
                    needle.contains_bytes(name.as_bytes())
                } else {
                    contains_case_insensitive(name, lower)
                }
            } else {
                false
            }
        };

        let filename_fallback = |matches: &mut DocHits| {
            if !matches.is_empty() {
                return;
            }
            let fn_kind = SymbolType::FileName.index();
            let has_filename_match = symbols.packed().iter().any(|s| {
                if s.kind() != fn_kind {
                    return false;
                }
                let name = symbols.name(s.name);
                match &analysis.fast_path {
                    Some(FastRegexPath::ExactAsciiCi { .. }) => exact_ci_matches(name),
                    Some(fp) => fp.is_match_str(name, regex),
                    None => regex.is_match(name),
                }
            });
            if has_filename_match {
                let display = self.display_path_for(doc_id, &file.path);
                let (match_start, match_end) = regex
                    .find(&display)
                    .map(|m| (m.start(), m.end()))
                    .unwrap_or((0, 0));
                matches.push_untruncated(
                    0,
                    &display,
                    match_start,
                    match_end,
                    RankingWeights::DEFAULT.filename_hit * dependency_boost,
                    true,
                    dependency_count,
                );
            }
        };

        let run_str = |content: &str| -> DocHits {
            // The file's best hits up to its cap (not its first ones).
            let mut top = TopHits::new(run.per_doc_cap());
            let mut seen = 0usize;

            // Lazy-compute path signals only if we find matches
            let mut path_signals: Option<(bool, bool)> = None;
            let mut maps = SymbolLineMaps::build(symbols);

            {
                // Turn one matching line into a result. Returns false to stop
                // (the deadline passed).
                let mut emit = |line_num: usize, line, m_start: usize, m_end: usize| -> bool {
                    seen += 1;
                    if seen.is_multiple_of(4096) && run.past_deadline() {
                        return false;
                    }
                    let (is_src_lib, is_test_path) = *path_signals
                        .get_or_insert_with(|| self.path_signals_for(doc_id, &file.path));

                    let sym_slice = maps.line_slice(line_num);
                    let is_symbol_def = maps.is_definition_in_slice(sym_slice, line);
                    let score = calculate_score_regex_inline(
                        line,
                        m_start,
                        regex,
                        has_start_look,
                        is_symbol_def,
                        is_src_lib,
                        is_test_path,
                        dependency_boost,
                        top.floor(),
                    );
                    if !top.admits(score) {
                        return true;
                    }

                    // Is a symbol whose name matches the regex on this line?
                    let is_symbol = maps.any_name_in_slice(sym_slice, |name| regex.is_match(name));

                    top.push(PendingHit {
                        line_number: line_num + 1, // 1-based line numbers
                        line,
                        match_start: m_start,
                        match_end: m_end,
                        score,
                        is_symbol,
                    });
                    true
                };

                let bytes = content.as_bytes();
                // Lines without the literal cannot match, so the regex runs
                // only on those that hold it. `None` (nothing emitted yet)
                // when the file has a character that folds to an ASCII
                // letter: the whole-content pass below handles it.
                let by_literal = line_literal.and_then(|literal| {
                    for_each_ascii_ci_line_hit_bytes(bytes, literal, |hit| {
                        // A `\r` that ends the file is no part of its line.
                        let line = hit.line.strip_suffix('\r').filter(|_| {
                            std::ptr::eq(
                                hit.line.as_bytes().as_ptr_range().end,
                                bytes.as_ptr_range().end,
                            )
                        });
                        let line = line.unwrap_or(hit.line);
                        match analysis.find_in_line(line) {
                            Some((start, end)) => emit(hit.line_num, line, start, end),
                            None => true,
                        }
                    })
                });
                if by_literal.is_some() {
                } else if multiline {
                    // Whole-content matching: each match is reported on the line
                    // where it starts (one result per line), with the in-line
                    // offsets clamped to that line.
                    let mut line_num = 0usize;
                    let mut scan_pos = 0usize;
                    let mut last_line: Option<usize> = None;
                    for m in regex.find_iter(content) {
                        if past_last_line(content, m.start()) {
                            break;
                        }
                        line_num += count_newlines_fast(&bytes[scan_pos..m.start()]);
                        scan_pos = m.start();
                        if last_line == Some(line_num) {
                            continue;
                        }
                        let line_start =
                            memchr::memrchr(b'\n', &bytes[..m.start()]).map_or(0, |i| i + 1);
                        let line_end = memchr::memchr(b'\n', &bytes[m.start()..])
                            .map_or(bytes.len(), |i| i + m.start());
                        let raw = &content[line_start..line_end];
                        let line = raw.strip_suffix('\r').unwrap_or(raw);
                        let m_start = m.start() - line_start;
                        let m_end = (m.end().min(line_end) - line_start).min(line.len());
                        if !emit(line_num, line, m_start, m_end) {
                            break;
                        }
                        last_line = Some(line_num);
                    }
                } else {
                    // Line-mode matching in one pass over the whole content:
                    // the regex engine's prefilter and start-up cost is paid
                    // once per file instead of once per line (a `\s+` pattern
                    // was ten times slower than a plain literal over the same
                    // candidates). The regex is compiled with `(?mR)` so `^`
                    // and `$` keep their per-line meaning; one match is reported
                    // per line, and a match that would span a line break is
                    // resolved by re-running the regex on the lines it touches.
                    let mut pos = 0usize;
                    let mut line_num = 0usize;
                    'scan: while pos <= content.len() {
                        let Some(m) = regex.find_at(content, pos) else {
                            break;
                        };
                        if past_last_line(content, m.start()) {
                            break;
                        }
                        line_num += count_newlines_fast(&bytes[pos..m.start()]);
                        let line_start =
                            memchr::memrchr(b'\n', &bytes[..m.start()]).map_or(0, |i| i + 1);
                        let mut line_end = memchr::memchr(b'\n', &bytes[m.start()..])
                            .map_or(bytes.len(), |i| i + m.start());
                        // A line's `\r\n` ends it, as in ripgrep's `--crlf`: a
                        // match that takes in the `\r` (`one[^a-z]` on
                        // `one\r\n`) is not a match on that line, so it is
                        // checked again on the line without it, below.
                        let content_end = if line_end > line_start && bytes[line_end - 1] == b'\r' {
                            line_end - 1
                        } else {
                            line_end
                        };
                        if m.end() <= content_end {
                            let line = &content[line_start..content_end];
                            let m_start = (m.start() - line_start).min(line.len());
                            let m_end = (m.end() - line_start).min(line.len());
                            if !emit(line_num, line, m_start, m_end) {
                                break;
                            }
                        } else {
                            // The match crosses a line break (e.g. `\s+`), or takes
                            // in a line's `\r`: per-line semantics evaluate each
                            // line on its own.
                            let span_end = memchr::memchr(b'\n', &bytes[m.end()..])
                                .map_or(bytes.len(), |i| i + m.end());
                            let mut ln = line_num;
                            // When the span runs to the end of a file that ends
                            // in a newline, `split` yields an empty piece after
                            // it that is no line of the file.
                            let span = &content[line_start..span_end];
                            let span = if span_end == content.len() {
                                span.strip_suffix('\n').unwrap_or(span)
                            } else {
                                span
                            };
                            for raw in span.split('\n') {
                                let line = raw.strip_suffix('\r').unwrap_or(raw);
                                if let Some(lm) = regex.find(line) {
                                    if !emit(ln, line, lm.start(), lm.end()) {
                                        break 'scan;
                                    }
                                }
                                ln += 1;
                            }
                            line_num = ln - 1;
                            line_end = span_end;
                        }
                        if line_end >= content.len() {
                            break;
                        }
                        pos = line_end + 1;
                        line_num += 1;
                    }
                }
            }

            let mut matches = top.finish(run, dependency_count);
            filename_fallback(&mut matches);
            matches
        };

        let matches = if let Some(fast_path) = &analysis.fast_path {
            use crate::search::regex_search::{AsciiChain, ChainMatch};
            self.file_store
                .with_utf8_or_raw_hint(
                    doc_id,
                    expected_size,
                    |raw| {
                        let mut top = TopHits::new(run.per_doc_cap());
                        let mut seen = 0usize;
                        let mut path_signals: Option<(bool, bool)> = None;
                        let mut maps = SymbolLineMaps::build(symbols);

                        let mut emit =
                            |line_num: usize, line, m_start: usize, m_end: usize| -> bool {
                                seen += 1;
                                if seen.is_multiple_of(4096) && run.past_deadline() {
                                    return false;
                                }
                                let (is_src_lib, is_test_path) =
                                    *path_signals.get_or_insert_with(|| {
                                        self.path_signals_for(doc_id, &file.path)
                                    });
                                let floor = top.floor();
                                if floor > 0.0 {
                                    let w = &RankingWeights::DEFAULT;
                                    let mut max_base = dependency_boost;
                                    if is_test_path {
                                        max_base *= w.test_path;
                                    }
                                    if is_src_lib {
                                        max_base *= w.src_lib_dir;
                                    }
                                    let line_len = str::len(line);
                                    let len_factor = if line_len <= 512 {
                                        RankingWeights::default_line_length_lut()[line_len]
                                    } else {
                                        w.line_length_factor(line_len)
                                    };
                                    max_base *= len_factor * w.line_start * (1.0 + 1e-12);
                                    if max_base * w.symbol_definition <= floor {
                                        return true;
                                    }
                                }
                                let sym_slice = maps.line_slice(line_num);
                                let is_symbol_def = if sym_slice.is_empty() {
                                    false
                                } else {
                                    maps.is_definition_in_slice(sym_slice, line)
                                };
                                let score = calculate_score_regex_inline(
                                    line,
                                    m_start,
                                    regex,
                                    false,
                                    is_symbol_def,
                                    is_src_lib,
                                    is_test_path,
                                    dependency_boost,
                                    floor,
                                );
                                if !top.admits(score) {
                                    return true;
                                }
                                let is_symbol = match fast_path {
                                    FastRegexPath::ExactAsciiCi { .. } => {
                                        maps.any_name_in_slice(sym_slice, exact_ci_matches)
                                    }
                                    fp => maps.any_name_in_slice(sym_slice, |name| {
                                        fp.is_match_str(name, regex)
                                    }),
                                };
                                top.push(PendingHit {
                                    line_number: line_num + 1,
                                    line,
                                    match_start: m_start,
                                    match_end: m_end,
                                    score,
                                    is_symbol,
                                });
                                true
                            };

                        match fast_path {
                            FastRegexPath::ExactAsciiCi { lower } => {
                                for_each_ascii_ci_line_hit_bytes(raw, lower, |hit| {
                                    emit(hit.line_num, hit.line, hit.start, hit.end)
                                })?;
                            }
                            FastRegexPath::ExactSensitive { literal, finder } => {
                                // The bytes of `é` are not in a windows-1252
                                // file that holds one: no hit on the raw
                                // bytes says nothing until it is decoded.
                                if !literal.is_ascii() && std::str::from_utf8(raw).is_err() {
                                    return None;
                                }
                                let nlen = literal.len();
                                let mut line_num = 0usize;
                                let mut counted_upto = 0usize;
                                let mut from = 0usize;
                                while from < raw.len() {
                                    let Some(rel) = finder.find(&raw[from..]) else {
                                        break;
                                    };
                                    let pos = from + rel;
                                    let line_start = memchr::memrchr(b'\n', &raw[from..pos])
                                        .map_or(from, |k| from + k + 1);
                                    let nl_pos = memchr::memchr(b'\n', &raw[pos..])
                                        .map_or(raw.len(), |k| pos + k);
                                    let line_end =
                                        if nl_pos > line_start && raw[nl_pos - 1] == b'\r' {
                                            nl_pos - 1
                                        } else {
                                            nl_pos
                                        };
                                    if line_start > counted_upto {
                                        line_num +=
                                            count_newlines_fast(&raw[counted_upto..line_start]);
                                    }
                                    let (line, _) = validate_line_utf8(&raw[line_start..line_end])?;
                                    if !emit(
                                        line_num,
                                        line,
                                        pos - line_start,
                                        pos - line_start + nlen,
                                    ) {
                                        break;
                                    }
                                    if nl_pos < raw.len() {
                                        from = nl_pos + 1;
                                        counted_upto = from;
                                        line_num += 1;
                                    } else {
                                        break;
                                    }
                                }
                            }
                            FastRegexPath::PrefixChain(chain) => {
                                if chain
                                    .required_byte
                                    .is_none_or(|b| memchr::memchr(b, raw).is_some())
                                {
                                    #[cfg(target_arch = "x86_64")]
                                    let ran_avx2 = if chain.anchor_len == 2
                                        && !chain.anchor_self_overlaps
                                        && raw.len() >= 64
                                        && std::arch::is_x86_feature_detected!("avx2")
                                    {
                                        // SAFETY: AVX2 checked above; `anchor_len == 2` and non-overlapping.
                                        unsafe {
                                            super::text::for_each_prefix_chain_2byte_avx2(
                                                raw,
                                                chain,
                                                |hit| {
                                                    emit(hit.line_num, hit.line, hit.start, hit.end)
                                                },
                                            )?;
                                        }
                                        true
                                    } else {
                                        false
                                    };
                                    #[cfg(not(target_arch = "x86_64"))]
                                    let ran_avx2 = false;
                                    if !ran_avx2 {
                                        let mut line_num = 0usize;
                                        let mut counted_upto = 0usize;
                                        let mut from = 0usize;
                                        let anchor_len = chain.anchor_len;
                                        let min_other = chain.min_other_len;
                                        let adj_table = &chain.adj_table;
                                        let raw_len = raw.len();
                                        let mut emit_hit =
                                        |m_start: usize,
                                         m_end: usize,
                                         cur_from: usize|
                                         -> Option<Option<usize>> {
                                            let line_start =
                                                memchr::memrchr(b'\n', &raw[cur_from..m_start])
                                                    .map_or(cur_from, |k| cur_from + k + 1);
                                            let nl_pos = memchr::memchr(b'\n', &raw[m_end..])
                                                .map_or(raw_len, |k| m_end + k);
                                            let line_end =
                                                if nl_pos > line_start && raw[nl_pos - 1] == b'\r' {
                                                    nl_pos - 1
                                                } else {
                                                    nl_pos
                                                };
                                            if line_start > counted_upto {
                                                line_num += count_newlines_fast(
                                                    &raw[counted_upto..line_start],
                                                );
                                            }
                                            let (line, _) =
                                                validate_line_utf8(&raw[line_start..line_end])?;
                                            if !emit(
                                                line_num,
                                                line,
                                                m_start - line_start,
                                                m_end - line_start,
                                            ) {
                                                return Some(None);
                                            }
                                            if nl_pos < raw_len {
                                                let next = nl_pos + 1;
                                                counted_upto = next;
                                                line_num += 1;
                                                Some(Some(next))
                                            } else {
                                                Some(None)
                                            }
                                        };
                                        if anchor_len == 1 {
                                            for p in memchr::memchr_iter(chain.anchor_byte, raw) {
                                                if p < from {
                                                    continue;
                                                }
                                                let tail = p + 1;
                                                if tail + min_other > raw_len {
                                                    break;
                                                }
                                                let adj = adj_table
                                                    [unsafe { *raw.get_unchecked(tail) } as usize];
                                                if adj == 0 {
                                                    continue;
                                                }
                                                if adj == 2 {
                                                    if AsciiChain::cr_ends_line(raw, tail) {
                                                        continue;
                                                    }
                                                    return None;
                                                }
                                                let m_end = match chain
                                                    .match_forward_tail_after_adj(raw, tail)
                                                {
                                                    ChainMatch::Matched(end) => end,
                                                    ChainMatch::NoMatch => continue,
                                                    ChainMatch::NonAscii => return None,
                                                };
                                                match emit_hit(p, m_end, from)? {
                                                    Some(next) => from = next,
                                                    None => break,
                                                }
                                            }
                                        } else if !chain.anchor_self_overlaps {
                                            for p in chain.anchor_finder.find_iter(raw) {
                                                if p < from {
                                                    continue;
                                                }
                                                let tail = p + anchor_len;
                                                if tail + min_other > raw_len {
                                                    break;
                                                }
                                                let adj = adj_table
                                                    [unsafe { *raw.get_unchecked(tail) } as usize];
                                                if adj == 0 {
                                                    continue;
                                                }
                                                if adj == 2 {
                                                    if AsciiChain::cr_ends_line(raw, tail) {
                                                        continue;
                                                    }
                                                    return None;
                                                }
                                                let m_end = match chain
                                                    .match_forward_tail_after_adj(raw, tail)
                                                {
                                                    ChainMatch::Matched(end) => end,
                                                    ChainMatch::NoMatch => continue,
                                                    ChainMatch::NonAscii => return None,
                                                };
                                                match emit_hit(p, m_end, from)? {
                                                    Some(next) => from = next,
                                                    None => break,
                                                }
                                            }
                                        } else {
                                            let mut search_from = 0usize;
                                            while search_from < raw_len {
                                                let Some(rel) =
                                                    chain.anchor_finder.find(&raw[search_from..])
                                                else {
                                                    break;
                                                };
                                                let p = search_from + rel;
                                                if p < from {
                                                    search_from = from;
                                                    continue;
                                                }
                                                let tail = p + anchor_len;
                                                if tail + min_other > raw_len {
                                                    break;
                                                }
                                                let adj = adj_table
                                                    [unsafe { *raw.get_unchecked(tail) } as usize];
                                                if adj == 0 {
                                                    search_from = p + 1;
                                                    continue;
                                                }
                                                if adj == 2 {
                                                    if AsciiChain::cr_ends_line(raw, tail) {
                                                        search_from = p + 1;
                                                        continue;
                                                    }
                                                    return None;
                                                }
                                                let m_end = match chain
                                                    .match_forward_tail_after_adj(raw, tail)
                                                {
                                                    ChainMatch::Matched(end) => end,
                                                    ChainMatch::NoMatch => {
                                                        search_from = p + 1;
                                                        continue;
                                                    }
                                                    ChainMatch::NonAscii => return None,
                                                };
                                                match emit_hit(p, m_end, from)? {
                                                    Some(next) => {
                                                        from = next;
                                                        search_from = next;
                                                    }
                                                    None => break,
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            FastRegexPath::SuffixChain(chain) => {
                                if chain
                                    .required_byte
                                    .is_none_or(|b| memchr::memchr(b, raw).is_some())
                                {
                                    #[cfg(target_arch = "x86_64")]
                                    let ran_avx2 = if let Some((lo, span)) = chain.adj_range {
                                        if chain.anchor_len == 1
                                            && chain.min_other_len >= 1
                                            && raw.len() >= 64
                                            && std::arch::is_x86_feature_detected!("avx2")
                                        {
                                            // SAFETY: AVX2 checked above; `anchor_len == 1`, `span <= 126`, `min_other_len >= 1`.
                                            unsafe {
                                                super::text::for_each_suffix_chain_range_avx2(
                                                    raw,
                                                    chain,
                                                    lo,
                                                    span,
                                                    |hit| {
                                                        emit(
                                                            hit.line_num,
                                                            hit.line,
                                                            hit.start,
                                                            hit.end,
                                                        )
                                                    },
                                                )?;
                                            }
                                            true
                                        } else {
                                            false
                                        }
                                    } else {
                                        false
                                    };
                                    #[cfg(not(target_arch = "x86_64"))]
                                    let ran_avx2 = false;
                                    if !ran_avx2 {
                                        let mut line_num = 0usize;
                                        let mut counted_upto = 0usize;
                                        let mut from = 0usize;
                                        let anchor_len = chain.anchor_len;
                                        let min_other = chain.min_other_len;
                                        let adj_table = &chain.adj_table;
                                        let raw_len = raw.len();
                                        let mut emit_hit =
                                        |m_start: usize,
                                         m_end: usize,
                                         cur_from: usize|
                                         -> Option<Option<usize>> {
                                            let line_start =
                                                memchr::memrchr(b'\n', &raw[cur_from..m_start])
                                                    .map_or(cur_from, |k| cur_from + k + 1);
                                            let nl_pos = memchr::memchr(b'\n', &raw[m_end..])
                                                .map_or(raw_len, |k| m_end + k);
                                            let line_end =
                                                if nl_pos > line_start && raw[nl_pos - 1] == b'\r' {
                                                    nl_pos - 1
                                                } else {
                                                    nl_pos
                                                };
                                            if line_start > counted_upto {
                                                line_num += count_newlines_fast(
                                                    &raw[counted_upto..line_start],
                                                );
                                            }
                                            let (line, _) =
                                                validate_line_utf8(&raw[line_start..line_end])?;
                                            if !emit(
                                                line_num,
                                                line,
                                                m_start - line_start,
                                                m_end - line_start,
                                            ) {
                                                return Some(None);
                                            }
                                            if nl_pos < raw_len {
                                                let next = nl_pos + 1;
                                                counted_upto = next;
                                                line_num += 1;
                                                Some(Some(next))
                                            } else {
                                                Some(None)
                                            }
                                        };
                                        if anchor_len == 1 {
                                            for p in memchr::memchr_iter(chain.anchor_byte, raw) {
                                                if p < from + min_other {
                                                    continue;
                                                }
                                                // SAFETY: `p` is within `raw` and `p >= from + min_other >= 1`.
                                                let adj = adj_table
                                                    [unsafe { *raw.get_unchecked(p - 1) } as usize];
                                                if adj == 0 {
                                                    continue;
                                                }
                                                if adj == 2 {
                                                    return None;
                                                }
                                                let m_start = match chain
                                                    .match_backward_head_after_adj(raw, from, p)
                                                {
                                                    ChainMatch::Matched(start) => start,
                                                    ChainMatch::NoMatch => continue,
                                                    ChainMatch::NonAscii => return None,
                                                };
                                                match emit_hit(m_start, p + 1, from)? {
                                                    Some(next) => from = next,
                                                    None => break,
                                                }
                                            }
                                        } else if !chain.anchor_self_overlaps {
                                            for p in chain.anchor_finder.find_iter(raw) {
                                                if p < from + min_other {
                                                    continue;
                                                }
                                                let adj = adj_table
                                                    [unsafe { *raw.get_unchecked(p - 1) } as usize];
                                                if adj == 0 {
                                                    continue;
                                                }
                                                if adj == 2 {
                                                    return None;
                                                }
                                                let m_start = match chain
                                                    .match_backward_head_after_adj(raw, from, p)
                                                {
                                                    ChainMatch::Matched(start) => start,
                                                    ChainMatch::NoMatch => continue,
                                                    ChainMatch::NonAscii => return None,
                                                };
                                                match emit_hit(m_start, p + anchor_len, from)? {
                                                    Some(next) => from = next,
                                                    None => break,
                                                }
                                            }
                                        } else {
                                            let mut search_from = 0usize;
                                            while search_from < raw_len {
                                                let Some(rel) =
                                                    chain.anchor_finder.find(&raw[search_from..])
                                                else {
                                                    break;
                                                };
                                                let p = search_from + rel;
                                                if p < from + min_other {
                                                    search_from = (from + min_other).max(p + 1);
                                                    continue;
                                                }
                                                let adj = adj_table
                                                    [unsafe { *raw.get_unchecked(p - 1) } as usize];
                                                if adj == 0 {
                                                    search_from = p + 1;
                                                    continue;
                                                }
                                                if adj == 2 {
                                                    return None;
                                                }
                                                let m_start = match chain
                                                    .match_backward_head_after_adj(raw, from, p)
                                                {
                                                    ChainMatch::Matched(start) => start,
                                                    ChainMatch::NoMatch => {
                                                        search_from = p + 1;
                                                        continue;
                                                    }
                                                    ChainMatch::NonAscii => return None,
                                                };
                                                match emit_hit(m_start, p + anchor_len, from)? {
                                                    Some(next) => {
                                                        from = next;
                                                        search_from = next;
                                                    }
                                                    None => break,
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        let mut matches = top.finish(run, dependency_count);
                        filename_fallback(&mut matches);
                        Some(matches)
                    },
                    run_str,
                )
                .ok()?
        } else if !analysis.required_bytes.is_empty() {
            self.file_store
                .with_utf8_or_raw_hint(
                    doc_id,
                    expected_size,
                    |raw| {
                        if crate::index::lazy_file_store::is_ascii_fast(raw)
                            && analysis
                                .required_bytes
                                .iter()
                                .any(|&b| memchr::memchr(b, raw).is_none())
                        {
                            let mut matches = DocHits::default();
                            filename_fallback(&mut matches);
                            return Some(matches);
                        }
                        None
                    },
                    run_str,
                )
                .ok()?
        } else {
            self.file_store
                .with_str_hint(doc_id, expected_size, run_str)
                .ok()?
        };

        if matches.is_empty() {
            None
        } else {
            Some(matches)
        }
    }

    /// Plain-text document scan: every line holding the text, scored
    /// against it.
    pub(super) fn search_in_document_terms(
        &self,
        doc_id: u32,
        terms: &TermSet,
        sym_ci: Option<(&AsciiCiNeedle<'_>, bool)>,
        run: &QueryRun,
    ) -> Option<DocHits> {
        let (original_query, query_lower) = (terms.term.0.as_str(), terms.term.1.as_str());
        let opts = terms.opts;
        let file = self.file_store.get(doc_id)?;

        // Get symbols for this file. The symbol cache may be empty/missing if:
        // 1. The index was loaded from persistence (symbols aren't persisted for space efficiency)
        // 2. The file was just added and symbols haven't been extracted yet
        // When empty, search still works but without symbol-based ranking boosts.
        let symbols = self.symbol_cache.of(doc_id);

        // Get dependency count for this file (cached lookup - done once per document)
        let dependency_count = self.dependency_index.get_import_count(doc_id);

        // Pre-compute dependency boost (done once per document, not per match)
        let dependency_boost = RankingWeights::DEFAULT.dependency_boost(dependency_count);
        let expected_size = self.expected_size_hint(doc_id);

        let filename_fallback = |matches: &mut DocHits| {
            if !matches.is_empty() {
                return;
            }
            let fn_kind = SymbolType::FileName.index();
            let has_filename_match = symbols
                .packed()
                .iter()
                .any(|s| s.kind() == fn_kind && terms.matches_file_name(symbols.name(s.name)));
            if has_filename_match {
                let display = self.display_path_for(doc_id, &file.path);
                let (match_start, match_end) =
                    find_match_position_case_insensitive(&display, query_lower).unwrap_or((0, 0));
                matches.push_untruncated(
                    0, // Convention: 0 means "filename match, not a content line"
                    &display,
                    match_start,
                    match_end,
                    RankingWeights::DEFAULT.filename_hit * dependency_boost, // Symbol def boost (3×) for filename matches
                    true,
                    dependency_count,
                );
            }
        };

        let sym_name_matches = |n: &str| -> bool {
            if let Some((needle, has_sk)) = sym_ci {
                if !has_sk || n.is_ascii() {
                    needle.contains_bytes(n.as_bytes())
                } else {
                    contains_case_insensitive(n, query_lower)
                }
            } else {
                contains_case_insensitive(n, query_lower)
            }
        };

        let run_str = |content: &str| -> DocHits {
            // The file's best hits up to its cap (not its first ones).
            let mut top = TopHits::new(run.per_doc_cap());

            // Lazy path signals on the first match only.
            let mut path_signals: Option<(bool, bool)> = None;
            let mut maps = SymbolLineMaps::build(symbols);
            let mut seen = 0usize;

            let use_ascii_ci = !opts.case_sensitive
                && !opts.whole_word
                && ascii_fold_suffices(content, query_lower);

            let mut process_hit = |LineHit {
                                       line_num,
                                       line,
                                       start: match_start,
                                       end: match_end,
                                   }|
             -> bool {
                seen += 1;
                if seen.is_multiple_of(4096) && run.past_deadline() {
                    return false;
                }
                let (is_src_lib, is_test_path) =
                    *path_signals.get_or_insert_with(|| self.path_signals_for(doc_id, &file.path));

                let floor = top.floor();
                if floor > 0.0 {
                    let w = &RankingWeights::DEFAULT;
                    let mut max_base = dependency_boost;
                    if is_test_path {
                        max_base *= w.test_path;
                    }
                    if is_src_lib {
                        max_base *= w.src_lib_dir;
                    }
                    let line_len = line.len();
                    let len_factor = if line_len <= 512 {
                        RankingWeights::default_line_length_lut()[line_len]
                    } else {
                        w.line_length_factor(line_len)
                    };
                    let rem_max = w.symbol_definition
                        * w.exact_case
                        * w.public_definition
                        * w.line_start
                        * w.whole_word
                        * (1.0 + 1e-12);
                    if max_base * len_factor * rem_max <= floor {
                        return true;
                    }
                }
                let sym_slice = maps.line_slice(line_num);
                let is_symbol_def = maps.is_definition_in_slice(sym_slice, line);
                let score = calculate_score_inline_bounded(
                    line,
                    (match_start, match_end),
                    original_query,
                    query_lower,
                    is_symbol_def,
                    is_src_lib,
                    is_test_path,
                    dependency_boost,
                    floor,
                    use_ascii_ci,
                );
                if !top.admits(score) {
                    return true;
                }
                let is_symbol = maps.any_name_in_slice(sym_slice, sym_name_matches);

                top.push(PendingHit {
                    line_number: line_num + 1, // 1-based line numbers
                    line,
                    match_start,
                    match_end,
                    score,
                    is_symbol,
                });
                true
            };

            // Every hit line, in document order (the ASCII case-insensitive
            // streaming scan when no option is set).
            if use_ascii_ci {
                for_each_ascii_ci_line_hit(content, query_lower, process_hit);
            } else {
                for hit in line_hits(content, original_query, query_lower, opts) {
                    if !process_hit(hit) {
                        break;
                    }
                }
            }
            let mut matches = top.finish(run, dependency_count);
            filename_fallback(&mut matches);
            matches
        };

        let matches = if !opts.case_sensitive
            && !opts.whole_word
            && query_lower.is_ascii()
            && !query_lower.is_empty()
        {
            self.file_store
                .with_utf8_or_raw_hint(
                    doc_id,
                    expected_size,
                    |raw| {
                        let mut top = TopHits::new(run.per_doc_cap());
                        let mut path_signals: Option<(bool, bool)> = None;
                        let mut maps = SymbolLineMaps::build(symbols);
                        let mut seen = 0usize;

                        for_each_ascii_ci_line_hit_bytes(raw, query_lower, |hit| {
                            seen += 1;
                            if seen.is_multiple_of(4096) && run.past_deadline() {
                                return false;
                            }
                            let (line_num, line, match_start, match_end) =
                                (hit.line_num, hit.line, hit.start, hit.end);
                            let (is_src_lib, is_test_path) = *path_signals
                                .get_or_insert_with(|| self.path_signals_for(doc_id, &file.path));
                            let floor = top.floor();
                            if floor > 0.0 {
                                let w = &RankingWeights::DEFAULT;
                                let mut max_base = dependency_boost;
                                if is_test_path {
                                    max_base *= w.test_path;
                                }
                                if is_src_lib {
                                    max_base *= w.src_lib_dir;
                                }
                                let line_len = line.len();
                                let len_factor = if line_len <= 512 {
                                    RankingWeights::default_line_length_lut()[line_len]
                                } else {
                                    w.line_length_factor(line_len)
                                };
                                let rem_max = w.symbol_definition
                                    * w.exact_case
                                    * w.public_definition
                                    * w.line_start
                                    * w.whole_word
                                    * (1.0 + 1e-12);
                                if max_base * len_factor * rem_max <= floor {
                                    return true;
                                }
                            }
                            let sym_slice = maps.line_slice(line_num);
                            let is_symbol_def = maps.is_definition_in_slice(sym_slice, line);
                            let score = calculate_score_inline_bounded(
                                line,
                                (match_start, match_end),
                                original_query,
                                query_lower,
                                is_symbol_def,
                                is_src_lib,
                                is_test_path,
                                dependency_boost,
                                floor,
                                true,
                            );
                            if !top.admits(score) {
                                return true;
                            }
                            let is_symbol = maps.any_name_in_slice(sym_slice, sym_name_matches);
                            top.push(PendingHit {
                                line_number: line_num + 1,
                                line,
                                match_start,
                                match_end,
                                score,
                                is_symbol,
                            });
                            true
                        })?;

                        let mut matches = top.finish(run, dependency_count);
                        filename_fallback(&mut matches);
                        Some(matches)
                    },
                    run_str,
                )
                .ok()?
        } else {
            self.file_store
                .with_str_hint(doc_id, expected_size, run_str)
                .ok()?
        };

        if matches.is_empty() {
            None
        } else {
            Some(matches)
        }
    }
}

#[cfg(test)]
mod symbol_lines_tests {
    use super::*;

    fn sym(line: usize) -> SymbolView<'static> {
        SymbolView {
            name: "x",
            symbol_type: SymbolType::Function,
            line,
            column: 0,
            is_definition: true,
            container: None,
        }
    }

    #[test]
    fn symbol_lines_agree_with_str_lines() {
        let texts = [
            "",
            "\n",
            "a",
            "a\n",
            "a\nb",
            "a\r\nb\r\n",
            "a\r",
            "a\rb\n",
            "\n\n\nx",
            "one\ntwo\r\n\nfour\r",
            "é\nü\r\n",
        ];
        for text in texts {
            let syms: Vec<SymbolView<'_>> = (0..7).rev().chain([2, 0, 2]).map(sym).collect();
            let refs = syms;
            let lines = SymbolLines::new(text, &refs);
            for n in 0..7 {
                assert_eq!(lines.get(n), text.lines().nth(n), "line {n} of {text:?}");
            }
        }
    }

    #[test]
    fn symbol_lines_holds_only_wanted_lines() {
        let refs = [sym(1)];
        let lines = SymbolLines::new("a\nb\nc\n", &refs);
        assert_eq!(lines.get(1), Some("b"));
        assert_eq!(lines.get(0), None);
        assert_eq!(lines.get(2), None);
    }

    #[test]
    fn symbol_lines_simd_skip_and_utf8_bytes() {
        let mut text = String::new();
        for i in 0..200 {
            if i % 3 == 0 {
                text.push_str(&format!("line_{i}_padding_for_avx2_chunks\r\n"));
            } else {
                text.push_str(&format!("line_{i}_normal\n"));
            }
        }
        let wanted = [0, 1, 2, 17, 63, 64, 65, 127, 128, 199, 250];
        let from_str = SymbolLines::from_sorted_lines(&text, &wanted);
        let from_bytes = SymbolLines::from_sorted_bytes_utf8(text.as_bytes(), &wanted).unwrap();
        let all_lines: Vec<&str> = text.lines().collect();
        for &w in &wanted {
            let expected = all_lines.get(w).copied();
            assert_eq!(from_str.get(w), expected, "str line {w}");
            assert_eq!(from_bytes.get(w), expected, "bytes line {w}");
        }
        // Invalid UTF-8 on a target line signals fallback (`None`), while invalid
        // UTF-8 on an untargeted line still extracts clean ASCII target lines.
        let raw = b"ok0\n\xFFbad1\nok2\n";
        assert!(SymbolLines::from_sorted_bytes_utf8(raw, &[1]).is_none());
        let ok = SymbolLines::from_sorted_bytes_utf8(raw, &[0, 2]).unwrap();
        assert_eq!(ok.get(0), Some("ok0"));
        assert_eq!(ok.get(2), Some("ok2"));
    }
}

#[cfg(test)]
mod lazy_order_tests {
    use super::*;

    #[test]
    fn lazy_order_matches_a_full_sort() {
        // Many ties, so the id tie-break matters.
        let scored: Vec<(u32, f32)> = (0..10_000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) % 10_007, (i % 37) as f32))
            .collect();
        let mut full = scored.clone();
        full.sort_unstable_by(LazyOrder::cmp);
        for cap in [usize::MAX, 5_000, 10, 0] {
            let mut lazy = LazyOrder::new(scored.clone(), cap);
            let want = &full[..full.len().min(cap)];
            assert_eq!(lazy.len(), want.len());
            let mut end = 0;
            for step in [1, 7, 1_000, 3_000, 50_000] {
                end = (end + step).min(lazy.len());
                assert_eq!(lazy.upto(end), &want[..end], "cap {cap}, end {end}");
            }
        }
        let mut discovery = LazyOrder::in_order(vec![5, 1, 3]);
        assert_eq!(
            discovery.upto(10).iter().map(|p| p.0).collect::<Vec<_>>(),
            vec![5, 1, 3]
        );
    }
}
