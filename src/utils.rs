//! Utility functions shared across modules

use std::collections::HashSet;
use std::path::Path;

/// Result of encoding detection and transcoding
#[derive(Debug)]
pub struct TranscodeResult {
    /// The transcoded UTF-8 string
    pub content: String,
    /// The name of the detected encoding (e.g. "windows-1252", "Shift_JIS")
    pub encoding_name: &'static str,
}

/// A UTF-8 byte order mark (U+FEFF) at the start of a file.
const UTF8_BOM: char = '\u{feff}';

/// `s` without a leading UTF-8 byte order mark. The mark is invisible in
/// editors, so it is not treated as text: `^` matches at the start of line 1
/// and results do not show a stray character, as in ripgrep.
pub fn strip_utf8_bom(s: &str) -> &str {
    s.strip_prefix(UTF8_BOM).unwrap_or(s)
}

/// [`strip_utf8_bom`] for an owned string, in place.
pub fn strip_utf8_bom_owned(mut s: String) -> String {
    if s.starts_with(UTF8_BOM) {
        s.drain(..UTF8_BOM.len_utf8());
    }
    s
}

/// Detect encoding of raw bytes and transcode to UTF-8 if needed.
///
/// Returns `Ok(None)` if already valid UTF-8 (zero-copy fast path; the caller
/// strips a byte order mark with [`strip_utf8_bom`]).
/// Returns `Ok(Some(TranscodeResult))` with transcoded content for non-UTF-8 text.
/// Returns `Err` if the content appears to be binary (not text in any encoding).
pub fn transcode_to_utf8(bytes: &[u8]) -> Result<Option<TranscodeResult>, &'static str> {
    // Fast path: already valid UTF-8
    if std::str::from_utf8(bytes).is_ok() {
        return Ok(None);
    }

    // Check for UTF-8 BOM (EF BB BF) — strip it and re-validate
    if bytes.len() >= 3 && bytes[0] == 0xEF && bytes[1] == 0xBB && bytes[2] == 0xBF {
        if let Ok(s) = std::str::from_utf8(&bytes[3..]) {
            return Ok(Some(TranscodeResult {
                content: s.to_string(),
                encoding_name: "UTF-8 (BOM)",
            }));
        }
    }

    // Check for UTF-16 BOM and decode directly
    if bytes.len() >= 2 {
        if bytes[0] == 0xFF && bytes[1] == 0xFE {
            // UTF-16 LE BOM
            let (decoded, _, had_errors) = encoding_rs::UTF_16LE.decode(bytes);
            if !had_errors {
                return Ok(Some(TranscodeResult {
                    content: decoded.into_owned(),
                    encoding_name: "UTF-16LE",
                }));
            }
        } else if bytes[0] == 0xFE && bytes[1] == 0xFF {
            // UTF-16 BE BOM
            let (decoded, _, had_errors) = encoding_rs::UTF_16BE.decode(bytes);
            if !had_errors {
                return Ok(Some(TranscodeResult {
                    content: decoded.into_owned(),
                    encoding_name: "UTF-16BE",
                }));
            }
        }
    }

    // Reject binary files (NUL byte in first 8 KB) before invoking chardetng:
    // UTF-16 with BOM is already handled above, and every encoding chardetng
    // can return is ASCII-compatible (0x00 decodes to U+0000 and would be
    // rejected by `is_binary_content` after decoding anyway).
    if is_binary_bytes(bytes) {
        return Err("binary content (NUL byte)");
    }

    // Use chardetng to guess encoding from first 8KB
    let sample_len = bytes.len().min(8192);
    let mut detector = chardetng::EncodingDetector::new(chardetng::Iso2022JpDetection::Allow);
    detector.feed(&bytes[..sample_len], sample_len == bytes.len());

    // allow_utf8 = false because we already checked for valid UTF-8 above
    let encoding = detector.guess(None, chardetng::Utf8Detection::Deny);

    // Decode the full content with the detected encoding
    let (decoded, _actual_encoding, had_errors) = encoding.decode(bytes);

    if had_errors {
        return Err("encoding detection produced replacement characters");
    }

    // Sanity check: make sure the transcoded result looks like text
    if is_binary_content(&decoded) {
        return Err("transcoded content appears to be binary");
    }

    Ok(Some(TranscodeResult {
        content: decoded.into_owned(),
        encoding_name: encoding.name(),
    }))
}

/// Check if raw bytes appear to be binary content: a NUL byte in the
/// first 8 KB, ripgrep's own test (see [`is_binary_content`]).
pub fn is_binary_bytes(bytes: &[u8]) -> bool {
    memchr::memchr(0, &bytes[..bytes.len().min(BINARY_SNIFF_BYTES)]).is_some()
}

/// How much of a file the binary test looks at.
const BINARY_SNIFF_BYTES: usize = 8192;

/// Binary file extensions to skip during indexing.
/// These are common binary formats that don't contain searchable text.
pub const BINARY_EXTENSIONS: &[&str] = &[
    "exe", "dll", "so", "dylib", "bin", "o", "a", "lib", // Executables and libraries
    // Not `svg`: it is XML text, and ripgrep searches it.
    "png", "jpg", "jpeg", "gif", "ico", "bmp", "webp", // Images
    "zip", "tar", "gz", "7z", "rar", "xz", "bz2", // Archives
    "woff", "woff2", "ttf", "eot", "otf", // Fonts
    "pdf", "doc", "docx", "xls", "xlsx", // Documents
    "mp3", "mp4", "wav", "avi", "mkv", "mov", // Media
    "pyc", "pyo", "class", // Compiled bytecode
];

/// Returns a HashSet of binary extensions for efficient lookup.
pub fn get_binary_extensions() -> HashSet<&'static str> {
    BINARY_EXTENSIONS.iter().copied().collect()
}

/// Check if a file should be skipped based on its extension.
pub fn has_binary_extension(path: &Path) -> bool {
    let Some(ext) = extension_fast(path).and_then(|e| e.to_str()) else {
        return false;
    };
    if ext.len() > 8 {
        return false;
    }
    BINARY_EXTENSIONS
        .iter()
        .any(|&b| ext.eq_ignore_ascii_case(b))
}

/// Check if content appears to be binary: a NUL byte in its first 8 KB.
///
/// That is ripgrep's test (a NUL byte), so a file rg searches is indexed.
/// A second rule, more than 10% control bytes, used to drop text files rg
/// searches (logs and snapshots full of ANSI colour codes) without saying
/// so.
pub fn is_binary_content(content: &str) -> bool {
    // Operate on the byte slice so a multi-byte character at the 8 KB
    // boundary cannot cause a panic.
    is_binary_bytes(content.as_bytes())
}

/// Maximum line length (bytes) before we consider a file unsafe for tree-sitter parsing.
/// Deeply-minified files with extremely long lines can cause stack overflow in C parsers.
const MAX_SAFE_LINE_LENGTH: usize = 100_000;

/// Maximum nesting depth heuristic: count of unmatched open brackets in a single scan.
const MAX_NESTING_DEPTH: usize = 500;

/// Check if file content is safe to pass to tree-sitter *and* to index at all.
///
/// Returns `None` if safe, or `Some(reason)` describing why it's unsafe.
/// This is the combined gate: binary-masquerading content (which should not
/// be indexed at all) plus the structural checks in
/// [`tree_sitter_safety_check`] (which only exclude a file from symbol
/// extraction). Prefer calling the two halves separately on the indexing
/// path so that large-line / deeply nested files stay text-searchable.
pub fn content_safety_check(content: &str) -> Option<&'static str> {
    if is_binary_content(content) {
        return Some("appears to be binary content");
    }
    tree_sitter_safety_check(content)
}

