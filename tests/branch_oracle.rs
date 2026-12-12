//! Branch views (`branch:`, `changed:`, `-changed:`) against `rg`.
//!
//! A branch layout is a base folder (main) and a branch root whose child
//! folders each hold only the whole files that branch changed or added
//! (see the book's "Branch folders" guide). proptest makes small layouts:
//! a base, up to three branches that replace random base files and add
//! new ones, and sometimes a stray file directly in the branch root (in no
//! branch).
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
//! rg decides which lines match.
//!
//! A second test changes the layout while the real watch loop runs: each
//! step rewrites the tree into a new random layout (base files changed,
//! added and deleted through the watcher; branch files and whole branch
//! folders through the timed branch rescan, every second here). After each
//! step every word under every filter must converge to rg's answer. Seeded
//! by `FCS_SEED` (default 1); the seed is printed on failure. Needs `rg` on PATH; without it the test
//! prints a note and passes, unless `FCS_REQUIRE_RG=1` is set.

use fast_code_search::config::{BranchesConfig, IndexerConfig};
use fast_code_search::search::{
    create_progress_broadcaster, run_background_indexer, watch_loop, BackgroundIndexerConfig,
    IndexingProgress, SearchEngine, SearchMode, SearchRequest, SearchSettings, WatchLoopConfig,
};
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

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
    /// A file directly in the branch root, in no branch (not always).
    stray: Option<String>,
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
            0..BRANCHES.len() + 1,
        ),
        prop::option::of(body()),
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
            if layout.stray.is_some() {
                out.insert("branches/stray.txt".into());
            }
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
    // The branch root exists even with no branch in it.
    std::fs::create_dir_all(root.join("branches")).unwrap();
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
    if let Some(stray) = &layout.stray {
        put("branches/stray.txt".into(), stray);
    }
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

fn layout_config(root: &Path, watch: bool, rescan_secs: u64) -> IndexerConfig {
    let main = root.join("main").to_string_lossy().into_owned();
    let mut config = IndexerConfig {
        paths: vec![main.clone()],
        watch,
        branches: Some(BranchesConfig {
            root: root.join("branches").to_string_lossy().into_owned(),
            base: Some(main),
            symbols: false,
            rescan_secs,
        }),
        ..Default::default()
    };
    config.include_branch_roots();
    config
}

/// Compare one search with rg: `Err` describes the difference.
fn compare(
    engine: &SearchEngine,
    root: &Path,
    layout: &Layout,
    word: &str,
    filter: &Filter,
) -> Result<(), String> {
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
        return match result {
            Err(_) => Ok(()),
            Ok(o) => Err(format!(
                "{query:?} names no branch and must be an error, got {} hits",
                o.matches.len()
            )),
        };
    };
    let out = result.map_err(|e| format!("{query:?}: {e}"))?;
    let got: BTreeSet<(String, usize)> = out
        .matches
        .iter()
        .filter(|m| m.line_number > 0)
        .map(|m| (m.file_path.replace('\\', "/"), m.line_number))
        .collect();
    let want = rg_hits(root, &files, word);
    if got != want {
        let missing: Vec<_> = want.difference(&got).take(10).collect();
        let extra: Vec<_> = got.difference(&want).take(10).collect();
        return Err(format!(
            "{query:?}: {} hits, rg {}; missing {missing:?}; extra {extra:?}\nfiles covered: {files:?}",
            got.len(),
            want.len()
        ));
    }
    if out.info.total_matches != Some(got.len()) {
        return Err(format!(
            "{query:?}: total {:?}, listed {}",
            out.info.total_matches,
            got.len()
        ));
    }
    Ok(())
}

