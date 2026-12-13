//! Symbols by name, one row per definition: what an editor's workspace
//! symbol search (VS Code's `WorkspaceSymbolProvider`, LSP
//! `workspace/symbol`) needs. Unlike symbol mode of `/api/search`, which
//! lists matching *lines*, each result is a definition with its name, kind,
//! container and the range of its name.
//!
//! Every matching symbol is scored from the index alone (name match,
//! kind, file); only the page returned reads files, to place each name in
//! its line in characters and UTF-16 units. The total is exact.

use super::text::{contains_case_insensitive, AsciiCiNeedle};
use super::SearchEngine;
use crate::search::fold::fold_str;
use crate::search::ranking::RankingWeights;
use crate::symbols::SymbolType;
use anyhow::Result;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BinaryHeap;

/// A name holding the query's letters in order but not as one piece
/// (`srchEng` in `SearchEngine`) ranks below every name that holds it whole.
const FUZZY_NAME: f64 = 0.5;

/// What to look for.
#[derive(Debug, Clone, Default)]
pub struct SymbolQuery {
    /// The name, or part of it.
    pub text: String,
    /// Compare case exactly (default: ignore it).
    pub case_sensitive: bool,
    /// Also match names that hold the query's letters in order with other
    /// letters between (`srchEng` finds `SearchEngine`). Case is ignored.
    pub fuzzy: bool,
    /// Only these kinds (empty: all).
    pub kinds: Vec<SymbolType>,
    /// Semicolon-separated globs a file must match / must not match.
    pub include: String,
    pub exclude: String,
    pub offset: usize,
    pub limit: usize,
}

/// One definition.
#[derive(Debug, Clone, PartialEq)]
pub struct FoundSymbol {
    pub file_id: u32,
    pub name: String,
    pub kind: SymbolType,
    /// The definitions it sits inside, joined with `.`.
    pub container: Option<String>,
    /// The path as search results show it.
    pub file_path: String,
    /// 0-based.
    pub line: usize,
    /// Where the name starts and ends in its line: bytes, characters
    /// (Unicode scalar values) and UTF-16 code units, 0-based, end
    /// exclusive.
    pub byte_column: usize,
    pub column: usize,
    pub end_column: usize,
    pub column_utf16: usize,
    pub end_column_utf16: usize,
    /// False when the file changed since it was indexed and the name is no
    /// longer where the index says: the position is the indexed one.
    pub position_current: bool,
    pub score: f64,
}

/// A page of definitions, best first.
#[derive(Debug, Clone, Default)]
pub struct FoundSymbols {
    pub symbols: Vec<FoundSymbol>,
    /// Every matching definition, on every page.
    pub total: usize,
    /// The index was still being built: files not indexed yet could not
    /// match, so `total` counts only those indexed so far.
    pub indexing: bool,
}

/// A match's place in the ranking: higher score first, then path, line,
/// column (the order symbol search uses).
struct Ranked<'a> {
    score: f32,
    path: &'a [u8],
    file: u32,
    index: u32,
    line: u32,
    column: u32,
}

impl Ranked<'_> {
    fn cmp_rank(&self, other: &Self) -> Ordering {
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.path.cmp(other.path))
            .then_with(|| self.file.cmp(&other.file))
            .then_with(|| self.line.cmp(&other.line))
            .then_with(|| self.column.cmp(&other.column))
            .then_with(|| self.index.cmp(&other.index))
    }
}

// The heap keeps the worst of the best at the top.
impl PartialEq for Ranked<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_rank(other) == Ordering::Equal
    }
}
impl Eq for Ranked<'_> {}
impl PartialOrd for Ranked<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Ranked<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_rank(other)
    }
}

/// Whether `needle`'s characters appear in `haystack` in order.
fn is_subsequence(haystack: &str, needle: &str) -> bool {
    let mut want = needle.chars().peekable();
    for c in haystack.chars() {
        match want.peek() {
            None => return true,
            Some(&w) if w == c => {
                want.next();
            }
            Some(_) => {}
        }
    }
    want.peek().is_none()
}