/// Result of a single-pass pre-scan over raw file bytes during indexing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileBytesInspection {
    /// Every byte is `< 0x80` (guaranteed valid UTF-8 with no UTF-8 BOM).
    pub is_ascii: bool,
    /// A NUL byte (`0x00`) appeared in the first [`BINARY_SNIFF_BYTES`] bytes.
    pub has_nul_in_prefix: bool,
    /// Whether the raw bytes satisfy the structural tree-sitter safety checks
    /// (no line > 100 KB and bracket nesting depth <= 500).
    pub tree_sitter_safe: bool,
}

/// Inspect raw file bytes in a single pass for ASCII-ness, binary NUL prefix,
/// maximum line length, and bracket nesting depth.
pub(crate) fn inspect_file_bytes_fast(bytes: &[u8]) -> FileBytesInspection {
    let len = bytes.len();
    #[cfg(target_arch = "x86_64")]
    {
        if len >= 32
            && std::arch::is_x86_feature_detected!("avx2")
            && std::arch::is_x86_feature_detected!("popcnt")
        {
            // SAFETY: AVX2 + POPCNT checked above; all loads stay within `bytes`.
            return unsafe { inspect_file_bytes_avx2(bytes) };
        }
    }
    let is_ascii = crate::index::lazy_file_store::is_ascii_fast(bytes);
    let has_nul_in_prefix = is_binary_bytes(bytes);
    let tree_sitter_safe = if len <= MAX_NESTING_DEPTH {
        true
    } else if len > MAX_SAFE_LINE_LENGTH && line_exceeds_max(bytes) {
        false
    } else {
        !nesting_depth_exceeds_max_scalar(bytes)
    };
    FileBytesInspection {
        is_ascii,
        has_nul_in_prefix,
        tree_sitter_safe,
    }
}

fn line_exceeds_max(bytes: &[u8]) -> bool {
    let mut line_start = 0usize;
    for nl in memchr::memchr_iter(b'\n', bytes) {
        if nl - line_start > MAX_SAFE_LINE_LENGTH {
            return true;
        }
        line_start = nl + 1;
    }
    bytes.len() - line_start > MAX_SAFE_LINE_LENGTH
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "popcnt")]
unsafe fn inspect_file_bytes_avx2(bytes: &[u8]) -> FileBytesInspection {
    use std::arch::x86_64::*;

    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let zero = _mm256_setzero_si256();
    let prefix_end = len.min(BINARY_SNIFF_BYTES);

    // Small files (`<= MAX_NESTING_DEPTH = 500`): cannot exceed nesting depth or
    // 100 KB line length, so only check ASCII + NUL in one vector pass.
    if len <= MAX_NESTING_DEPTH {
        let mut any_hi = zero;
        let mut any_nul = zero;
        let mut i = 0usize;
        while i + 32 <= len {
            let v = _mm256_loadu_si256(ptr.add(i) as *const __m256i);
            any_hi = _mm256_or_si256(any_hi, v);
            any_nul = _mm256_or_si256(any_nul, _mm256_cmpeq_epi8(v, zero));
            i += 32;
        }
        let mut is_ascii = _mm256_movemask_epi8(any_hi) == 0;
        let mut has_nul = _mm256_movemask_epi8(any_nul) != 0;
        for &b in &bytes[i..] {
            if b >= 0x80 {
                is_ascii = false;
            }
            if b == 0 {
                has_nul = true;
            }
        }
        return FileBytesInspection {
            is_ascii,
            has_nul_in_prefix: has_nul,
            tree_sitter_safe: true,
        };
    }

    // Nibble LUT (`vpshufb`) classifies all 6 brackets in one lookup:
    //   '(' = 0x28 -> lo=8 (1), hi=2 (5) -> 1 (open)
    //   '[' = 0x5B -> lo=B (2), hi=5 (A) -> 2 (open)
    //   '{' = 0x7B -> lo=B (2), hi=7 (A) -> 2 (open)
    //   ')' = 0x29 -> lo=9 (4), hi=2 (5) -> 4 (close)
    //   ']' = 0x5D -> lo=D (8), hi=5 (A) -> 8 (close)
    //   '}' = 0x7D -> lo=D (8), hi=7 (A) -> 8 (close)
    // Every other byte in 0..=255 maps to 0.
    let lo_lut = _mm256_setr_epi8(
        0, 0, 0, 0, 0, 0, 0, 0, 1, 4, 0, 2, 0, 8, 0, 0, //
        0, 0, 0, 0, 0, 0, 0, 0, 1, 4, 0, 2, 0, 8, 0, 0,
    );
    let hi_lut = _mm256_setr_epi8(
        0, 0, 5, 0, 0, 10, 0, 10, 0, 0, 0, 0, 0, 0, 0, 0, //
        0, 0, 5, 0, 0, 10, 0, 10, 0, 0, 0, 0, 0, 0, 0, 0,
    );
    let v_0f = _mm256_set1_epi8(0x0Fi8);
    let v_03 = _mm256_set1_epi8(0x03i8);

    let mut any_hi = zero;
    let mut any_nul = zero;
    let mut ub = 0usize;
    let mut exact_nesting_needed = false;
    let mut i = 0usize;

    // Phase 1: first `min(len, 8192)` bytes — check ASCII + NUL + bracket nesting.
    let prefix_vec_end = prefix_end & !31usize;
    while i < prefix_vec_end {
        let v = _mm256_loadu_si256(ptr.add(i) as *const __m256i);
        any_hi = _mm256_or_si256(any_hi, v);
        any_nul = _mm256_or_si256(any_nul, _mm256_cmpeq_epi8(v, zero));
        if !exact_nesting_needed {
            let lo = _mm256_and_si256(v, v_0f);
            let hi = _mm256_and_si256(_mm256_srli_epi16(v, 4), v_0f);
            let cls = _mm256_and_si256(
                _mm256_shuffle_epi8(lo_lut, lo),
                _mm256_shuffle_epi8(hi_lut, hi),
            );
            let no_brk = _mm256_movemask_epi8(_mm256_cmpeq_epi8(cls, zero)) as u32;
            if no_brk != u32::MAX {
                let open = _mm256_cmpgt_epi8(_mm256_and_si256(cls, v_03), zero);
                let close = _mm256_cmpgt_epi8(cls, v_03);
                let o = (_mm256_movemask_epi8(open) as u32).count_ones() as usize;
                let c = (_mm256_movemask_epi8(close) as u32).count_ones() as usize;
                if ub + o > MAX_NESTING_DEPTH {
                    exact_nesting_needed = true;
                } else {
                    ub = if ub >= c { ub + o - c } else { o };
                }
            }
        }
        i += 32;
    }

    // Phase 2: remainder past 8 KiB — check ASCII + bracket nesting (no NUL check needed).
    while i + 32 <= len {
        let v = _mm256_loadu_si256(ptr.add(i) as *const __m256i);
        any_hi = _mm256_or_si256(any_hi, v);
        if !exact_nesting_needed {
            let lo = _mm256_and_si256(v, v_0f);
            let hi = _mm256_and_si256(_mm256_srli_epi16(v, 4), v_0f);
            let cls = _mm256_and_si256(
                _mm256_shuffle_epi8(lo_lut, lo),
                _mm256_shuffle_epi8(hi_lut, hi),
            );
            let no_brk = _mm256_movemask_epi8(_mm256_cmpeq_epi8(cls, zero)) as u32;
            if no_brk != u32::MAX {
                let open = _mm256_cmpgt_epi8(_mm256_and_si256(cls, v_03), zero);
                let close = _mm256_cmpgt_epi8(cls, v_03);
                let o = (_mm256_movemask_epi8(open) as u32).count_ones() as usize;
                let c = (_mm256_movemask_epi8(close) as u32).count_ones() as usize;
                if ub + o > MAX_NESTING_DEPTH {
                    exact_nesting_needed = true;
                } else {
                    ub = if ub >= c { ub + o - c } else { o };
                }
            }
        }
        i += 32;
    }

    let mut is_ascii = _mm256_movemask_epi8(any_hi) == 0;
    let mut has_nul = _mm256_movemask_epi8(any_nul) != 0;
    // Handle any remaining tail bytes (including tail inside the 8 KiB prefix when `len < 8192`).
    for (off, &b) in bytes[i..].iter().enumerate() {
        if b >= 0x80 {
            is_ascii = false;
        }
        if i + off < prefix_end && b == 0 {
            has_nul = true;
        }
        if !exact_nesting_needed {
            match b {
                b'{' | b'(' | b'[' => {
                    ub += 1;
                    if ub > MAX_NESTING_DEPTH {
                        exact_nesting_needed = true;
                    }
                }
                b'}' | b')' | b']' => {
                    ub = ub.saturating_sub(1);
                }
                _ => {}
            }
        }
    }

    let tree_sitter_safe = if len > MAX_SAFE_LINE_LENGTH && line_exceeds_max(bytes) {
        false
    } else if exact_nesting_needed {
        !nesting_depth_exceeds_max_scalar(bytes)
    } else {
        true
    };

    FileBytesInspection {
        is_ascii,
        has_nul_in_prefix: has_nul,
        tree_sitter_safe,
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "popcnt")]
unsafe fn nesting_depth_exceeds_max_avx2(bytes: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let len = bytes.len();
    if len <= MAX_NESTING_DEPTH {
        return false;
    }
    let ptr = bytes.as_ptr();
    let zero = _mm256_setzero_si256();
    let lo_lut = _mm256_setr_epi8(
        0, 0, 0, 0, 0, 0, 0, 0, 1, 4, 0, 2, 0, 8, 0, 0, //
        0, 0, 0, 0, 0, 0, 0, 0, 1, 4, 0, 2, 0, 8, 0, 0,
    );
    let hi_lut = _mm256_setr_epi8(
        0, 0, 5, 0, 0, 10, 0, 10, 0, 0, 0, 0, 0, 0, 0, 0, //
        0, 0, 5, 0, 0, 10, 0, 10, 0, 0, 0, 0, 0, 0, 0, 0,
    );
    let v_0f = _mm256_set1_epi8(0x0Fi8);
    let v_03 = _mm256_set1_epi8(0x03i8);

    // Maintain a rigorous upper bound `ub >= true_depth` per 32-byte chunk:
    // if `ub >= closes`, clamping cannot occur so `ub' = ub + opens - closes`;
    // if `ub < closes`, after the last clamp at most `opens` opens remain, so
    // `true_depth <= opens` (and if no clamp occurred, `ub + opens - closes < opens`).
    // Only if `ub + opens > MAX_NESTING_DEPTH` do we fall back to an exact
    // scalar pass from byte 0.
    let mut ub = 0usize;
    let mut i = 0usize;
    while i + 32 <= len {
        let v = _mm256_loadu_si256(ptr.add(i) as *const __m256i);
        let lo = _mm256_and_si256(v, v_0f);
        let hi = _mm256_and_si256(_mm256_srli_epi16(v, 4), v_0f);
        let cls = _mm256_and_si256(
            _mm256_shuffle_epi8(lo_lut, lo),
            _mm256_shuffle_epi8(hi_lut, hi),
        );
        let no_brk = _mm256_movemask_epi8(_mm256_cmpeq_epi8(cls, zero)) as u32;
        if no_brk != u32::MAX {
            let open = _mm256_cmpgt_epi8(_mm256_and_si256(cls, v_03), zero);
            let close = _mm256_cmpgt_epi8(cls, v_03);
            let o = (_mm256_movemask_epi8(open) as u32).count_ones() as usize;
            let c = (_mm256_movemask_epi8(close) as u32).count_ones() as usize;
            if ub + o > MAX_NESTING_DEPTH {
                return nesting_depth_exceeds_max_scalar(bytes);
            }
            ub = if ub >= c { ub + o - c } else { o };
        }
        i += 32;
    }
    for &b in &bytes[i..] {
        match b {
            b'{' | b'(' | b'[' => {
                ub += 1;
                if ub > MAX_NESTING_DEPTH {
                    return nesting_depth_exceeds_max_scalar(bytes);
                }
            }
            b'}' | b')' | b']' => {
                ub = ub.saturating_sub(1);
            }
            _ => {}
        }
    }
    false
}

