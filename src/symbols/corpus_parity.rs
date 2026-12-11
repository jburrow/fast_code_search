//! The single-pass Rust, Python, JavaScript, TypeScript and Go extractors
//! (`rs_fast`, `py_fast`, `js_fast`, `ts_fast`, `go_fast`) against the tree-sitter path
//! they replace, over real code. Run by the ripgrep backtest workflow on its
//! pinned corpora:
//!
//! ```bash
//! FCS_PARITY_CORPUS=bench-corpus/tokio:bench-corpus/django:bench-corpus/express:bench-corpus/nest:bench-corpus/kubernetes \
//!   cargo test --release --lib symbols::corpus_parity -- --ignored
//! ```
//!
//! It fails when the fast path loses a definition that tree-sitter finds
//! (same name and line), or when it stops early in a file, which is how a
//! derailed parse shows (the rest of the file's symbols missing). For Go
//! the definitions must be identical, kinds and containers included. Kinds,
//! spans and references are allowed to differ: the known differences are
//! listed in `docs/book/src/reference/reference-support.md`.

use super::extractor::{Symbol, SymbolExtractor};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Definitions the fast path does not see, on purpose: items inside the
/// body of a scoped macro that is not a `{ }` item list
/// (`crate::loom::lazy_static! { static ref NEXT_ID ... }`).
const KNOWN_MISSING: &[(&str, &str)] = &[("tokio/src/runtime/task/id.rs", "NEXT_ID")];

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            if p.file_name().is_some_and(|n| n != ".git") {
                walk(&p, out);
            }
        } else if ft.is_file()
            && matches!(
                p.extension().and_then(|s| s.to_str()),
                Some(
                    "rs" | "py"
                        | "pyi"
                        | "pyw"
                        | "js"
                        | "mjs"
                        | "cjs"
                        | "ts"
                        | "mts"
                        | "cts"
                        | "tsx"
                        | "go"
                )
            )
        {
            out.push(p);
        }
    }
}

fn keys(v: &[Symbol]) -> BTreeSet<(String, usize)> {
    v.iter().map(|s| (s.name.clone(), s.line)).collect()
}

#[test]
#[ignore = "needs FCS_PARITY_CORPUS"]
fn fast_extractors_lose_no_definitions() {
    let Ok(roots) = std::env::var("FCS_PARITY_CORPUS") else {
        panic!("set FCS_PARITY_CORPUS to a `:`-separated list of folders");
    };
    let mut files = Vec::new();
    for root in roots.split(':').filter(|r| !r.is_empty()) {
        walk(Path::new(root), &mut files);
    }
    files.sort();
    assert!(
        !files.is_empty(),
        "no .rs/.py/.js/.ts/.go files under {roots}"
    );
    let (mut fast, mut fallback) = (0usize, 0usize);
    let mut failures = Vec::new();
    for f in &files {
        let Ok(src) = std::fs::read_to_string(f) else {
            continue;
        };
        let ext = f.extension().and_then(|e| e.to_str()).unwrap_or("");
        let res = match ext {
            "rs" => super::rs_fast::extract_rust_source(&src, true),
            "js" | "mjs" | "cjs" => super::js_fast::extract_js_source(&src, true),
            "ts" | "mts" | "cts" => super::ts_fast::extract_ts_source(&src, false, true),
            "tsx" => super::ts_fast::extract_ts_source(&src, true, true),
            "go" => super::go_fast::extract_go_source(&src, true),
            _ => super::py_fast::extract_python_source(&src, true),
        };
        let Some((fast_syms, fast_imps, _)) = res else {
            fallback += 1;
            continue;
        };
        fast += 1;
        let (ts_syms, ts_imps, _) = SymbolExtractor::new(f)
            .extract_all_with_refs_tree_sitter(&src)
            .expect("tree-sitter extraction");
        let have = keys(&fast_syms);
        let display = f.display().to_string();
        let lost: Vec<_> = keys(&ts_syms)
            .into_iter()
            .filter(|k| !have.contains(k))
            .filter(|(name, _)| {
                !KNOWN_MISSING
                    .iter()
                    .any(|(suffix, n)| n == name && display.ends_with(suffix))
            })
            .collect();
        if !lost.is_empty() {
            failures.push(format!("{display}: lost defs {lost:?}"));
        }
        if ext == "go" {
            let full = |v: &[Symbol]| -> BTreeSet<(String, usize, String, Option<String>)> {
                v.iter()
                    .map(|s| {
                        let kind = format!("{:?}", s.symbol_type);
                        (s.name.clone(), s.line, kind, s.container.clone())
                    })
                    .collect()
            };
            let (want, have) = (full(&ts_syms), full(&fast_syms));
            if want != have {
                let extra: Vec<_> = have.difference(&want).take(3).collect();
                let lost: Vec<_> = want.difference(&have).take(3).collect();
                failures.push(format!(
                    "{display}: Go defs differ: lost {lost:?} extra {extra:?}"
                ));
            }
        }
        if matches!(ext, "ts" | "mts" | "cts" | "tsx" | "js" | "mjs" | "cjs") {
            let have_imps: BTreeSet<&str> = fast_imps.iter().map(|i| i.path.as_str()).collect();
            let want_imps: BTreeSet<&str> = ts_imps.iter().map(|i| i.path.as_str()).collect();
            if have_imps != want_imps {
                failures.push(format!(
                    "{display}: import diff fast={have_imps:?} ts={want_imps:?}"
                ));
            }
        }
    }
    eprintln!(
        "{} files: {fast} by the fast path, {fallback} by tree-sitter after a fast-path refusal",
        files.len()
    );
    assert!(
        failures.is_empty(),
        "{} files lose definitions that tree-sitter finds:\n{}",
        failures.len(),
        failures
            .iter()
            .take(30)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
