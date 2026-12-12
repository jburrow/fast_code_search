//! Symbol *search* against tree-sitter, over real code: every definition
//! tree-sitter finds must come back from a symbol search for its name,
//! through the whole pipeline (indexing, the symbol name dictionary, the
//! candidate prefilter, saving and loading), with an honest total.
//! [`super::corpus_parity`] checks the parsers; this checks what a user
//! gets. Run by the ripgrep backtest workflow on its pinned corpora:
//!
//! ```bash
//! FCS_PARITY_CORPUS=bench-corpus/tokio:bench-corpus/django \
//!   cargo test --release --lib symbols::search_parity -- --ignored --nocapture
//! ```
//!
//! `FCS_SYMBOL_SAMPLE` names are drawn (default 1,500) with seed
//! `FCS_SEED` (default 1; CI uses the run id on `main`), and searched on
//! an index built in one go and on one saved and loaded again
//! (`FCS_SYMBOL_HISTORIES`, default `build,reload`; `watch` also works).

use super::extractor::SymbolExtractor;
use crate::check::{Corpus, History};
use crate::config::IndexerConfig;
use crate::search::engine::SearchLimits;
use crate::search::parse_query;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// Languages whose symbols come from the fast parsers that
/// `corpus_parity` holds to tree-sitter.
const EXTENSIONS: &[&str] = &[
    "rs", "py", "pyi", "js", "mjs", "cjs", "ts", "mts", "cts", "tsx", "go",
];

/// Definitions the fast path does not see on purpose (as in
/// `corpus_parity`).
const KNOWN_MISSING: &[&str] = &["NEXT_ID"];

fn env_or<T: std::str::FromStr>(key: &str, default: T) -> T {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[test]
#[ignore = "needs FCS_PARITY_CORPUS"]
fn every_definition_is_found_by_symbol_search() {
    let Ok(roots) = std::env::var("FCS_PARITY_CORPUS") else {
        panic!("set FCS_PARITY_CORPUS to a `:`-separated list of folders");
    };
    let roots: Vec<String> = roots
        .split(':')
        .filter(|r| !r.is_empty())
        .map(|r| {
            PathBuf::from(r)
                .canonicalize()
                .unwrap_or_else(|e| panic!("{r}: {e}"))
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let sample: usize = env_or("FCS_SYMBOL_SAMPLE", 1500);
    let seed: u64 = env_or("FCS_SEED", 1);
    let histories = std::env::var("FCS_SYMBOL_HISTORIES").unwrap_or("build,reload".into());
    let config = IndexerConfig {
        paths: roots.clone(),
        ..Default::default()
    };

    let mut failures = Vec::new();
    for history in histories.split(',').filter(|h| !h.is_empty()) {
        let h = match history {
            "build" => History::Build,
            "reload" => History::Reload,
            "watch" => History::Watch,
            other => panic!("unknown history {other:?}"),
        };
        let corpus = Corpus::build_with(&config, h, seed).expect("index the corpus");
        let engine = &corpus.engine;

        // name -> every (display path, 1-based line) tree-sitter defines it at.
        let mut defs: BTreeMap<String, BTreeSet<(String, usize)>> = BTreeMap::new();
        let mut skipped_unsafe = 0usize;
        for id in 0..engine.file_store.len() as u32 {
            let Some(path) = engine.file_store.get_path(id).map(|p| p.to_path_buf()) else {
                continue;
            };
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if !EXTENSIONS.contains(&ext) {
                continue;
            }
            let Ok(src) = std::fs::read_to_string(&path) else {
                continue;
            };
            // Files with a line over 100 KB or extreme nesting get no
            // symbols, on purpose (documented in reference-support.md).
            if crate::utils::tree_sitter_safety_check(&src).is_some() {
                skipped_unsafe += 1;
                continue;
            }
            let Ok((syms, _, _)) =
                SymbolExtractor::new(&path).extract_all_with_refs_tree_sitter(&src)
            else {
                continue;
            };
            let display = engine.make_display_path(&path);
            for s in syms {
                // Short names match half the corpus and say little.
                if s.name.chars().count() < 3 || KNOWN_MISSING.contains(&s.name.as_str()) {
                    continue;
                }
                defs.entry(s.name)
                    .or_default()
                    .insert((display.clone(), s.line + 1));
            }
        }
        // A seeded spread over the names (an LCG over the sorted list).
        let names: Vec<&String> = defs.keys().collect();
        let mut picked = BTreeSet::new();
        let mut x = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        while picked.len() < sample.min(names.len()) {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            picked.insert(names[(x >> 33) as usize % names.len()]);
        }
        let mut checked_defs = 0usize;
        for name in &picked {
            let parsed = parse_query(name);
            let (hits, info) = engine
                .search_symbols_parsed(&parsed, "", "", SearchLimits::exhaustive())
                .expect("symbol search");
            let got: BTreeSet<(String, usize)> = hits
                .iter()
                .map(|m| (m.file_path.clone(), m.line_number))
                .collect();
            let want = &defs[*name];
            checked_defs += want.len();
            let lost: Vec<_> = want.difference(&got).take(3).collect();
            if !lost.is_empty() {
                failures.push(format!(
                    "{history}: symbol search {name:?} misses {} of {} definitions, e.g. {lost:?}",
                    want.difference(&got).count(),
                    want.len()
                ));
            }
            if let Some(total) = info.total_matches {
                if total != hits.len() {
                    failures.push(format!(
                        "{history}: symbol search {name:?} says {total} results and returns {}",
                        hits.len()
                    ));
                }
            }
        }
        eprintln!(
            "{history}: {} files ({skipped_unsafe} without symbols by design), {} names with a definition; searched {} names ({checked_defs} definitions), seed {seed}",
            engine.file_store.len(),
            names.len(),
            picked.len()
        );
    }
    assert!(
        failures.is_empty(),
        "{} problems:\n{}",
        failures.len(),
        failures
            .iter()
            .take(30)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
