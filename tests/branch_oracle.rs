//! Branch views (`branch:`, `changed:`, `-changed:`) against `rg`.
//!
//! A branch layout is a base folder (main) and a branch root whose child
//! folders each hold only the whole files that branch changed or added
//! (see the book's "Branch folders" guide). proptest makes small layouts:
//! a base, one to three branches that replace random base files and add
//! new ones, and a stray file directly in the branch root (in no branch).
//! For a random word and a random branch filter, fcs's hits must be the
//! lines `rg -F -i` finds in exactly the files the guide says the filter
//! covers:
//!
//! | Filter | Files |
//! |---|---|
//! | none | the base |
//! | `branch:NAME` (or a glob) | for each matching branch: its own files, plus the base's files at every path it does not hold |
//! | `changed:NAME` | the files the matching branches hold |
//! | `-changed:NAME` | every file but the matching branches' files: the base, the other branches, and files directly in the branch root (the guide's "Files directly in the branch root") |
//!
//! The file list comes from the layout the test wrote, never from fcs, and
//! rg decides which lines match. Needs `rg` on PATH; without it the test
//! prints a note and passes, unless `FCS_REQUIRE_RG=1` is set.

use fast_code_search::config::{BranchesConfig, IndexerConfig};
use fast_code_search::search::{
    create_progress_broadcaster, run_background_indexer, BackgroundIndexerConfig, IndexingProgress,
    SearchEngine, SearchMode, SearchRequest, SearchSettings,
};
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};

/// Paths a base file or a branch file can have.
const PATHS: &[&str] = &[
    "src/app.py",
    "src/util.py",
    "lib/notes.txt",
    "lib/deep/core.rs",
    "README.md",
];
/// Paths only branches add.
const NEW_PATHS: &[&str] = &["src/added.py", "extra/more.txt"];
const BRANCHES: &[&str] = &["feat-1", "feat-2", "rel-1"];
/// Words lines are made of. None is a file stem, so no filename hit.
const WORDS: &[&str] = &[
    "alpha", "Alpha", "beta", "gamma", "GAMMA", "delta", "rate", "tax_rate", "zeta",
];

/// Lines of text: each line one to three words.
fn body() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop::collection::vec(prop::sample::select(WORDS), 1..4),
        1..5,
    )
    .prop_map(|lines| {
        lines
            .iter()
            .map(|w| w.join(" "))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    })
}

#[derive(Debug, Clone)]
struct Layout {
    base: BTreeMap<&'static str, String>,
    /// Branch name -> path inside the branch -> contents.
    branches: BTreeMap<&'static str, BTreeMap<&'static str, String>>,
    stray: String,
}

fn layout() -> impl Strategy<Value = Layout> {
    let files = |paths: &'static [&'static str]| {
        prop::collection::btree_map(prop::sample::select(paths), body(), 0..paths.len() + 1)
    };
    let branch = (files(PATHS), files(NEW_PATHS)).prop_map(|(mut a, b)| {
        a.extend(b);
        a
    });
    (
        prop::collection::btree_map(prop::sample::select(PATHS), body(), 1..PATHS.len() + 1),
        prop::collection::btree_map(
            prop::sample::select(BRANCHES),
            branch,
            1..BRANCHES.len() + 1,
        ),
        body(),
    )
        .prop_map(|(base, mut branches, stray)| {
            // An empty branch folder is not written to disk; keep one file.
            for files in branches.values_mut() {
                if files.is_empty() {
                    files.insert(NEW_PATHS[0], "beta\n".into());
                }
            }
            Layout {
                base,
                branches,
                stray,
            }
        })
}

#[derive(Debug, Clone)]
enum Filter {
    None,
    Branch(Vec<String>),
    Changed(String),
    NotChanged(String),
}

impl Filter {
    fn text(&self) -> String {
        match self {
            Filter::None => String::new(),
            Filter::Branch(names) => names
                .iter()
                .map(|n| format!(" branch:{n}"))
                .collect::<String>(),
            Filter::Changed(n) => format!(" changed:{n}"),
            Filter::NotChanged(n) => format!(" -changed:{n}"),
        }
    }
}

fn filter() -> impl Strategy<Value = Filter> {
    let name = prop::sample::select(vec!["feat-1", "feat-2", "rel-1", "*", "feat-*"]);
    prop_oneof![
        Just(Filter::None),
        prop::collection::vec(name.clone(), 1..3)
            .prop_map(|n| Filter::Branch(n.into_iter().map(String::from).collect())),
        name.clone().prop_map(|n| Filter::Changed(n.into())),
        name.prop_map(|n| Filter::NotChanged(n.into())),
    ]
}

/// The branches a name or glob matches.
fn matching<'a>(layout: &'a Layout, pattern: &str) -> Vec<&'a str> {
    layout
        .branches
        .keys()
        .copied()
        .filter(|b| match pattern.strip_suffix('*') {
            Some(prefix) => b.starts_with(prefix),
            None => *b == pattern,
        })
        .collect()
}

