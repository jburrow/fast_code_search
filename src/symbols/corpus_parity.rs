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
//! Checked in both directions. It fails when the fast path:
//!
//! - loses a definition tree-sitter finds (same name and line), or stops
//!   early in a file, which is how a derailed parse shows;
//! - reports a definition tree-sitter does not, unless its line declares
//!   that name ([`declares`]: tree-sitter's tags skip trait associated
//!   types, items in macro bodies and nested named function expressions);
//!   anything else is a phantom (`x as *const Notify` once defined a
//!   constant `Notify`);
//! - gives a definition another kind or container, apart from the known
//!   differences below, or reports one twice;
//! - refuses more than 1% of a language's files (the fallback is
//!   tree-sitter, ten times slower).
//!
//! Known differences: Rust `fn`s in a `mod` block are methods to
//! tree-sitter and functions to the fast path; members of a TypeScript
//! type alias's object literal have no container on the fast path;
//! tree-sitter records `x = function x() {}` twice, one inside the other.
//! For Go the definitions must be identical. Minified files (a line over
//! 1,000 bytes) are checked for lost definitions only. References are
//! compared elsewhere (`docs/book/src/reference/reference-support.md`).

use super::extractor::{Symbol, SymbolExtractor, SymbolType};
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

/// Per language: what was compared and what was allowed.
#[derive(Default)]
struct LangStats {
    files: usize,
    fallback: usize,
    minified: usize,
    defs: usize,
    extra: usize,
    extra_declared: usize,
    kind_diff: usize,
    kind_known: usize,
    container_diff: usize,
    container_known: usize,
    duplicates: usize,
}

/// A tree-sitter container without its doubled segments: `init` for the
/// function `init` itself becomes none, `init.init` becomes `init`.
fn undouble(name: &str, container: Option<&str>) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for p in container?.split('.') {
        if parts.last() != Some(&p) {
            parts.push(p);
        }
    }
    if parts.last() == Some(&name) {
        parts.pop();
    }
    (!parts.is_empty()).then(|| parts.join("."))
}

/// Whether `line` declares `name` in `lang`: the test for a definition
/// only the fast path reports.
fn declares(lang: &str, line: &str, name: &str) -> bool {
    let n = regex::escape(name);
    let patterns: Vec<String> = match lang {
        "rust" => vec![
            format!(r"\b(fn|type|struct|enum|union|trait|mod)\s+r?#?{n}\b"),
            format!(r"\b(const|static)\s+(mut\s+)?{n}\s*:"),
            format!(r"macro_rules!\s*{n}\b"),
        ],
        "javascript" | "typescript" => vec![
            format!(r"\bfunction\s*\*?\s*{n}\s*[<(]"),
            format!(r"\b{n}\s*=\s*(async\s+)?function\b"),
            format!(r"\bclass\s+{n}\b"),
        ],
        _ => Vec::new(),
    };
    patterns
        .iter()
        .any(|p| regex::Regex::new(p).is_ok_and(|r| r.is_match(line)))
}