impl SearchEngine {
    /// Definitions whose name matches `q`, best first, one per definition.
    pub fn find_symbols(&self, q: &SymbolQuery) -> Result<FoundSymbols> {
        let query = q.text.trim();
        let mut out = FoundSymbols {
            indexing: self.building,
            ..Default::default()
        };
        if query.is_empty() {
            return Ok(out);
        }
        let query_lower = fold_str(query).into_owned();
        // Fuzzy matching ignores case: `srcheng` should find `SearchEngine`.
        let fuzzy = q.fuzzy && !q.case_sensitive;
        // Built once: names are checked one by one, in every file the
        // dictionary does not cover yet (files changed since it was built).
        let ascii_needle = (!q.case_sensitive && query_lower.is_ascii())
            .then(|| AsciiCiNeedle::new(query_lower.as_bytes()));
        let matches = |name: &str| -> Option<f64> {
            let w = &RankingWeights::DEFAULT;
            // An ASCII name folds to its ASCII lowercase: compare without
            // folding it.
            if let (Some(needle), true) = (&ascii_needle, name.is_ascii()) {
                let (n, ql) = (name.as_bytes(), query_lower.as_bytes());
                if n.eq_ignore_ascii_case(ql) {
                    return Some(w.symbol_exact_name);
                }
                if n.len() > ql.len() && n[..ql.len()].eq_ignore_ascii_case(ql) {
                    return Some(w.symbol_prefix_name);
                }
                if needle.contains_bytes(n) {
                    return Some(1.0);
                }
                if !fuzzy {
                    return None;
                }
            }
            let lower = fold_str(name);
            if q.case_sensitive {
                if name == query {
                    return Some(w.symbol_exact_name);
                }
                if name.starts_with(query) {
                    return Some(w.symbol_prefix_name);
                }
                return name.contains(query).then_some(1.0);
            }
            if *lower == *query_lower {
                Some(w.symbol_exact_name)
            } else if lower.starts_with(query_lower.as_str()) {
                Some(w.symbol_prefix_name)
            } else if contains_case_insensitive(name, &query_lower) {
                Some(1.0)
            } else if fuzzy && is_subsequence(&lower, &query_lower) {
                Some(FUZZY_NAME)
            } else {
                None
            }
        };

        // The files that may define a matching name: the dictionary's,
        // plus every file it does not describe yet.
        let num_files = self.symbol_cache.len();
        let hits = if fuzzy {
            Some(
                self.symbol_names
                    .names_where(|n| is_subsequence(n, &query_lower)),
            )
        } else {
            self.symbol_names.matching_names(&query_lower)
        };
        let files: roaring::RoaringBitmap = match hits {
            Some(hits) => {
                let mut files = self.symbol_names.unindexed(num_files);
                for hit in hits {
                    files.extend(hit.files.iter().copied());
                }
                files
            }
            None => (0..num_files as u32).collect(),
        };
        let parsed = crate::search::query_syntax::ParsedQuery::default();
        let filter = super::text::merged_path_filter(&parsed, &q.include, &q.exclude)?;
        let files = self.apply_path_filter(Cow::Owned(files), &filter);

        let keep = q.offset.saturating_add(q.limit);
        let mut best: BinaryHeap<Ranked<'_>> = BinaryHeap::with_capacity(keep.min(1 << 16) + 1);
        let w = &RankingWeights::DEFAULT;
        for file in files.iter() {
            let Some(symbols) = self.symbol_cache.get(file) else {
                continue;
            };
            let meta = self.get_file_metadata(file);
            let file_score = meta.base_score.max(0.1) as f64;
            let rust = meta.qualified_bytes().ends_with(b".rs");
            for (index, s) in symbols.iter().enumerate() {
                if s.symbol_type == SymbolType::FileName
                    || (!q.kinds.is_empty() && !q.kinds.contains(&s.symbol_type))
                {
                    continue;
                }
                let Some(name_factor) = matches(s.name) else {
                    continue;
                };
                let kind_factor = match s.symbol_type {
                    SymbolType::Variable | SymbolType::Constant => w.symbol_value_kind,
                    // A Rust `impl` block: the reader asking for `Runtime`
                    // wants the struct first.
                    SymbolType::Class if rust => w.symbol_impl_kind,
                    _ => 1.0,
                };
                out.total += 1;
                if keep == 0 {
                    continue;
                }
                let ranked = Ranked {
                    score: (name_factor * kind_factor * file_score) as f32,
                    path: meta.qualified_bytes(),
                    file,
                    index: index as u32,
                    line: s.line as u32,
                    column: s.column as u32,
                };
                if best.len() < keep {
                    best.push(ranked);
                } else if best.peek().is_some_and(|worst| ranked < *worst) {
                    best.pop();
                    best.push(ranked);
                }
            }
        }

        let page: Vec<Ranked<'_>> = best.into_sorted_vec().into_iter().skip(q.offset).collect();
        out.symbols = page.iter().filter_map(|r| self.found_symbol(r)).collect();
        Ok(out)
    }