/// The files (as displayed: `main/...`, `branches/NAME/...`) a filter
/// covers, per the guide. `None` when a name matches no branch (an error).
fn covered(layout: &Layout, filter: &Filter) -> Option<BTreeSet<String>> {
    let base = |p: &str| format!("main/{p}");
    let own = |b: &str, p: &str| format!("branches/{b}/{p}");
    let mut out = BTreeSet::new();
    match filter {
        Filter::None => out.extend(layout.base.keys().map(|p| base(p))),
        Filter::Branch(names) => {
            for n in names {
                let m = matching(layout, n);
                if m.is_empty() {
                    return None;
                }
                for b in m {
                    let files = &layout.branches[b];
                    out.extend(files.keys().map(|p| own(b, p)));
                    out.extend(
                        layout
                            .base
                            .keys()
                            .filter(|p| !files.contains_key(*p))
                            .map(|p| base(p)),
                    );
                }
            }
        }
        Filter::Changed(n) => {
            let m = matching(layout, n);
            if m.is_empty() {
                return None;
            }
            for b in m {
                out.extend(layout.branches[b].keys().map(|p| own(b, p)));
            }
        }
        Filter::NotChanged(n) => {
            let m = matching(layout, n);
            if m.is_empty() {
                return None;
            }
            out.extend(layout.base.keys().map(|p| base(p)));
            out.insert("branches/stray.txt".into());
            for (b, files) in &layout.branches {
                if !m.contains(b) {
                    out.extend(files.keys().map(|p| own(b, p)));
                }
            }
        }
    }
    Some(out)
}

fn write(layout: &Layout, root: &Path) {
    let put = |rel: String, body: &str| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    for (p, body) in &layout.base {
        put(format!("main/{p}"), body);
    }
    for (b, files) in &layout.branches {
        for (p, body) in files {
            put(format!("branches/{b}/{p}"), body);
        }
    }
    put("branches/stray.txt".into(), &layout.stray);
}

/// `rg -F -i` over `files` (relative to `root`): (file, line) of each hit.
fn rg_hits(root: &Path, files: &BTreeSet<String>, word: &str) -> BTreeSet<(String, usize)> {
    if files.is_empty() {
        return BTreeSet::new();
    }
    let out = Command::new("rg")
        .current_dir(root)
        .args([
            "--no-config",
            "-F",
            "-i",
            "-n",
            "--with-filename",
            "--no-heading",
            "--color",
            "never",
            "-e",
            word,
            "--",
        ])
        .args(files)
        .output()
        .expect("running rg");
    assert!(
        matches!(out.status.code(), Some(0) | Some(1)),
        "rg failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| {
            let mut parts = l.splitn(3, ':');
            let file = parts.next().unwrap().replace('\\', "/");
            let line = parts.next().unwrap().parse().unwrap();
            (file, line)
        })
        .collect()
}

fn index(config: &IndexerConfig) -> Arc<RwLock<SearchEngine>> {
    let engine = Arc::new(RwLock::new(SearchEngine::new()));
    run_background_indexer(BackgroundIndexerConfig {
        indexer_config: config.clone(),
        engine: engine.clone(),
        progress: Arc::new(RwLock::new(IndexingProgress::default())),
        progress_tx: create_progress_broadcaster(),
        shutdown: Arc::new(AtomicBool::new(false)),
    });
    engine
}

fn rg_available() -> bool {
    let ok = Command::new("rg").arg("--version").output().is_ok();
    if !ok {
        assert!(
            std::env::var_os("FCS_REQUIRE_RG").is_none(),
            "FCS_REQUIRE_RG is set but rg is not on PATH"
        );
        eprintln!("note: rg not on PATH, branch oracle skipped");
    }
    ok
}

fn check(layout: &Layout, word: &str, filter: &Filter) -> Result<(), TestCaseError> {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    write(layout, &root);
    let main = root.join("main").to_string_lossy().into_owned();
    let mut config = IndexerConfig {
        paths: vec![main.clone()],
        watch: false,
        branches: Some(BranchesConfig {
            root: root.join("branches").to_string_lossy().into_owned(),
            base: Some(main),
            symbols: false,
            rescan_secs: 0,
        }),
        ..Default::default()
    };
    config.include_branch_roots();
    let engine = index(&config);
    let engine = engine.read().unwrap();

    let query = format!("{word}{}", filter.text());
    let req = SearchRequest {
        query: query.clone(),
        mode: SearchMode::Text,
        max_results: 10_000,
        ..Default::default()
    };
    let limits = req.limits(&SearchSettings::default(), None).unwrap();
    let result = engine.run(&req, limits);
    let Some(files) = covered(layout, filter) else {
        prop_assert!(
            result.is_err(),
            "{query:?} names no branch and must be an error, got {:?}",
            result.map(|o| o.matches.len())
        );
        return Ok(());
    };
    let out = result.map_err(|e| TestCaseError::fail(format!("{query:?}: {e}")))?;
    let got: BTreeSet<(String, usize)> = out
        .matches
        .iter()
        .filter(|m| m.line_number > 0)
        .map(|m| (m.file_path.replace('\\', "/"), m.line_number))
        .collect();
    let want = rg_hits(&root, &files, word);
    if got != want {
        let missing: Vec<_> = want.difference(&got).take(10).collect();
        let extra: Vec<_> = got.difference(&want).take(10).collect();
        return Err(TestCaseError::fail(format!(
            "{query:?}: {} hits, rg {}; missing {missing:?}; extra {extra:?}\nfiles covered: {files:?}",
            got.len(),
            want.len()
        )));
    }
    prop_assert_eq!(
        out.info.total_matches,
        Some(got.len()),
        "total for {:?}",
        query
    );
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn branch_views_match_rg_over_the_files_they_cover(
        layout in layout(),
        word in prop::sample::select(WORDS),
        filter in filter(),
    ) {
        if !rg_available() {
            return Ok(());
        }
        check(&layout, word, &filter)?;
    }
}