fn check(layout: &Layout, word: &str, filter: &Filter) -> Result<(), TestCaseError> {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    write(layout, &root);
    let engine = index(&layout_config(&root, false, 0));
    let engine = engine.read().unwrap();
    compare(&engine, &root, layout, word, filter).map_err(TestCaseError::fail)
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

/// Every filter worth asking about `layout`: none, all, and each branch
/// (existing or gone) by name in each view, plus a glob.
fn filters(layout: &Layout) -> Vec<Filter> {
    let mut out = vec![
        Filter::None,
        Filter::Branch(vec!["*".into()]),
        Filter::Changed("*".into()),
        Filter::Branch(vec!["feat-*".into()]),
    ];
    let _ = layout;
    for b in BRANCHES {
        out.push(Filter::Branch(vec![b.to_string()]));
        out.push(Filter::Changed(b.to_string()));
        out.push(Filter::NotChanged(b.to_string()));
    }
    out
}

/// Rewrite the tree under `root` from `old` into `new`: delete files `new`
/// lacks (and branch folders it lacks), write files whose text changed.
fn rewrite(root: &Path, old: &Layout, new: &Layout) {
    let paths = |l: &Layout| -> BTreeMap<String, String> {
        let mut m: BTreeMap<String, String> = l
            .base
            .iter()
            .map(|(p, b)| (format!("main/{p}"), b.clone()))
            .collect();
        for (b, files) in &l.branches {
            for (p, body) in files {
                m.insert(format!("branches/{b}/{p}"), body.clone());
            }
        }
        if let Some(stray) = &l.stray {
            m.insert("branches/stray.txt".into(), stray.clone());
        }
        m
    };
    let (before, after) = (paths(old), paths(new));
    for rel in before.keys().filter(|r| !after.contains_key(*r)) {
        std::fs::remove_file(root.join(rel)).unwrap();
    }
    for b in old
        .branches
        .keys()
        .filter(|b| !new.branches.contains_key(*b))
    {
        std::fs::remove_dir_all(root.join("branches").join(b)).unwrap();
    }
    for (rel, body) in &after {
        if before.get(rel) != Some(body) {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
    }
}

#[test]
fn branch_views_follow_rescans_and_watched_base_changes() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
    if !rg_available() {
        return;
    }
    let seed: u64 = std::env::var("FCS_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let mut bytes = [0u8; 32];
    bytes[..8].copy_from_slice(&seed.to_le_bytes());
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::from_seed(RngAlgorithm::ChaCha, &bytes),
    );
    let mut next = || layout().new_tree(&mut runner).unwrap().current();

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let mut current = next();
    write(&current, &root);
    let config = layout_config(&root, true, 1);
    let engine = index(&config);
    let shutdown = Arc::new(AtomicBool::new(false));
    let watcher = watch_loop::start_watcher(&config).expect("watcher");
    let cfg = WatchLoopConfig {
        indexer: config.clone(),
        engine: engine.clone(),
        shutdown: shutdown.clone(),
        batch_window: watch_loop::DEFAULT_BATCH_WINDOW,
    };
    let watch = std::thread::spawn(move || watch_loop::run(watcher, cfg));

    let mut failure = None;
    for step in 0..8 {
        if step > 0 {
            let new = next();
            rewrite(&root, &current, &new);
            current = new;
        }
        // Converge: the rescan runs every second, the watcher within its
        // batch window; macOS can deliver events seconds late.
        let deadline = Instant::now() + Duration::from_secs(30);
        let last = loop {
            let differences: Vec<String> = {
                let e = engine.read().unwrap();
                WORDS
                    .iter()
                    .flat_map(|w| filters(&current).into_iter().map(move |f| (w, f)))
                    .filter_map(|(w, f)| compare(&e, &root, &current, w, &f).err())
                    .collect()
            };
            if differences.is_empty() || Instant::now() > deadline {
                break differences;
            }
            std::thread::sleep(Duration::from_millis(250));
        };
        if !last.is_empty() {
            failure = Some(format!(
                "seed {seed}, step {step}: {} searches still differ after 30 s, first: {}\nlayout: {current:#?}",
                last.len(),
                last[0]
            ));
            break;
        }
    }
    shutdown.store(true, Ordering::Relaxed);
    let _ = watch.join();
    if let Some(f) = failure {
        panic!("{f}");
    }
}