    /// The row for one ranked match: its file read to place the name.
    fn found_symbol(&self, r: &Ranked<'_>) -> Option<FoundSymbol> {
        let s = self
            .symbol_cache
            .get(r.file)?
            .iter()
            .nth(r.index as usize)?;
        let file = self.file_store.get(r.file);
        let path = file
            .as_ref()
            .map(|f| self.make_display_path(&f.path))
            .unwrap_or_default();
        let content = file.as_ref().and_then(|f| f.as_str().ok());
        let line_text = content
            .as_deref()
            .and_then(|c| line_at(c, s.line))
            .unwrap_or("");
        let len = s.name.len();
        let (byte_column, position_current) =
            if line_text.get(s.column..s.column + len) == Some(s.name) {
                (s.column, true)
            } else if let Some(at) = line_text.find(s.name) {
                (at, true)
            } else {
                (s.column, false)
            };
        let (column, column_utf16) = if position_current {
            let before = &line_text[..byte_column];
            (before.chars().count(), before.encode_utf16().count())
        } else {
            (s.column, s.column)
        };
        let end_column = column + s.name.chars().count();
        let end_column_utf16 = column_utf16 + s.name.encode_utf16().count();
        Some(FoundSymbol {
            file_id: r.file,
            name: s.name.to_string(),
            kind: s.symbol_type,
            container: s.container.map(str::to_string),
            file_path: path,
            line: s.line,
            byte_column,
            column,
            end_column,
            column_utf16,
            end_column_utf16,
            position_current,
            score: f64::from(r.score),
        })
    }
}