#[cold]
#[inline(never)]
fn nesting_depth_exceeds_max_scalar(bytes: &[u8]) -> bool {
    let mut depth = 0usize;
    for &b in bytes {
        match b {
            b'{' | b'(' | b'[' => {
                depth += 1;
                if depth > MAX_NESTING_DEPTH {
                    return true;
                }
            }
            b'}' | b')' | b']' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    false
}

/// Structural checks that make a file unsafe (or pointless) to hand to the
/// tree-sitter C parsers: extremely long lines and extreme bracket nesting.
///
/// Returns `None` if safe, or `Some(reason)`. A file failing this check is
/// still perfectly valid text and MUST remain in the trigram index; it only
/// skips symbol/import extraction.
pub fn tree_sitter_safety_check(content: &str) -> Option<&'static str> {
    let bytes = content.as_bytes();
    // A file shorter than MAX_SAFE_LINE_LENGTH cannot contain a line longer
    // than it, and one shorter than MAX_NESTING_DEPTH cannot reach that depth.
    if bytes.len() <= MAX_NESTING_DEPTH {
        return None;
    }

    // Check for excessively long lines (minified JS/CSS, generated code).
    // Tree-sitter can stack-overflow or spend excessive time on these.
    if bytes.len() > MAX_SAFE_LINE_LENGTH {
        let mut line_start = 0usize;
        for nl in memchr::memchr_iter(b'\n', bytes) {
            if nl - line_start > MAX_SAFE_LINE_LENGTH {
                return Some("contains line exceeding 100KB (likely minified/generated)");
            }
            line_start = nl + 1;
        }
        if bytes.len() - line_start > MAX_SAFE_LINE_LENGTH {
            return Some("contains line exceeding 100KB (likely minified/generated)");
        }
    }

    // Check for extreme nesting depth (generated code, fuzzer output).
    // Deeply nested bracket structures cause unbounded recursion in C parsers.
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2")
            && std::arch::is_x86_feature_detected!("popcnt")
        {
            // SAFETY: AVX2 + POPCNT checked above; all loads stay within `bytes`.
            if unsafe { nesting_depth_exceeds_max_avx2(bytes) } {
                return Some("extreme nesting depth (likely generated code)");
            }
            return None;
        }
    }
    let mut depth: usize = 0;
    for &b in bytes {
        match b {
            b'{' | b'(' | b'[' => {
                depth += 1;
                if depth > MAX_NESTING_DEPTH {
                    return Some("extreme nesting depth (likely generated code)");
                }
            }
            b'}' | b')' | b']' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    None
}

/// Format a number with underscore separators for readability (e.g., 89210 -> "89_210")
/// The name each indexed root is shown under in result paths: its folder
/// name (`/code/app` -> `app`), or, when several roots share that name,
/// as many trailing folders as it takes to tell them apart
/// (`/one/app` -> `one/app`, `/two/app` -> `two/app`). Two roots shown under
/// one name gave identical paths, and opening either hit showed the same
/// file. A root with no folder name (`/`) gets an empty label.
pub fn root_labels<P: AsRef<Path>>(roots: &[P]) -> Vec<String> {
    let parts: Vec<Vec<String>> = roots
        .iter()
        .map(|r| {
            r.as_ref()
                .components()
                .filter_map(|c| match c {
                    std::path::Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect()
        })
        .collect();
    let label = |i: usize, depth: usize| -> String {
        let p = &parts[i];
        let from = p.len().saturating_sub(depth);
        p[from..].join("/")
    };
    let mut depth = vec![1usize; roots.len()];
    // Lengthen every clashing label by one folder until none clash (or a
    // path runs out of folders).
    loop {
        let labels: Vec<String> = (0..roots.len()).map(|i| label(i, depth[i])).collect();
        let mut grew = false;
        for i in 0..roots.len() {
            let clashes = (0..roots.len()).any(|j| j != i && labels[j] == labels[i]);
            if clashes && depth[i] < parts[i].len() {
                depth[i] += 1;
                grew = true;
            }
        }
        if !grew {
            return labels;
        }
    }
}

pub fn format_number(n: usize) -> String {
    let s = n.to_string();
    let mut result = String::new();
    for (i, c) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            result.push('_');
        }
        result.push(c);
    }
    result.chars().rev().collect()
}

/// Format bytes for human readability (e.g., 1048576 -> "1.00 MB")
pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.2} GB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.2} MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.2} KB", bytes as f64 / 1024.0)
    } else {
        format!("{} bytes", bytes)
    }
}

