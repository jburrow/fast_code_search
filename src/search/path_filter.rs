//! Path filtering using glob patterns for include/exclude file matching.
//!
//! This module provides efficient path filtering that is applied after trigram
//! pre-filtering to further narrow down search candidates based on file paths.

use anyhow::{Context, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};
use roaring::RoaringBitmap;
use std::path::PathBuf;

/// A compiled glob group, with zero-DFA fast paths for simple extension globs
/// (`**/*.ext` / `*.ext`) and directory-segment globs (`**/<seg>/**`).
#[derive(Debug, Clone)]
enum CompiledGroup {
    /// Every pattern is `**/*.<ext>` (matches any path ending in one of `.ext`).
    Extensions(Vec<String>),
    /// Single `**/<segment>/**` pattern with a prebuilt `memmem::Finder`.
    DirSegment {
        prefix: String,
        mid: Box<memchr::memmem::Finder<'static>>,
    },
    /// Multiple `**/<segment>/**` patterns matched in a single pass over the
    /// path's directory components using a first-byte bitmask prefilter.
    DirSegments {
        segments: Vec<String>,
        first_byte_mask: [u64; 4],
    },
    /// General `GlobSet` fallback.
    Globs(GlobSet),
}

impl CompiledGroup {
    fn build(patterns: &[String], context_label: &str) -> Result<Self> {
        let mut expanded = Vec::with_capacity(patterns.len());
        for pattern in patterns {
            for normalized in PathFilter::expand_pattern(pattern) {
                // Always validate with Glob::new so invalid syntax still errors identically.
                Glob::new(&normalized).with_context(|| {
                    format!("Invalid {context_label} glob pattern: {}", pattern)
                })?;
                expanded.push(normalized);
            }
        }
        // Check if every expanded pattern is of the form `**/*.<literal_ext>`
        // (with no glob metacharacters or slashes in `<literal_ext>`).
        let mut exts = Vec::with_capacity(expanded.len());
        let mut all_simple_ext = !expanded.is_empty();
        for norm in &expanded {
            if let Some(ext) = norm.strip_prefix("**/*.") {
                if !ext.is_empty() && !ext.contains(['/', '*', '?', '[', ']', '{', '}', '\\']) {
                    exts.push(format!(".{ext}"));
                    continue;
                }
            }
            all_simple_ext = false;
            break;
        }
        if all_simple_ext {
            return Ok(Self::Extensions(exts));
        }

        // Check if every expanded pattern is of the form `**/<literal_seg>/**`.
        let mut segs: Vec<String> = Vec::with_capacity(expanded.len());
        let mut all_dir_seg = !expanded.is_empty();
        for norm in &expanded {
            if let Some(seg) = norm.strip_prefix("**/").and_then(|s| s.strip_suffix("/**")) {
                if !seg.is_empty() && !seg.contains(['/', '*', '?', '[', ']', '{', '}', '\\']) {
                    segs.push(seg.to_string());
                    continue;
                }
            }
            all_dir_seg = false;
            break;
        }
        if all_dir_seg {
            if segs.len() == 1 {
                let seg = segs.pop().expect("len == 1");
                let prefix = format!("{seg}/");
                let mid_str = format!("/{seg}/");
                let mid = Box::new(memchr::memmem::Finder::new(mid_str.as_bytes()).into_owned());
                return Ok(Self::DirSegment { prefix, mid });
            }
            let mut first_byte_mask = [0u64; 4];
            for seg in &segs {
                let b = seg.as_bytes()[0];
                first_byte_mask[(b >> 6) as usize] |= 1u64 << (b & 63);
            }
            return Ok(Self::DirSegments {
                segments: segs,
                first_byte_mask,
            });
        }

        let mut builder = GlobSetBuilder::new();
        for normalized in &expanded {
            builder.add(Glob::new(normalized)?);
        }
        Ok(Self::Globs(builder.build().with_context(|| {
            format!("Failed to build {context_label} GlobSet")
        })?))
    }

    #[inline]
    fn is_match(&self, path: &str) -> bool {
        match self {
            Self::Extensions(exts) => exts.iter().any(|suffix| path.ends_with(suffix.as_str())),
            Self::DirSegment { prefix, mid } => {
                path.starts_with(prefix.as_str()) || mid.find(path.as_bytes()).is_some()
            }
            Self::DirSegments {
                segments,
                first_byte_mask,
            } => {
                let bytes = path.as_bytes();
                let mut start = 0usize;
                for slash in memchr::memchr_iter(b'/', bytes) {
                    if slash > start {
                        let seg = &bytes[start..slash];
                        let b0 = seg[0];
                        if (first_byte_mask[(b0 >> 6) as usize] & (1u64 << (b0 & 63))) != 0
                            && segments.iter().any(|s| s.as_bytes() == seg)
                        {
                            return true;
                        }
                    }
                    start = slash + 1;
                }
                false
            }
            Self::Globs(set) => set.is_match(path),
        }
    }
}