fn lang_of(ext: &str) -> &'static str {
    match ext {
        "rs" => "rust",
        "js" | "mjs" | "cjs" => "javascript",
        "ts" | "mts" | "cts" | "tsx" => "typescript",
        "go" => "go",
        _ => "python",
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
    let mut stats: std::collections::BTreeMap<&'static str, LangStats> = Default::default();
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
            stats.entry(lang_of(ext)).or_default().fallback += 1;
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
        // Definitions the fast path finds that tree-sitter does not
        // (phantoms), and kind or container differences on the same
        // (name, line).
        let want = keys(&ts_syms);
        let lang = lang_of(ext);
        let st = stats.entry(lang).or_default();
        st.files += 1;
        st.defs += want.len();
        // Minified files (a line over 1,000 bytes) are checked for lost
        // definitions only: what counts as a container or a definition in
        // `function(e){var t=...}` soup is not worth a rule.
        let minified = src.lines().any(|l| l.len() > 1000);
        if minified {
            st.minified += 1;
        }
        let lines: Vec<&str> = src.lines().collect();
        // Definitions only the fast path finds: allowed when the line
        // really declares that name (tree-sitter's tags skip some real
        // declarations: trait associated types, items inside macro bodies,
        // nested named function expressions); anything else is a phantom.
        for (name, line) in have.difference(&want).filter(|_| !minified) {
            let text = lines.get(*line).copied().unwrap_or("");
            if declares(lang, text, name) {
                st.extra_declared += 1;
            } else {
                st.extra += 1;
                failures.push(format!(
                    "{display}:{}: phantom definition {name:?} (line: {:?})",
                    line + 1,
                    text.trim()
                ));
            }
        }
        // The same definition twice: symbol search lists it twice, and the
        // second sits inside the first (`init.init`).
        let count = |v: &[Symbol]| {
            let mut m: std::collections::HashMap<(String, usize), usize> = Default::default();
            for s in v {
                *m.entry((s.name.clone(), s.line)).or_default() += 1;
            }
            m
        };
        let (ts_count, fast_count) = (count(&ts_syms), count(&fast_syms));
        for ((name, line), n) in &fast_count {
            if *n > ts_count.get(&(name.clone(), *line)).copied().unwrap_or(1) && !minified {
                st.duplicates += 1;
                failures.push(format!(
                    "{display}:{}: {name:?} defined {n} times on one line",
                    line + 1
                ));
            }
        }
        // Kind and container on the same (name, line).
        let modules: std::collections::HashSet<&str> = fast_syms
            .iter()
            .filter(|s| matches!(s.symbol_type, SymbolType::Module))
            .map(|s| s.name.as_str())
            .collect();
        let types: std::collections::HashSet<&str> = fast_syms
            .iter()
            .filter(|s| matches!(s.symbol_type, SymbolType::Type))
            .map(|s| s.name.as_str())
            .collect();
        let fast_by_key: std::collections::HashMap<(&str, usize), &Symbol> = fast_syms
            .iter()
            .map(|s| ((s.name.as_str(), s.line), s))
            .collect();
        for t in ts_syms.iter().filter(|_| !minified) {
            let Some(f) = fast_by_key.get(&(t.name.as_str(), t.line)) else {
                continue;
            };
            let last = |c: &Option<String>| {
                c.as_deref()
                    .and_then(|c| c.rsplit('.').next())
                    .unwrap_or("")
                    .to_string()
            };
            if format!("{:?}", t.symbol_type) != format!("{:?}", f.symbol_type) {
                // tree-sitter's Rust tags call every `fn` in a block a
                // method, `mod tests { fn .. }` included.
                let rust_mod_fn = lang == "rust"
                    && matches!(t.symbol_type, SymbolType::Method)
                    && matches!(f.symbol_type, SymbolType::Function)
                    && modules.contains(last(&t.container).as_str());
                if rust_mod_fn {
                    st.kind_known += 1;
                } else {
                    st.kind_diff += 1;
                    failures.push(format!(
                        "{display}:{}: {:?} is {:?} by tree-sitter, {:?} by the fast path",
                        t.line + 1,
                        t.name,
                        t.symbol_type,
                        f.symbol_type
                    ));
                }
            }
            if t.container != f.container {
                // Members of a type alias's object literal
                // (`type Consumer = { connect(): .. }`) carry no container
                // on the fast path.
                let alias_member = lang == "typescript"
                    && f.container.is_none()
                    && types.contains(last(&t.container).as_str());
                // tree-sitter records `x = function x() {}` twice and nests
                // one in the other (`init` inside `init`, its locals in
                // `init.init`); the fast path records it once.
                let doubled = matches!(lang, "javascript" | "typescript")
                    && undouble(&t.name, t.container.as_deref()) == f.container;
                if alias_member || doubled {
                    st.container_known += 1;
                } else {
                    st.container_diff += 1;
                    failures.push(format!(
                        "{display}:{}: {:?} is in {:?} by tree-sitter, {:?} by the fast path",
                        t.line + 1,
                        t.name,
                        t.container,
                        f.container
                    ));
                }
            }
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
    for (lang, st) in &stats {
        eprintln!(
            "{lang}: {} files ({} minified, {} by tree-sitter after a refusal), {} definitions; \
             fast-only {} (declared on their line {}), kind differences {} (known {}), \
             container differences {} (known {}), duplicates {}",
            st.files + st.fallback,
            st.minified,
            st.fallback,
            st.defs,
            st.extra + st.extra_declared,
            st.extra_declared,
            st.kind_diff + st.kind_known,
            st.kind_known,
            st.container_diff + st.container_known,
            st.container_known,
            st.duplicates
        );
        // A fast parser that refuses many files is a slow parser: the
        // fallback is tree-sitter (Kubernetes: 1.0 s against 10.6 s).
        let refused = st.fallback as f64 / (st.files + st.fallback).max(1) as f64;
        if refused > 0.01 {
            failures.push(format!(
                "{lang}: the fast path refused {} of {} files ({:.1}%, over 1%)",
                st.fallback,
                st.files + st.fallback,
                refused * 100.0
            ));
        }
    }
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