/// Normalize a path string for cross-platform comparison.
///
/// This function converts all path separators to forward slashes and lowercases
/// the path for case-insensitive comparison. This approach provides lenient
/// comparison of user-provided config paths across all platforms, preventing
/// duplicate path entries due to case or separator variations.
///
/// # Platform Behavior
///
/// While Windows filesystems are case-insensitive and Unix filesystems are
/// case-sensitive, this function always returns lowercase paths for consistent
/// comparison behavior. This is a deliberate design choice for config path
/// matching to be more forgiving of user input variations.
///
/// # Examples
///
/// ```
/// use fast_code_search::utils::normalize_path_for_comparison;
///
/// assert_eq!(normalize_path_for_comparison("C:\\Users\\Dev"), "c:/users/dev");
/// assert_eq!(normalize_path_for_comparison("/home/dev"), "/home/dev");
/// assert_eq!(normalize_path_for_comparison("/Home/Dev"), "/home/dev");
/// ```
pub fn normalize_path_for_comparison(path: &str) -> String {
    // Convert backslashes to forward slashes for consistent comparison
    let normalized = path.replace('\\', "/");
    // Always lowercase for lenient comparison regardless of platform
    normalized.to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_labels_tell_same_named_roots_apart() {
        assert_eq!(root_labels(&["/code/app", "/srv/lib"]), vec!["app", "lib"]);
        assert_eq!(
            root_labels(&["/one/app", "/two/app", "/x/other"]),
            vec!["one/app", "two/app", "other"]
        );
        // Clashing two folders up as well.
        assert_eq!(
            root_labels(&["/a/w/app", "/b/w/app"]),
            vec!["a/w/app", "b/w/app"]
        );
        assert_eq!(root_labels(&["/"]), vec![""]);
    }

    #[test]
    fn test_normalize_windows_path() {
        assert_eq!(
            normalize_path_for_comparison("C:\\Users\\Developer\\project"),
            "c:/users/developer/project"
        );
    }

    #[test]
    fn test_normalize_unix_path() {
        assert_eq!(
            normalize_path_for_comparison("/home/developer/project"),
            "/home/developer/project"
        );
    }

    #[test]
    fn test_normalize_mixed_case() {
        assert_eq!(
            normalize_path_for_comparison("/Home/Developer/Project"),
            "/home/developer/project"
        );
    }

    #[test]
    fn test_normalize_empty_path() {
        assert_eq!(normalize_path_for_comparison(""), "");
    }

    #[test]
    fn test_binary_extensions() {
        let extensions = get_binary_extensions();
        assert!(extensions.contains("exe"));
        assert!(extensions.contains("png"));
        assert!(extensions.contains("zip"));
        assert!(!extensions.contains("rs"));
        assert!(!extensions.contains("txt"));
    }

    #[test]
    fn test_has_binary_extension() {
        use std::path::Path;
        assert!(has_binary_extension(Path::new("file.exe")));
        assert!(has_binary_extension(Path::new("image.PNG"))); // case insensitive
        assert!(!has_binary_extension(Path::new("code.rs")));
        assert!(!has_binary_extension(Path::new("README")));
    }

    #[test]
    fn test_is_binary_content() {
        // Text content
        assert!(!is_binary_content("Hello, world!\n"));
        assert!(!is_binary_content(
            "fn main() {\n    println!(\"test\");\n}\n"
        ));

        // Binary content with null byte
        assert!(is_binary_content("Hello\0World"));

        // Control characters (it holds a NUL) are binary...
        let binary_like = (0..100).map(|i| (i % 32) as u8 as char).collect::<String>();
        assert!(is_binary_content(&binary_like));
        // ...but text dense with ANSI colour codes is not: rg searches it.
        let ansi = "\x1b[31mE\x1b[0m \x1b[1mx\x1b[0m\n".repeat(50);
        assert!(!is_binary_content(&ansi));
    }

    #[test]
    fn test_format_number() {
        assert_eq!(format_number(0), "0");
        assert_eq!(format_number(100), "100");
        assert_eq!(format_number(1000), "1_000");
        assert_eq!(format_number(1234567), "1_234_567");
    }

    #[test]
    fn test_format_bytes() {
        assert_eq!(format_bytes(0), "0 bytes");
        assert_eq!(format_bytes(500), "500 bytes");
        assert_eq!(format_bytes(1024), "1.00 KB");
        assert_eq!(format_bytes(1536), "1.50 KB");
        assert_eq!(format_bytes(1048576), "1.00 MB");
        assert_eq!(format_bytes(1073741824), "1.00 GB");
    }

    #[test]
    fn test_content_safety_check_normal_file() {
        let content = "fn main() {\n    println!(\"hello\");\n}\n";
        assert!(content_safety_check(content).is_none());
    }

    #[test]
    fn test_content_safety_check_empty() {
        assert!(content_safety_check("").is_none());
    }

    #[test]
    fn test_content_safety_check_long_line() {
        let long_line = "a".repeat(200_000);
        let reason = content_safety_check(&long_line);
        assert!(reason.is_some());
        assert!(reason.unwrap().contains("minified"));
    }

    #[test]
    fn test_content_safety_check_deep_nesting() {
        let deep = "{".repeat(600) + &"}".repeat(600);
        let reason = content_safety_check(&deep);
        assert!(reason.is_some());
        assert!(reason.unwrap().contains("nesting"));
    }

    #[test]
    fn test_content_safety_check_binary() {
        let binary = "\0\0\0\0\x01\x02\x03\x04";
        let reason = content_safety_check(binary);
        assert!(reason.is_some());
        assert!(reason.unwrap().contains("binary"));
    }

    #[test]
    fn test_content_safety_check_acceptable_nesting() {
        // 100 levels of nesting should be fine
        let nested = "{".repeat(100) + &"}".repeat(100);
        assert!(content_safety_check(&nested).is_none());
    }

    #[test]
    fn test_content_safety_check_acceptable_line_length() {
        // 50KB line should be fine
        let long_line = "a".repeat(50_000);
        assert!(content_safety_check(&long_line).is_none());
    }

    // --- Encoding transcoding tests ---

    #[test]
    fn test_strip_utf8_bom() {
        assert_eq!(strip_utf8_bom("\u{feff}abc"), "abc");
        assert_eq!(strip_utf8_bom("abc\u{feff}"), "abc\u{feff}");
        assert_eq!(strip_utf8_bom_owned("\u{feff}abc".to_string()), "abc");
        assert_eq!(strip_utf8_bom_owned(String::new()), "");
    }

    #[test]
    fn test_transcode_utf8_passthrough() {
        // Valid UTF-8 returns Ok(None) — zero-copy fast path
        let utf8 = "Hello, world! café résumé naïve";
        let result = transcode_to_utf8(utf8.as_bytes());
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn test_transcode_empty() {
        let result = transcode_to_utf8(b"");
        assert!(result.is_ok());
        assert!(result.unwrap().is_none()); // Empty is valid UTF-8
    }

    #[test]
    fn test_transcode_latin1() {
        // "café" in Latin-1: c=0x63, a=0x61, f=0x66, é=0xE9
        let latin1_bytes: &[u8] = &[0x63, 0x61, 0x66, 0xE9];
        let result = transcode_to_utf8(latin1_bytes);
        assert!(result.is_ok());
        let transcoded = result.unwrap();
        assert!(transcoded.is_some());
        let t = transcoded.unwrap();
        assert!(t.content.contains("caf"));
        assert_eq!(&t.content[3..], "é");
    }

    #[test]
    fn test_transcode_utf16_le_bom() {
        // UTF-16 LE with BOM: "Hello"
        // BOM FF FE, then H=48 00, e=65 00, l=6C 00, l=6C 00, o=6F 00
        let utf16le: &[u8] = &[
            0xFF, 0xFE, 0x48, 0x00, 0x65, 0x00, 0x6C, 0x00, 0x6C, 0x00, 0x6F, 0x00,
        ];
        let result = transcode_to_utf8(utf16le);
        assert!(result.is_ok());
        let transcoded = result.unwrap();
        assert!(transcoded.is_some());
        let t = transcoded.unwrap();
        // encoding_rs may include BOM replacement char, content should contain "Hello"
        assert!(t.content.contains("Hello"), "Got: {}", t.content);
        assert_eq!(t.encoding_name, "UTF-16LE");
    }

    #[test]
    fn test_transcode_utf16_be_bom() {
        // UTF-16 BE with BOM: "Hello"
        // BOM FE FF, then H=00 48, e=00 65, l=00 6C, l=00 6C, o=00 6F
        let utf16be: &[u8] = &[
            0xFE, 0xFF, 0x00, 0x48, 0x00, 0x65, 0x00, 0x6C, 0x00, 0x6C, 0x00, 0x6F,
        ];
        let result = transcode_to_utf8(utf16be);
        assert!(result.is_ok());
        let transcoded = result.unwrap();
        assert!(transcoded.is_some());
        let t = transcoded.unwrap();
        assert!(t.content.contains("Hello"), "Got: {}", t.content);
        assert_eq!(t.encoding_name, "UTF-16BE");
    }

    #[test]
    fn test_transcode_shift_jis() {
        // A longer Shift-JIS sample to give chardetng enough context for detection.
        // "日本語のテストです。これは日本語のテキストです。" in Shift-JIS
        // We encode via encoding_rs to get correct bytes.
        let text = "日本語のテストです。これは日本語のテキストです。";
        let (encoded, _, _) = encoding_rs::SHIFT_JIS.encode(text);
        let shift_jis_bytes = encoded.to_vec();

        let result = transcode_to_utf8(&shift_jis_bytes);
        assert!(result.is_ok(), "Expected Ok, got: {:?}", result);
        let transcoded = result.unwrap();
        assert!(transcoded.is_some(), "Expected Some transcoded result");
        let t = transcoded.unwrap();
        assert!(
            t.content.contains("日本語"),
            "Expected '日本語' in result, got: {}",
            t.content
        );
    }

    #[test]
    fn test_transcode_binary_rejected() {
        // Binary content with lots of null bytes — should be rejected
        let binary: &[u8] = &[0x00, 0x01, 0x02, 0x03, 0x00, 0x00, 0xFF, 0xFD];
        let result = transcode_to_utf8(binary);
        assert!(
            result.is_err(),
            "Expected Err for binary content, got: {:?}",
            result
        );
    }

    #[test]
    fn test_transcode_windows_1252() {
        // Windows-1252 "smart quotes": left double quote 0x93, right 0x94
        // Plus some normal ASCII around them
        let win1252: &[u8] = b"He said \x93hello\x94 to her.";
        let result = transcode_to_utf8(win1252);
        assert!(result.is_ok());
        let transcoded = result.unwrap();
        assert!(transcoded.is_some());
        let t = transcoded.unwrap();
        assert!(t.content.contains("hello"));
        assert!(t.content.contains("He said"));
    }

    #[test]
    fn test_is_binary_bytes() {
        // Text bytes
        assert!(!is_binary_bytes(b"Hello, world!\n"));
        assert!(!is_binary_bytes(b"fn main() { }"));

        // Binary with null bytes
        assert!(is_binary_bytes(b"Hello\0World"));

        // Pure binary
        assert!(is_binary_bytes(&[0x00, 0x01, 0x02, 0x03]));

        // Empty
        assert!(!is_binary_bytes(b""));
    }
}

/// Process limits worth logging at startup: a million-file tree opens many
/// files while it is indexed and watched.
#[derive(Debug, Clone)]
pub struct SystemLimits {
    /// Current open file descriptor count
    pub open_fds: Option<usize>,
    /// System-wide file descriptor limit
    pub max_fds: Option<u64>,
}

impl SystemLimits {
    /// Collect system limits information (Linux-specific)
    pub fn collect() -> Self {
        #[cfg(target_os = "linux")]
        {
            let open_fds = std::fs::read_dir("/proc/self/fd")
                .ok()
                .map(|entries| entries.count());
            let max_fds = std::fs::read_to_string("/proc/sys/fs/file-max")
                .ok()
                .and_then(|s| s.trim().parse().ok());
            Self { open_fds, max_fds }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self {
                open_fds: None,
                max_fds: None,
            }
        }
    }

    /// Log current system limits
    pub fn log_limits(&self) {
        tracing::info!(
            open_fds = ?self.open_fds,
            max_fds = ?self.max_fds,
            "System resource limits"
        );
    }
}

/// Fast-hashing wrapper around [`std::path::Path`] that avoids `Path::components()`
/// on clean Unix paths while preserving exact `Path` equality semantics.
///
/// `std::path::Path`'s `Hash` iterates `Path::components()` on every lookup,
/// which accounted for ~20% of `index_load` instructions across `LazyFileStore`
/// and `DependencyIndex` maps.
#[repr(transparent)]
#[derive(Debug)]
pub struct FastPath(std::path::Path);

impl FastPath {
    #[inline]
    pub fn new(p: &std::path::Path) -> &Self {
        // SAFETY: `FastPath` is `#[repr(transparent)]` over `std::path::Path`.
        unsafe { &*(p as *const std::path::Path as *const Self) }
    }

    #[inline]
    pub fn as_path(&self) -> &std::path::Path {
        &self.0
    }
}

#[cfg(unix)]
#[inline]
pub(crate) fn is_clean_unix_path(bytes: &[u8]) -> bool {
    let len = bytes.len();
    if len == 0 {
        return true;
    }
    if len > 1 && bytes[len - 1] == b'/' {
        return false;
    }
    #[cfg(target_arch = "x86_64")]
    {
        if len >= 65 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 support checked above and `len >= 65`.
            return unsafe { is_clean_unix_path_avx2(bytes) };
        }
        if len >= 17 {
            // SAFETY: SSE2 is guaranteed on x86_64 and `len >= 17`.
            return unsafe { is_clean_unix_path_sse2(bytes) };
        }
    }
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    const SLASH: u64 = 0x2f2f_2f2f_2f2f_2f2f;
    const DOT: u64 = 0x2e2e_2e2e_2e2e_2e2e;
    let ptr = bytes.as_ptr();
    let mut i = 0usize;
    while i + 9 <= len {
        // SAFETY: `i + 9 <= len`, so 8-byte unaligned loads at `i` and `i + 1` stay in bounds.
        let w0 = unsafe { (ptr.add(i) as *const u64).read_unaligned() };
        let x0 = w0 ^ SLASH;
        let eq_slash0 = x0.wrapping_sub(LO) & !x0 & HI;
        if eq_slash0 != 0 {
            let w1 = unsafe { (ptr.add(i + 1) as *const u64).read_unaligned() };
            let x1 = w1 ^ SLASH;
            let eq_slash1 = x1.wrapping_sub(LO) & !x1 & HI;
            let d1 = w1 ^ DOT;
            let eq_dot1 = d1.wrapping_sub(LO) & !d1 & HI;
            if (eq_slash0 & (eq_slash1 | eq_dot1)) != 0 {
                return is_clean_unix_path_scalar(bytes, i);
            }
        }
        i += 8;
    }
    is_clean_unix_path_scalar(bytes, i)
}

