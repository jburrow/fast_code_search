//! Ranking weights and shared scoring helpers.
//!
//! Every boost the engine applies lives here so the README's ranking table,
//! the line-level scorers and the file-level fast-ranking metadata agree,
//! and so tuning is a one-file change.

#[inline]
fn starts_with_ci(s: &[u8], prefix_lower: &[u8]) -> bool {
    s.len() >= prefix_lower.len() && s[..prefix_lower.len()].eq_ignore_ascii_case(prefix_lower)
}

/// Is this a test, example or mock path? Such files are demoted both in
/// fast-mode file ordering and in every line-level score: a reader asking
/// for `Field` wants the model field, not `FieldOverridePost` in a test.
///
/// `path` is relative to its indexed root (see [`path_signals`]): the
/// folders the repository happens to sit in must not decide its ranking.
/// A folder whose name starts with `test`, `example`, `mock` or `fixture`
/// counts, and so does every test file the import graph recognises
/// (`x_test.go`, `x.test.ts`, `x.spec.js`, `test_x.py`, `__tests__/`, ...).
pub fn is_test_or_example_path(path: &str) -> bool {
    path_signals(path).1
}

/// Is the file under a `src/` or `lib/` folder (relative to its root)?
pub fn is_src_or_lib_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    let Some(mut end) = memchr::memrchr2(b'/', b'\\', bytes) else {
        return false;
    };
    loop {
        let prev_sep = memchr::memrchr2(b'/', b'\\', &bytes[..end]);
        let start = prev_sep.map_or(0, |p| p + 1);
        let d = &bytes[start..end];
        if d.eq_ignore_ascii_case(b"src") || d.eq_ignore_ascii_case(b"lib") {
            return true;
        }
        match prev_sep {
            Some(p) => end = p,
            None => return false,
        }
    }
}

/// The path-based ranking signals of a root-relative path:
/// `(under src/ or lib/, test or example)`.
pub fn path_signals(path: &str) -> (bool, bool) {
    let bytes = path.as_bytes();
    let last_sep = memchr::memrchr2(b'/', b'\\', bytes);
    let file = match last_sep {
        Some(pos) => &bytes[pos + 1..],
        None => bytes,
    };
    let mut is_src_lib = false;
    let mut is_test = false;
    if let Some(mut end) = last_sep {
        loop {
            let prev_sep = memchr::memrchr2(b'/', b'\\', &bytes[..end]);
            let start = prev_sep.map_or(0, |p| p + 1);
            let d = &bytes[start..end];
            if !is_src_lib && (d.eq_ignore_ascii_case(b"src") || d.eq_ignore_ascii_case(b"lib")) {
                is_src_lib = true;
            }
            if !is_test
                && (starts_with_ci(d, b"test")
                    || starts_with_ci(d, b"example")
                    || starts_with_ci(d, b"mock")
                    || starts_with_ci(d, b"fixture")
                    || d.eq_ignore_ascii_case(b"__tests__")
                    || d.eq_ignore_ascii_case(b"spec")
                    || d.eq_ignore_ascii_case(b"specs"))
            {
                is_test = true;
            }
            if is_src_lib && is_test {
                return (true, true);
            }
            match prev_sep {
                Some(p) => end = p,
                None => break,
            }
        }
    }
    if !is_test {
        is_test = crate::dependencies::graph::is_test_filename_bytes(file);
    }
    (is_src_lib, is_test)
}

/// Multiplicative boosts applied to a line-level match score.
#[derive(Debug, Clone, Copy)]
pub struct RankingWeights {
    /// Query appears with the exact case typed.
    pub exact_case: f64,
    /// Line holds a symbol definition.
    pub symbol_definition: f64,
    /// File lives under `src/` or `lib/`.
    pub src_lib_dir: f64,
    /// Match starts at the (trimmed) start of the line.
    pub line_start: f64,
    /// Floor for the inverse-line-length factor.
    pub min_line_length_factor: f64,
    /// Symbol search: the symbol name equals the query.
    pub symbol_exact_name: f64,
    /// Symbol search: the symbol name starts with the query.
    pub symbol_prefix_name: f64,
    /// Symbol search: variables/constants rank slightly below type and
    /// function definitions with the same name match.
    pub symbol_value_kind: f64,
    /// Score of a synthetic filename hit (a file whose name matches the
    /// query but whose content does not).
    pub filename_hit: f64,
    /// Per-dependent scale in `1 + log10(dependents) * dependency_log10`.
    pub dependency_log10: f64,
    /// Line-level penalty for test, example, mock and fixture paths.
    pub test_path: f64,
    /// Symbol search: an `impl` block ranks below the type it implements.
    pub symbol_impl_kind: f64,
    /// A definition line that is `pub` / `export` / `public`.
    pub public_definition: f64,
    /// Text search: the match is a whole word (`class ModelForm` in
    /// `class ModelForm(` rather than in `class ModelFormOptions:`).
    pub whole_word: f64,
}