/// Line `n` (0-based) of `content`, without its line ending.
fn line_at(content: &str, n: usize) -> Option<&str> {
    let mut start = 0;
    for _ in 0..n {
        start += memchr::memchr(b'\n', &content.as_bytes()[start..])? + 1;
    }
    let rest = &content[start..];
    let end = memchr::memchr(b'\n', rest.as_bytes()).unwrap_or(rest.len());
    Some(rest[..end].strip_suffix('\r').unwrap_or(&rest[..end]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subsequence() {
        assert!(is_subsequence("searchengine", "srcheng"));
        assert!(is_subsequence("abc", ""));
        assert!(!is_subsequence("abc", "acb"));
    }

    #[test]
    fn lines() {
        let c = "a\r\nbé\nc";
        assert_eq!(line_at(c, 0), Some("a"));
        assert_eq!(line_at(c, 1), Some("bé"));
        assert_eq!(line_at(c, 2), Some("c"));
        assert_eq!(line_at(c, 3), None);
    }
}

#[cfg(test)]
mod engine_tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn engine(files: &[(&str, &str)], finalize: bool) -> (TempDir, SearchEngine) {
        let dir = TempDir::new().unwrap();
        let mut engine = SearchEngine::new();
        for (name, text) in files {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            engine.index_file(&path).unwrap();
        }
        if finalize {
            engine.finalize();
        }
        (dir, engine)
    }

    fn query(text: &str) -> SymbolQuery {
        SymbolQuery {
            text: text.into(),
            limit: 50,
            ..Default::default()
        }
    }

    const SERVER: &str = "pub struct Server;\n\nimpl Server {\n    pub fn serve(&self) {}\n}\n\
                          // é😀\npub fn make_server() -> Server { Server }\n";
    const MODEL: &str =
        "class Model:\n    def save(self):\n        pass\n\n# é😀 serve\nserve = 1\n";

    #[test]
    fn one_row_per_definition_with_kind_container_and_columns() {
        for finalize in [true, false] {
            let (_d, e) = engine(
                &[("src/server.rs", SERVER), ("app/model.py", MODEL)],
                finalize,
            );
            let found = e.find_symbols(&query("serve")).unwrap();
            let rows: Vec<_> = found
                .symbols
                .iter()
                .map(|s| {
                    (
                        s.name.as_str(),
                        s.kind,
                        s.container.as_deref(),
                        s.file_path.rsplit('/').next().unwrap(),
                    )
                })
                .collect();
            // Exact names first (the method before the module variable),
            // then the prefix match `Server` and its impl, then `make_server`.
            assert_eq!(found.total, 5, "{rows:?}");
            assert_eq!(
                rows[..2],
                [
                    ("serve", SymbolType::Method, Some("Server"), "server.rs"),
                    ("serve", SymbolType::Constant, None, "model.py"),
                ],
                "finalize={finalize}"
            );
            assert_eq!(rows[4].0, "make_server");
            let make = &found.symbols[4];
            assert_eq!((make.line, make.byte_column), (6, 7));
            assert_eq!((make.column, make.end_column), (7, 18));
            assert!(make.position_current);
        }
    }

    #[test]
    fn columns_are_counted_in_characters_and_utf16() {
        let (_d, e) = engine(&[("a.py", "x = 1\nz = '😀'; y_long = 2\n")], true);
        let found = e.find_symbols(&query("y_long")).unwrap();
        let s = &found.symbols[0];
        assert_eq!(s.line, 1);
        assert_eq!((s.byte_column, s.column, s.column_utf16), (12, 9, 10));
        assert_eq!((s.end_column, s.end_column_utf16), (15, 16));
    }

    #[test]
    fn pages_count_every_match_and_filter_by_kind_and_path() {
        let (_d, e) = engine(&[("src/server.rs", SERVER), ("app/model.py", MODEL)], true);
        let mut q = query("serve");
        q.limit = 2;
        let first = e.find_symbols(&q).unwrap();
        q.offset = 2;
        let second = e.find_symbols(&q).unwrap();
        assert_eq!((first.total, second.total), (5, 5));
        let all = e.find_symbols(&query("serve")).unwrap().symbols;
        assert_eq!(first.symbols, all[..2]);
        assert_eq!(second.symbols, all[2..4]);

        let mut q = query("serve");
        q.kinds = vec![SymbolType::Function, SymbolType::Method];
        let names: Vec<_> = e
            .find_symbols(&q)
            .unwrap()
            .symbols
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, ["serve", "make_server"]);

        let mut q = query("serve");
        q.include = "app/**".into();
        assert_eq!(e.find_symbols(&q).unwrap().total, 1);
    }

    #[test]
    fn case_and_fuzzy() {
        let (_d, e) = engine(&[("src/server.rs", SERVER)], true);
        let mut q = query("Server");
        q.case_sensitive = true;
        assert_eq!(
            e.find_symbols(&q).unwrap().total,
            2,
            "the struct and its impl"
        );
        q.text = "mkserver".into();
        assert_eq!(e.find_symbols(&q).unwrap().total, 0);
        q.case_sensitive = false;
        q.fuzzy = true;
        let found = e.find_symbols(&q).unwrap();
        assert_eq!(found.symbols[0].name, "make_server");
        // A whole match outranks a fuzzy one.
        q.text = "serve".into();
        let found = e.find_symbols(&q).unwrap();
        assert_eq!(found.symbols.last().unwrap().name, "make_server");
        assert!(e.find_symbols(&query("  ")).unwrap().symbols.is_empty());
    }

    #[test]
    fn a_changed_file_keeps_its_indexed_position_and_says_so() {
        let (d, e) = engine(&[("a.py", "def alpha():\n    pass\n")], true);
        fs::write(d.path().join("a.py"), "# moved\n").unwrap();
        let found = e.find_symbols(&query("alpha")).unwrap();
        assert_eq!(found.total, 1, "still listed, never dropped");
        assert!(!found.symbols[0].position_current);
    }
}