#[cfg(all(unix, target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn is_clean_unix_path_avx2(bytes: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let ptr = bytes.as_ptr();
    let len = bytes.len();
    let v_slash = _mm256_set1_epi8(b'/' as i8);
    // `'.' == 0x2E` and `'/' == 0x2F`, so `(b | 1) == 0x2F` matches both in one op.
    let v_one = _mm256_set1_epi8(1);
    let mut acc = _mm256_setzero_si256();
    let mut i = 0usize;
    while i + 33 <= len {
        let v0 = _mm256_loadu_si256(ptr.add(i) as *const __m256i);
        let v1 = _mm256_loadu_si256(ptr.add(i + 1) as *const __m256i);
        let eq_s0 = _mm256_cmpeq_epi8(v0, v_slash);
        let bad1 = _mm256_cmpeq_epi8(_mm256_or_si256(v1, v_one), v_slash);
        acc = _mm256_or_si256(acc, _mm256_and_si256(eq_s0, bad1));
        i += 32;
    }
    let tail = len - 33;
    let v0 = _mm256_loadu_si256(ptr.add(tail) as *const __m256i);
    let v1 = _mm256_loadu_si256(ptr.add(tail + 1) as *const __m256i);
    let eq_s0 = _mm256_cmpeq_epi8(v0, v_slash);
    let bad1 = _mm256_cmpeq_epi8(_mm256_or_si256(v1, v_one), v_slash);
    acc = _mm256_or_si256(acc, _mm256_and_si256(eq_s0, bad1));
    if _mm256_movemask_epi8(acc) != 0 {
        return is_clean_unix_path_scalar(bytes, 0);
    }
    true
}