/// Filters files by path patterns using glob matching.
///
/// Supports both include and exclude patterns:
/// - Include patterns: Files must match at least one pattern (if any specified)
/// - Exclude patterns: Files must not match any pattern
///
/// Patterns are matched against root-qualified paths produced by
/// `SearchEngine::root_qualified_path`.  These always include the indexed
/// root folder's own name as the first component (even when results hide
/// it with `show_root_name = false`), e.g. `project/src/main.rs`
/// (not just `src/main.rs`), so patterns like `src/**/*.rs` are automatically
/// expanded to `**/src/**/*.rs` and will match at any depth.
#[derive(Debug, Default, Clone)]
pub struct PathFilter {
    /// Include patterns - file must match at least one (if non-empty)
    include: Option<CompiledGroup>,
    /// Exclude patterns - file must not match any
    exclude: Option<CompiledGroup>,
    /// Further include groups, each of which the file must also match (one
    /// pattern per group is enough): `lang:` narrows `file:`, not widens it.
    require: Vec<CompiledGroup>,
}

impl PathFilter {
    /// Expand a user pattern into one or more normalized glob variants:
    /// - Convert backslashes to forward slashes.
    /// - Prepend `**/` to relative patterns so they match at any depth.
    /// - For a bare name / metachar-free relative path (e.g. `node_modules`,
    ///   `build`, `src/generated`), also add a `**/<name>/**` variant so it
    ///   excludes everything *inside* the directory — gitignore directory
    ///   semantics. Without this, `node_modules` only matched a file literally
    ///   named `node_modules`, never its contents.
    fn expand_pattern(pattern: &str) -> Vec<String> {
        let p = pattern.replace('\\', "/");
        let has_meta = p.contains(['*', '?', '[', ']', '{', '}']);
        if p.starts_with('/') || p.starts_with("**/") || p.contains(':') {
            // Already absolute-style or catch-all: leave as-is (slashes normalized).
            vec![p]
        } else if has_meta {
            // Relative glob like `src/**/*.rs` or `*.rs` — match at any depth.
            vec![format!("**/{}", p)]
        } else {
            // Bare directory/file name — match the entity AND its contents.
            vec![format!("**/{}", p), format!("**/{}/**", p)]
        }
    }

    /// Create a new path filter from include and exclude patterns.
    ///
    /// Patterns should be glob patterns like:
    /// - `src/**/*.rs` - All Rust files under src/
    /// - `**/test/**` - Any path containing test/
    /// - `*.{js,ts}` - Files with .js or .ts extension
    ///
    /// Empty pattern lists are treated as "no filter" (match all/exclude none).
    pub fn new(include_patterns: &[String], exclude_patterns: &[String]) -> Result<Self> {
        let include = if include_patterns.is_empty() {
            None
        } else {
            Some(CompiledGroup::build(include_patterns, "include")?)
        };

        let exclude = if exclude_patterns.is_empty() {
            None
        } else {
            Some(CompiledGroup::build(exclude_patterns, "exclude")?)
        };

        Ok(Self {
            include,
            exclude,
            require: Vec::new(),
        })
    }

    /// Also require a path to match one of `patterns` (no-op when empty).
    pub fn and_include(mut self, patterns: &[String]) -> Result<Self> {
        if patterns.is_empty() {
            return Ok(self);
        }
        self.require
            .push(CompiledGroup::build(patterns, "include")?);
        Ok(self)
    }

    /// Parse semicolon-delimited patterns into a vector.
    ///
    /// Example: "src/**/*.rs;lib/**" -> ["src/**/*.rs", "lib/**"]
    pub fn parse_patterns(patterns: &str) -> Vec<String> {
        if patterns.trim().is_empty() {
            return Vec::new();
        }
        patterns
            .split(';')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }

    /// Create a path filter from semicolon-delimited pattern strings.
    pub fn from_delimited(include: &str, exclude: &str) -> Result<Self> {
        let include_patterns = Self::parse_patterns(include);
        let exclude_patterns = Self::parse_patterns(exclude);
        Self::new(&include_patterns, &exclude_patterns)
    }