impl RankingWeights {
    /// The weights documented in the README ranking table.
    pub const DEFAULT: RankingWeights = RankingWeights {
        exact_case: 2.0,
        symbol_definition: 3.0,
        src_lib_dir: 1.5,
        line_start: 1.5,
        min_line_length_factor: 0.3,
        symbol_exact_name: 2.5,
        symbol_prefix_name: 1.4,
        symbol_value_kind: 0.9,
        filename_hit: 3.0,
        dependency_log10: 0.5,
        test_path: 0.6,
        symbol_impl_kind: 0.8,
        public_definition: 1.6,
        whole_word: 1.5,
    };

    /// `1 + log10(dependents) * dependency_log10`; 1.0 for files nobody imports.
    #[inline]
    pub fn dependency_boost(&self, dependents: u32) -> f64 {
        if dependents > 0 {
            1.0 + (dependents as f64).log10() * self.dependency_log10
        } else {
            1.0
        }
    }

    /// Precomputed default `line_length_factor` lookup table for lengths `0..=512`.
    #[inline]
    pub fn default_line_length_lut() -> &'static [f64; 513] {
        static LUT: std::sync::OnceLock<[f64; 513]> = std::sync::OnceLock::new();
        LUT.get_or_init(|| {
            std::array::from_fn(|len| {
                (1.0 / (1.0 + (len as f64 / 100.0).ln_1p()))
                    .max(Self::DEFAULT.min_line_length_factor)
            })
        })
    }

    /// Gentle inverse-length factor: `1 / (1 + ln(1 + len/100))`, floored so a
    /// long definition line is never obliterated by a short comment.
    #[inline]
    pub fn line_length_factor(&self, line_len: usize) -> f64 {
        if line_len <= 512 && self.min_line_length_factor == Self::DEFAULT.min_line_length_factor {
            return Self::default_line_length_lut()[line_len];
        }
        (1.0 / (1.0 + (line_len as f64 / 100.0).ln_1p())).max(self.min_line_length_factor)
    }
}

impl Default for RankingWeights {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// File-level additive scores used by fast ranking (see `FileMetadata::compute`).
#[derive(Debug, Clone, Copy)]
pub struct FileScoreWeights {
    pub base: f32,
    pub src_lib_dir: f32,
    pub code_extension: f32,
    pub doc_extension: f32,
    /// Cap on `log2(symbol_count)`.
    pub symbol_log2_cap: f32,
    /// Cap on `log2(dependents)`.
    pub dependency_log2_cap: f32,
    /// Multiplier for test/example paths.
    pub test_example_penalty: f32,
    /// Multiplier when the query matches the file stem.
    pub filename_match: f32,
}

impl FileScoreWeights {
    pub const DEFAULT: FileScoreWeights = FileScoreWeights {
        base: 1.0,
        src_lib_dir: 2.0,
        code_extension: 1.5,
        doc_extension: 0.5,
        symbol_log2_cap: 4.0,
        dependency_log2_cap: 5.0,
        test_example_penalty: 0.7,
        filename_match: 5.0,
    };
}

impl Default for FileScoreWeights {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_signals_handle_slashes_case_and_test_markers() {
        let cases = [
            ("/repo/src/engine/query.rs", (true, false)),
            ("/repo/lib/utils.py", (true, false)),
            ("C:\\Repo\\SRC\\App\\Button.tsx", (true, false)),
            ("/repo/src/tests/query.rs", (true, true)),
            ("/repo/tests/test_models.py", (false, true)),
            ("/repo/src/button.spec.ts", (true, true)),
            ("/repo/src/button.test.tsx", (true, true)),
            ("/repo/pkg/foo_test.go", (false, true)),
            ("/repo/pkg/test_helper.py", (false, true)),
            ("/repo/examples/demo.rs", (false, true)),
            ("/repo/fixtures/sample.json", (false, true)),
            ("/repo/mocks/client.ts", (false, true)),
            ("/repo/src/testing_utils.rs", (true, false)),
            ("/repo/docs/guide.md", (false, false)),
        ];
        for (p, expected) in cases {
            assert_eq!(path_signals(p), expected, "path_signals({p:?})");
            assert_eq!(
                is_src_or_lib_path(p),
                expected.0,
                "is_src_or_lib_path({p:?})"
            );
            assert_eq!(
                is_test_or_example_path(p),
                expected.1,
                "is_test_or_example_path({p:?})"
            );
        }
    }
}