#[cfg(all(unix, target_arch = "x86_64"))]
#[inline(always)]
unsafe fn is_clean_unix_path_sse2(bytes: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let ptr = bytes.as_ptr();
    let len = bytes.len();
    let v_slash = _mm_set1_epi8(b'/' as i8);
    let v_one = _mm_set1_epi8(1);
    let mut acc = _mm_setzero_si128();
    let mut i = 0usize;
    while i + 17 <= len {
        let v0 = _mm_loadu_si128(ptr.add(i) as *const __m128i);
        let v1 = _mm_loadu_si128(ptr.add(i + 1) as *const __m128i);
        let eq_s0 = _mm_cmpeq_epi8(v0, v_slash);
        let bad1 = _mm_cmpeq_epi8(_mm_or_si128(v1, v_one), v_slash);
        acc = _mm_or_si128(acc, _mm_and_si128(eq_s0, bad1));
        i += 16;
    }
    let tail = len - 17;
    let v0 = _mm_loadu_si128(ptr.add(tail) as *const __m128i);
    let v1 = _mm_loadu_si128(ptr.add(tail + 1) as *const __m128i);
    let eq_s0 = _mm_cmpeq_epi8(v0, v_slash);
    let bad1 = _mm_cmpeq_epi8(_mm_or_si128(v1, v_one), v_slash);
    acc = _mm_or_si128(acc, _mm_and_si128(eq_s0, bad1));
    if _mm_movemask_epi8(acc) != 0 {
        return is_clean_unix_path_scalar(bytes, 0);
    }
    true
}

#[cfg(unix)]
#[inline]
fn is_clean_unix_path_scalar(bytes: &[u8], mut i: usize) -> bool {
    let len = bytes.len();
    while i < len {
        if bytes[i] == b'/' {
            let next = i + 1;
            if next < len {
                let b = bytes[next];
                if b == b'/' || (b == b'.' && (next + 1 == len || bytes[next + 1] == b'/')) {
                    return false;
                }
            }
        }
        i += 1;
    }
    true
}

/// Fast `Path::parent()` on clean Unix paths using `memrchr(b'/')`, avoiding
/// `Path::components()` (`parse_next_component_back`), with exact fallback to
/// `Path::parent()` for non-canonical edge cases.
#[inline]
pub(crate) fn parent_fast(path: &std::path::Path) -> Option<&std::path::Path> {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        let len = bytes.len();
        if len > 1 && bytes[len - 1] != b'/' {
            if let Some(pos) = memchr::memrchr(b'/', bytes) {
                if pos == 0 {
                    if len > 2 || bytes[1] != b'.' {
                        return Some(std::path::Path::new(OsStr::from_bytes(&bytes[..1])));
                    }
                } else if bytes[pos - 1] != b'/'
                    && !(pos + 2 == len && bytes[pos + 1] == b'.')
                    && !(bytes[pos - 1] == b'.' && (pos == 1 || bytes[pos - 2] == b'/'))
                {
                    return Some(std::path::Path::new(OsStr::from_bytes(&bytes[..pos])));
                }
            }
        }
    }
    path.parent()
}

/// Fast `Path::file_name()` on clean Unix paths using `memrchr(b'/')`, with
/// exact fallback to `Path::file_name()` for trailing slashes or `.` / `..`.
#[inline]
pub(crate) fn file_name_fast(path: &std::path::Path) -> Option<&std::ffi::OsStr> {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        let len = bytes.len();
        if len > 0 && bytes[len - 1] != b'/' {
            let name = match memchr::memrchr(b'/', bytes) {
                Some(pos) => &bytes[pos + 1..],
                None => bytes,
            };
            if name != b"." && name != b".." {
                return Some(OsStr::from_bytes(name));
            }
        }
    }
    path.file_name()
}