    /// Check if a path matches the filter criteria.
    ///
    /// Returns true if:
    /// - The path matches at least one include pattern (or no include patterns specified)
    /// - AND the path does not match any exclude pattern
    ///
    /// Path separators are normalized to `/` before matching.
    #[inline]
    pub fn matches(&self, path: &str) -> bool {
        // Normalize backslashes to forward slashes for cross-platform matching
        let normalized: std::borrow::Cow<str> = if memchr::memchr(b'\\', path.as_bytes()).is_some()
        {
            std::borrow::Cow::Owned(path.replace('\\', "/"))
        } else {
            std::borrow::Cow::Borrowed(path)
        };
        let path = normalized.as_ref();

        // Check include patterns
        let included = match &self.include {
            Some(set) => set.is_match(path),
            None => true, // No include patterns = include all
        };

        if !included || !self.require.iter().all(|set| set.is_match(path)) {
            return false;
        }

        // Check exclude patterns
        let excluded = match &self.exclude {
            Some(set) => set.is_match(path),
            None => false, // No exclude patterns = exclude none
        };

        !excluded
    }

    /// Check if this filter has any patterns (include or exclude).
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.include.is_none() && self.exclude.is_none() && self.require.is_empty()
    }

    /// Returns true if the path matches any *exclude* pattern (ignores include
    /// patterns). Convenience for exclude-only use sites (watcher, stale-file
    /// filtering) where the question is purely "should this be skipped?".
    #[inline]
    pub fn is_excluded(&self, path: &str) -> bool {
        match &self.exclude {
            Some(set) => {
                let normalized: std::borrow::Cow<str> =
                    if memchr::memchr(b'\\', path.as_bytes()).is_some() {
                        std::borrow::Cow::Owned(path.replace('\\', "/"))
                    } else {
                        std::borrow::Cow::Borrowed(path)
                    };
                set.is_match(normalized.as_ref())
            }
            None => false,
        }
    }

    /// Build an exclude-only filter from a list of exclude patterns.
    pub fn exclude_only(exclude_patterns: &[String]) -> Result<Self> {
        Self::new(&[], exclude_patterns)
    }

    /// Filter a set of document IDs based on their paths using a path lookup function.
    ///
    /// This is optimized for use after trigram pre-filtering:
    /// - Takes a bitmap of candidate document IDs
    /// - Uses a callback to look up display paths (workspace-relative, forward-slash normalized)
    /// - Returns a new bitmap with only matching documents
    pub fn filter_documents_with<F>(&self, candidates: &RoaringBitmap, get_path: F) -> RoaringBitmap
    where
        F: Fn(u32) -> Option<String>,
    {
        // If no filters, return candidates unchanged
        if self.is_empty() {
            return candidates.clone();
        }

        let mut result = RoaringBitmap::new();
        for doc_id in candidates.iter() {
            if let Some(path_str) = get_path(doc_id) {
                if self.matches(&path_str) {
                    result.insert(doc_id);
                }
            }
        }
        result
    }

    /// Filter a set of document IDs based on their paths.
    ///
    /// This is optimized for use after trigram pre-filtering:
    /// - Takes a bitmap of candidate document IDs
    /// - Looks up each path and applies glob matching
    /// - Returns a new bitmap with only matching documents
    ///
    /// Note: Prefer `filter_documents_with()` for better performance as it
    /// avoids cloning the entire path array.
    pub fn filter_documents(
        &self,
        candidates: &RoaringBitmap,
        id_to_path: &[PathBuf],
    ) -> RoaringBitmap {
        // If no filters, return candidates unchanged
        if self.is_empty() {
            return candidates.clone();
        }

        let mut result = RoaringBitmap::new();
        for doc_id in candidates.iter() {
            if let Some(path) = id_to_path.get(doc_id as usize) {
                // Convert to string for matching
                let path_str = path.to_string_lossy();
                if self.matches(&path_str) {
                    result.insert(doc_id);
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_patterns() {
        assert_eq!(PathFilter::parse_patterns(""), Vec::<String>::new());
        assert_eq!(PathFilter::parse_patterns("  "), Vec::<String>::new());
        assert_eq!(
            PathFilter::parse_patterns("src/**/*.rs"),
            vec!["src/**/*.rs"]
        );
        assert_eq!(
            PathFilter::parse_patterns("src/**/*.rs;lib/**"),
            vec!["src/**/*.rs", "lib/**"]
        );
        assert_eq!(
            PathFilter::parse_patterns("src/**/*.rs ; lib/** ; "),
            vec!["src/**/*.rs", "lib/**"]
        );
    }

    #[test]
    fn test_empty_filter() {
        let filter = PathFilter::new(&[], &[]).unwrap();
        assert!(filter.is_empty());
        assert!(filter.matches("any/path/file.rs"));
        assert!(filter.matches("test/something.py"));
    }

    #[test]
    fn test_include_only() {
        let filter = PathFilter::new(&["src/**/*.rs".to_string()], &[]).unwrap();
        assert!(filter.matches("src/main.rs"));
        assert!(filter.matches("src/lib/utils.rs"));
        assert!(!filter.matches("test/main.rs"));
        assert!(!filter.matches("src/main.py"));
    }

    #[test]
    fn test_escaped_metacharacters_match_one_exact_path() {
        // The web UI's "show all hits in this file" puts each glob
        // metacharacter of the path in a class of its own.
        let filter =
            PathFilter::new(&["app/[[]id[]]/[{]a,b[}][*][?].ts".to_string()], &[]).unwrap();
        assert!(filter.matches("proj/app/[id]/{a,b}*?.ts"));
        assert!(!filter.matches("proj/app/i/a*?.ts"));
        assert!(!filter.matches("proj/app/[id]/{a,b}xy.ts"));
    }

    #[test]
    fn test_exclude_only() {
        let filter = PathFilter::new(&[], &["**/test/**".to_string()]).unwrap();
        assert!(filter.matches("src/main.rs"));
        assert!(!filter.matches("src/test/main.rs"));
        assert!(!filter.matches("test/anything.rs"));
    }

    #[test]
    fn test_include_and_exclude() {
        let filter =
            PathFilter::new(&["src/**/*.rs".to_string()], &["**/test/**".to_string()]).unwrap();
        assert!(filter.matches("src/main.rs"));
        assert!(filter.matches("src/lib/utils.rs"));
        assert!(!filter.matches("src/test/main.rs"));
        assert!(!filter.matches("lib/main.rs")); // Not in src/
    }

    #[test]
    fn test_multiple_patterns() {
        let filter = PathFilter::new(
            &["src/**/*.rs".to_string(), "lib/**/*.rs".to_string()],
            &["**/test/**".to_string(), "**/vendor/**".to_string()],
        )
        .unwrap();
        assert!(filter.matches("src/main.rs"));
        assert!(filter.matches("lib/utils.rs"));
        assert!(!filter.matches("src/test/main.rs"));
        assert!(!filter.matches("src/vendor/dep.rs"));
    }

    #[test]
    fn test_from_delimited() {
        let filter = PathFilter::from_delimited("src/**/*.rs;lib/**", "**/test/**").unwrap();
        assert!(filter.matches("src/main.rs"));
        assert!(filter.matches("lib/anything.txt"));
        assert!(!filter.matches("src/test/main.rs"));
    }

    #[test]
    fn test_filter_documents() {
        let filter = PathFilter::new(&["src/**/*.rs".to_string()], &[]).unwrap();

        let paths = vec![
            PathBuf::from("src/main.rs"),      // 0: matches
            PathBuf::from("test/main.rs"),     // 1: no match
            PathBuf::from("src/lib/utils.rs"), // 2: matches
            PathBuf::from("README.md"),        // 3: no match
        ];

        let mut candidates = RoaringBitmap::new();
        candidates.insert(0);
        candidates.insert(1);
        candidates.insert(2);
        candidates.insert(3);

        let filtered = filter.filter_documents(&candidates, &paths);
        assert!(filtered.contains(0));
        assert!(!filtered.contains(1));
        assert!(filtered.contains(2));
        assert!(!filtered.contains(3));
        assert_eq!(filtered.len(), 2);
    }

    #[test]
    fn test_dir_segment_fast_paths_match_globset() {
        let cases = [
            "",
            "tests",
            "tests/",
            "tests/a.rs",
            "/tests/a.rs",
            "a/tests",
            "a/tests/",
            "a/tests/b.rs",
            "a/mytests/b.rs",
            "a/tests2/b.rs",
            "a/vendor/x.py",
            "vendor/x.py",
            "a/node_modules/pkg/index.js",
            "a\\tests\\b.rs",
            "a\\vendor\\x.py",
            "src/lib.rs",
        ];

        for patterns in [
            vec!["**/tests/**".to_string()],
            vec![
                "**/tests/**".to_string(),
                "**/vendor/**".to_string(),
                "**/node_modules/**".to_string(),
            ],
        ] {
            let group = CompiledGroup::build(&patterns, "test").unwrap();
            if patterns.len() == 1 {
                assert!(matches!(group, CompiledGroup::DirSegment { .. }));
            } else {
                assert!(matches!(group, CompiledGroup::DirSegments { .. }));
            }
            let filter = PathFilter::new(&[], &patterns).unwrap();
            let mut gs = GlobSetBuilder::new();
            for p in &patterns {
                gs.add(Glob::new(p).unwrap());
            }
            let globset = gs.build().unwrap();

            for path in cases {
                let norm = path.replace('\\', "/");
                let expected_excluded = globset.is_match(&norm);
                assert_eq!(
                    !filter.matches(path),
                    expected_excluded,
                    "parity mismatch for patterns={patterns:?} path={path:?}"
                );
            }
        }
    }
}