/// Fast `Path::extension()` on Unix using [`file_name_fast`] + `memrchr(b'.')`,
/// avoiding `Path::components()`.
#[inline]
pub(crate) fn extension_fast(path: &std::path::Path) -> Option<&std::ffi::OsStr> {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let name = file_name_fast(path)?.as_bytes();
        let dot = memchr::memrchr(b'.', name)?;
        if dot == 0 {
            return None;
        }
        Some(OsStr::from_bytes(&name[dot + 1..]))
    }
    #[cfg(not(unix))]
    {
        path.extension()
    }
}

/// Fast `Path::starts_with` on clean Unix paths without `Path::components()`.
#[inline]
pub(crate) fn path_starts_with_fast(path: &std::path::Path, base: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let pb = path.as_os_str().as_bytes();
        let mut bb = base.as_os_str().as_bytes();
        while bb.len() > 1 && bb[bb.len() - 1] == b'/' {
            bb = &bb[..bb.len() - 1];
        }
        if bb.is_empty() {
            return true;
        }
        if bb == b"/" {
            return pb.first() == Some(&b'/');
        }
        if pb.starts_with(bb) {
            if pb.len() == bb.len() || pb[bb.len()] == b'/' {
                return true;
            }
            if is_clean_unix_path(pb) && is_clean_unix_path(bb) {
                return false;
            }
        } else if pb.first() == Some(&b'/')
            && bb.first() == Some(&b'/')
            && is_clean_unix_path(pb)
            && is_clean_unix_path(bb)
        {
            return false;
        }
    }
    path.starts_with(base)
}

/// Fast `Path::to_string_lossy()` using SIMD ASCII check on Unix to skip
/// `Utf8Chunks` for ASCII paths (99.9%+ of paths).
#[inline]
pub(crate) fn path_to_str_lossy_fast(path: &std::path::Path) -> std::borrow::Cow<'_, str> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        if crate::index::lazy_file_store::is_ascii_fast(bytes) {
            // SAFETY: `is_ascii_fast` verified every byte is `< 0x80`.
            return std::borrow::Cow::Borrowed(unsafe { std::str::from_utf8_unchecked(bytes) });
        }
    }
    path.to_string_lossy()
}

#[cfg(unix)]
#[cold]
fn hash_unclean_unix_path<H: std::hash::Hasher>(path: &std::path::Path, state: &mut H) {
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;
    let mut norm = Vec::with_capacity(path.as_os_str().len());
    let mut need_sep = false;
    for comp in path.components() {
        match comp {
            Component::RootDir => {
                norm.push(b'/');
                need_sep = false;
            }
            Component::CurDir => {
                if need_sep {
                    norm.push(b'/');
                }
                norm.push(b'.');
                need_sep = true;
            }
            Component::ParentDir => {
                if need_sep {
                    norm.push(b'/');
                }
                norm.extend_from_slice(b"..");
                need_sep = true;
            }
            Component::Normal(s) => {
                if need_sep {
                    norm.push(b'/');
                }
                norm.extend_from_slice(s.as_bytes());
                need_sep = true;
            }
            Component::Prefix(_) => {}
        }
    }
    state.write(&norm);
}

impl PartialEq for FastPath {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let a = self.0.as_os_str().as_bytes();
            let b = other.0.as_os_str().as_bytes();
            if a == b {
                return true;
            }
            if is_clean_unix_path(a) && is_clean_unix_path(b) {
                return false;
            }
        }
        self.0 == other.0
    }
}

impl Eq for FastPath {}

impl std::hash::Hash for FastPath {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let bytes = self.0.as_os_str().as_bytes();
            if is_clean_unix_path(bytes) {
                state.write(bytes);
            } else {
                hash_unclean_unix_path(&self.0, state);
            }
        }
        #[cfg(not(unix))]
        {
            self.0.hash(state);
        }
    }
}

/// Owned `Arc<Path>` key that hashes and compares via [`FastPath`].
#[derive(Debug, Clone)]
pub struct FastArcPath(pub std::sync::Arc<std::path::Path>);

impl FastArcPath {
    #[inline]
    pub fn as_path(&self) -> &std::path::Path {
        &self.0
    }
}

impl std::ops::Deref for FastArcPath {
    type Target = std::path::Path;
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::borrow::Borrow<FastPath> for FastArcPath {
    #[inline]
    fn borrow(&self) -> &FastPath {
        FastPath::new(&self.0)
    }
}

impl PartialEq for FastArcPath {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        FastPath::new(&self.0) == FastPath::new(&other.0)
    }
}

impl Eq for FastArcPath {}

impl std::hash::Hash for FastArcPath {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        FastPath::new(&self.0).hash(state);
    }
}

/// Owned `PathBuf` key that hashes and compares via [`FastPath`].
#[derive(Debug, Clone)]
pub struct FastPathBuf(pub std::path::PathBuf);

impl std::ops::Deref for FastPathBuf {
    type Target = std::path::Path;
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::borrow::Borrow<FastPath> for FastPathBuf {
    #[inline]
    fn borrow(&self) -> &FastPath {
        FastPath::new(&self.0)
    }
}

impl PartialEq for FastPathBuf {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        FastPath::new(&self.0) == FastPath::new(&other.0)
    }
}

impl Eq for FastPathBuf {}

impl std::hash::Hash for FastPathBuf {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        FastPath::new(&self.0).hash(state);
    }
}

#[cfg(test)]
mod fast_path_tests {
    use super::*;
    use std::hash::{Hash, Hasher};
    use std::path::Path;

    fn hash_fast(p: &Path) -> u64 {
        let mut h = rustc_hash::FxHasher::default();
        FastPath::new(p).hash(&mut h);
        h.finish()
    }

    #[test]
    fn fast_path_eq_and_hash_agree_with_std_path() {
        let cases = [
            "",
            "/",
            "//",
            "///",
            ".",
            "./",
            "./.",
            "./a",
            "./a/",
            "././a",
            "a",
            "a/",
            "a/.",
            "a//b",
            "a/b",
            "a/./b",
            "/a/b",
            "//a/b",
            "/a//b/",
            "/a/./b",
            "/./a/b",
            "a/..",
            "a/..//",
            "../a",
            "/a/..",
            "/a/b/c.rs",
        ];
        for &a in &cases {
            for &b in &cases {
                let pa = Path::new(a);
                let pb = Path::new(b);
                let std_eq = pa == pb;
                let fast_eq = FastPath::new(pa) == FastPath::new(pb);
                assert_eq!(std_eq, fast_eq, "eq mismatch for {a:?} vs {b:?}");
                if std_eq {
                    assert_eq!(
                        hash_fast(pa),
                        hash_fast(pb),
                        "hash mismatch for equal paths {a:?} vs {b:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn fast_path_helpers_match_std_across_lengths() {
        let mut long_clean = String::from("/workspace");
        for i in 0..12 {
            long_clean.push_str(&format!("/segment_{i:02}"));
            let p = Path::new(&long_clean);
            assert_eq!(parent_fast(p), p.parent(), "parent mismatch for {p:?}");
            assert_eq!(
                file_name_fast(p),
                p.file_name(),
                "file_name mismatch for {p:?}"
            );
            // Hidden directory & dirty variants at every SIMD length
            for suffix in ["/.git/config", "//dup", "/./cur", "/trail/", "/.."] {
                let dirty = format!("{long_clean}{suffix}");
                let dp = Path::new(&dirty);
                assert_eq!(parent_fast(dp), dp.parent(), "parent mismatch for {dp:?}");
                assert_eq!(
                    file_name_fast(dp),
                    dp.file_name(),
                    "file_name mismatch for {dp:?}"
                );
                assert!(
                    FastPath::new(dp) == FastPath::new(dp),
                    "reflexive eq for {dp:?}"
                );
            }
        }
        // Short edge cases
        for s in [
            "",
            "/",
            "//",
            ".",
            "..",
            "...",
            "a",
            "/a",
            "a/",
            "/a/",
            "/.env",
            ".gitignore",
            "..foo",
            ".foo.rs",
            "foo.",
            "a/b/c.rs",
            "a/b/c.rs/",
        ] {
            let p = Path::new(s);
            assert_eq!(parent_fast(p), p.parent(), "parent mismatch for {s:?}");
            assert_eq!(
                file_name_fast(p),
                p.file_name(),
                "file_name mismatch for {s:?}"
            );
            assert_eq!(
                extension_fast(p),
                p.extension(),
                "extension mismatch for {s:?}"
            );
        }
    }

    #[test]
    fn simd_nesting_safety_check_boundaries() {
        // Depth 500 across >32-byte SIMD chunks -> ok (`None`)
        let mut ok_src = "a".repeat(31);
        ok_src.push_str(&"(".repeat(500));
        ok_src.push_str(&")".repeat(500));
        ok_src.push_str(&"b".repeat(40));
        assert!(tree_sitter_safety_check(&ok_src).is_none());

        // Unmatched closes before 500 opens must stay ok (`None`); 501 opens must reject.
        let mut ok_closes_first = "))))".repeat(10);
        ok_closes_first.push_str(&"(".repeat(500));
        ok_closes_first.push_str(&")".repeat(500));
        assert!(tree_sitter_safety_check(&ok_closes_first).is_none());
        let mut bad_closes_first = "))))".repeat(10);
        bad_closes_first.push_str(&"(".repeat(501));
        bad_closes_first.push_str(&")".repeat(501));
        assert!(tree_sitter_safety_check(&bad_closes_first).is_some());

        // Depth 501 across >32-byte SIMD chunks -> rejected (`Some(reason)`)
        let mut deep_src = "a".repeat(31);
        deep_src.push_str(&"{".repeat(501));
        deep_src.push_str(&"}".repeat(501));
        assert!(tree_sitter_safety_check(&deep_src).is_some());

        // Balanced shallow nesting with many brackets
        let repeated = "fn f(a: [u8; 4]) { let x = (1 + 2); }\n".repeat(40);
        assert!(tree_sitter_safety_check(&repeated).is_none());
    }

    #[test]
    fn path_starts_with_and_lossy_fast_match_std() {
        let paths = [
            "",
            "/",
            "//",
            "/a",
            "/a/b/c",
            "/a/b/c/",
            "/a/bc",
            "/workspace/project/src/search/engine/query.rs",
            "/workspace/project/src/./search//engine/query.rs",
            "/workspace/project/../other/file.rs",
            "/workspace/café/日本語.py",
            "relative/path/file.rs",
        ];
        for p_str in paths {
            let p = Path::new(p_str);
            assert_eq!(
                path_to_str_lossy_fast(p).as_ref(),
                p.to_string_lossy().as_ref(),
                "to_string_lossy mismatch for {p:?}"
            );
            for b_str in paths {
                let b = Path::new(b_str);
                assert_eq!(
                    path_starts_with_fast(p, b),
                    p.starts_with(b),
                    "starts_with mismatch for {p:?} vs {b:?}"
                );
            }
        }
    }

    #[test]
    fn inspect_file_bytes_fast_matches_reference() {
        let mut cases: Vec<(&str, Vec<u8>)> = vec![
            ("empty", Vec::new()),
            ("short_ascii", b"fn main() {}\n".to_vec()),
            (
                "non_ascii_prefix",
                format!("{}café\n{}", "a".repeat(40), "b".repeat(40)).into_bytes(),
            ),
            (
                "non_ascii_after_8k",
                format!("{}\n日本語\n", "x".repeat(9000)).into_bytes(),
            ),
            (
                "nul_in_prefix",
                [b"abc".as_slice(), &[0u8], b"def".repeat(20).as_slice()].concat(),
            ),
            (
                "nul_at_8191",
                [
                    vec![b'a'; BINARY_SNIFF_BYTES - 1],
                    vec![0u8],
                    vec![b'b'; 64],
                ]
                .concat(),
            ),
            (
                "nul_at_8192_not_binary",
                [vec![b'a'; BINARY_SNIFF_BYTES], vec![0u8], vec![b'b'; 64]].concat(),
            ),
            (
                "line_exactly_100kb",
                [
                    vec![b'a'; MAX_SAFE_LINE_LENGTH],
                    vec![b'\n'],
                    vec![b'b'; 64],
                ]
                .concat(),
            ),
            (
                "line_over_100kb",
                [
                    vec![b'a'; MAX_SAFE_LINE_LENGTH + 1],
                    vec![b'\n'],
                    vec![b'b'; 64],
                ]
                .concat(),
            ),
            (
                "line_over_100kb_no_trailing_nl",
                [
                    vec![b'a'; 64],
                    vec![b'\n'],
                    vec![b'b'; MAX_SAFE_LINE_LENGTH + 1],
                ]
                .concat(),
            ),
        ];

        // Bracket nesting boundaries across 32-byte SIMD chunks
        let mut depth_500 = b"x".repeat(31);
        depth_500.extend(std::iter::repeat_n(b'(', 500));
        depth_500.extend(std::iter::repeat_n(b')', 500));
        depth_500.extend(b"y".repeat(40));
        cases.push(("nesting_500_ok", depth_500));

        let mut depth_501 = b"x".repeat(31);
        depth_501.extend(std::iter::repeat_n(b'{', 501));
        depth_501.extend(std::iter::repeat_n(b'}', 501));
        cases.push(("nesting_501_bad", depth_501));

        let mut unmatched_closes_then_500 = b"))))".repeat(12);
        unmatched_closes_then_500.extend(std::iter::repeat_n(b'[', 500));
        unmatched_closes_then_500.extend(std::iter::repeat_n(b']', 500));
        cases.push(("unmatched_closes_then_500_ok", unmatched_closes_then_500));

        let mut unmatched_closes_then_501 = b"))))".repeat(12);
        unmatched_closes_then_501.extend(std::iter::repeat_n(b'[', 501));
        unmatched_closes_then_501.extend(std::iter::repeat_n(b']', 501));
        cases.push(("unmatched_closes_then_501_bad", unmatched_closes_then_501));

        for (label, data) in cases {
            let got = inspect_file_bytes_fast(&data);
            assert_eq!(
                got.is_ascii,
                crate::index::lazy_file_store::is_ascii_fast(&data),
                "is_ascii mismatch for {label}"
            );
            assert_eq!(
                got.has_nul_in_prefix,
                is_binary_bytes(&data),
                "has_nul_in_prefix mismatch for {label}"
            );
            if let Ok(text) = std::str::from_utf8(&data) {
                assert_eq!(
                    got.tree_sitter_safe,
                    tree_sitter_safety_check(text).is_none(),
                    "tree_sitter_safe mismatch for {label}"
                );
            }
        }
    }
}
