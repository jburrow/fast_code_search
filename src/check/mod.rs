//! Self-checks against independent tools, shared by `fcs check` and the CI
//! harnesses (`examples/rg_backtest.rs`, `examples/graph_oracle.rs`).
//!
//! - [`search`]: queries made up from the corpus, each compared with what
//!   `rg -F` finds on the same files;
//! - [`graph`]: the import graph compared with the edges the language's
//!   own resolver draws (grimp for Python, TypeScript's
//!   `resolveModuleName` for JS and TS).
//!
//! Both build a fresh in-memory index of the trees ([`Corpus`]) so what is
//! checked is the code, not a stale index.

pub mod graph;
pub mod search;

use crate::config::IndexerConfig;
use crate::search::{FileDiscoveryIterator, PartialIndexedFile, PreIndexedFile, SearchEngine};
use crate::utils::transcode_to_utf8;
use anyhow::{Context, Result};
use rayon::prelude::*;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, RwLock};

/// An in-memory index of some trees, built the way the server builds one.
pub struct Corpus {
    pub engine: SearchEngine,
    pub roots: Vec<PathBuf>,
    /// Display paths of every indexed file.
    pub indexed: HashSet<String>,
    /// See [`Corpus::converted`].
    converted: OnceLock<Vec<ConvertedFile>>,
}

/// An indexed file fcs converted to UTF-8 from an encoding rg does not
/// recognise by itself.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ConvertedFile {
    /// The encoding fcs read it as, a label `rg -E` takes.
    pub encoding: &'static str,
    pub root: PathBuf,
    /// Its path below `root`.
    pub rel: String,
    /// Its display path.
    pub display: String,
}

impl Corpus {
    /// Index `config.paths` (which must exist; canonical paths are best)
    /// with `config`'s discovery settings, then resolve the import graph.
    pub fn build(config: &IndexerConfig) -> Result<Self> {
        let roots: Vec<PathBuf> = config.paths.iter().map(PathBuf::from).collect();
        let discovery = config.discovery_config(config.paths.clone());
        let files: Vec<PathBuf> = FileDiscoveryIterator::new(&discovery).collect();
        let mut engine = SearchEngine::new();
        for r in &roots {
            engine.add_root_path(r);
        }
        let mut indexed_paths = Vec::new();
        for chunk in files.chunks(500) {
            let pre: Vec<PreIndexedFile> = chunk
                .par_iter()
                .filter_map(|p| {
                    PartialIndexedFile::process(p, config.transcode_non_utf8, config.max_file_size)
                        .map(|(partial, _)| PreIndexedFile::from_partial(partial, true))
                })
                .collect();
            indexed_paths.extend(pre.iter().map(|p| p.path.clone()));
            engine.index_batch(pre);
        }
        engine.resolve_imports();
        engine.finalize();
        let indexed = indexed_paths
            .iter()
            .map(|p| engine.make_display_path(&p.canonicalize().unwrap_or_else(|_| p.clone())))
            .collect();
        Ok(Self {
            engine,
            roots,
            indexed,
            converted: OnceLock::new(),
        })
    }

    /// Index `config.paths` the way `history` says, so a check can be run
    /// on an index that got where it is like a server's does.
    pub fn build_with(config: &IndexerConfig, history: History, seed: u64) -> Result<Self> {
        let roots: Vec<PathBuf> = config.paths.iter().map(PathBuf::from).collect();
        let engine = match history {
            History::Build => return Self::build(config),
            History::Reload => {
                // The server's own pipeline twice: the first run builds and
                // saves, the second loads the saved index and reconciles it
                // with the disk, as a restart does.
                let temp = tempfile::tempdir()?;
                let config = IndexerConfig {
                    index_path: Some(temp.path().join("index.fcsidx").to_string_lossy().into()),
                    watch: false,
                    ..config.clone()
                };
                drop(server_build(&config));
                anyhow::ensure!(
                    temp.path().join("index.fcsidx").exists(),
                    "the first build saved no index"
                );
                let engine = server_build(&config);
                into_engine(engine)
            }
            History::Watch => {
                // An empty index of the roots that the watcher fills: every
                // file reported created, in a random order and in bursts of
                // random size, then a few folders reported changed (which
                // reconciles them).
                use crate::search::{watch_loop, FileChange};
                use rand::{seq::SliceRandom, RngExt, SeedableRng};
                let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
                let mut engine = SearchEngine::new();
                for r in &roots {
                    engine.add_root_path(r);
                }
                // As a server does: its first build (here, of nothing)
                // settles the import graph before the watcher applies
                // anything, so later changes re-resolve the importers they
                // affect. Without this the graph stayed unsettled, which no
                // server reaches, and an import that fell back to a package
                // (`from django.db import models` before `models/` was
                // indexed) was never re-resolved.
                engine.resolve_imports();
                // And finalizes it, so the watcher keeps each file's ranking
                // metadata current as a server's does.
                engine.finalize();
                let engine = Arc::new(RwLock::new(engine));
                let discovery = config.discovery_config(config.paths.clone());
                let mut files: Vec<PathBuf> = FileDiscoveryIterator::new(&discovery).collect();
                // Sorted first, so a seed gives the same order on every
                // machine (discovery order follows the file system): a
                // failing nightly seed then replays locally.
                files.sort_unstable();
                files.shuffle(&mut rng);
                let mut rest = &files[..];
                while !rest.is_empty() {
                    let n = rng.random_range(1..=2000).min(rest.len());
                    let burst: Vec<FileChange> = rest[..n]
                        .iter()
                        .cloned()
                        .map(FileChange::Modified)
                        .collect();
                    watch_loop::apply_burst(&engine, &burst, config)
                        .context("a watcher burst panicked")?;
                    rest = &rest[n..];
                }
                let mut dirs: Vec<PathBuf> = files
                    .iter()
                    .filter_map(|f| f.parent().map(PathBuf::from))
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .collect();
                dirs.sort();
                dirs.shuffle(&mut rng);
                let burst: Vec<FileChange> = dirs
                    .into_iter()
                    .take(20)
                    .map(FileChange::Modified)
                    .collect();
                watch_loop::apply_burst(&engine, &burst, config)
                    .context("a watcher burst panicked")?;
                into_engine(engine)
            }
        };
        let indexed = roots
            .iter()
            .flat_map(|r| engine.file_ids_under(r))
            .filter_map(|id| engine.get_file_path(id))
            .collect();
        Ok(Self {
            engine,
            roots,
            indexed,
            converted: OnceLock::new(),
        })
    }

    /// Index `roots` with the default settings.
    pub fn build_default(roots: &[PathBuf]) -> Result<Self> {
        Self::build(&IndexerConfig {
            paths: roots
                .iter()
                .map(|r| r.to_string_lossy().into_owned())
                .collect(),
            ..Default::default()
        })
    }

    /// The content of the file shown as `file` (a display path).
    pub fn read_display(&self, file: &str) -> Option<String> {
        let (root, rel) = self.locate(file)?;
        let bytes = std::fs::read(root.join(rel)).ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The root of the file shown as `file`, and its path below it.
    fn locate<'a>(&self, file: &'a str) -> Option<(&PathBuf, &'a str)> {
        // Display paths start with the root's own name.
        let (root_name, rel) = file.split_once('/').unwrap_or(("", file));
        let root = self.roots.iter().find(|r| {
            r.file_name()
                .is_some_and(|n| n.to_string_lossy() == root_name)
        })?;
        Some((root, rel))
    }

    /// The indexed files that are not UTF-8 and that rg would match as raw
    /// bytes (Latin-1, Shift-JIS and so on), sorted. UTF-16 files with a byte
    /// order mark are left out: rg converts those too. Reads every indexed
    /// file the first time.
    pub fn converted(&self) -> &[ConvertedFile] {
        self.converted.get_or_init(|| {
            let mut files: Vec<ConvertedFile> = self
                .indexed
                .par_iter()
                .filter_map(|display| {
                    let (root, rel) = self.locate(display)?;
                    let bytes = std::fs::read(root.join(rel)).ok()?;
                    let encoding = transcode_to_utf8(&bytes).ok()??.encoding_name;
                    (!encoding.starts_with("UTF-")).then(|| ConvertedFile {
                        encoding,
                        root: root.clone(),
                        rel: rel.to_string(),
                        display: display.clone(),
                    })
                })
                .collect();
            files.sort_unstable();
            files
        })
    }
}

/// How the index under test is made ([`Corpus::build_with`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum History {
    /// Indexed in one go, in-process.
    Build,
    /// Built by the server's indexer, saved, then loaded and reconciled
    /// as a restart does.
    Reload,
    /// Filled by the watcher, file by file in random bursts.
    Watch,
}

/// Run the server's indexer (as `fcs serve` does at startup) to the end.
fn server_build(config: &IndexerConfig) -> Arc<RwLock<SearchEngine>> {
    use crate::search::{
        create_progress_broadcaster, run_background_indexer, BackgroundIndexerConfig,
        IndexingProgress,
    };
    let engine = Arc::new(RwLock::new(SearchEngine::new()));
    run_background_indexer(BackgroundIndexerConfig {
        indexer_config: config.clone(),
        engine: engine.clone(),
        progress: Arc::new(RwLock::new(IndexingProgress::default())),
        progress_tx: create_progress_broadcaster(),
        shutdown: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    engine
}

fn into_engine(engine: Arc<RwLock<SearchEngine>>) -> SearchEngine {
    match Arc::try_unwrap(engine) {
        Ok(lock) => lock.into_inner().unwrap_or_else(|p| p.into_inner()),
        Err(shared) => {
            // Something still holds a handle (a background thread winding
            // down): take the index out from under it.
            let mut guard = shared.write().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut *guard)
        }
    }
}

/// What `fcs check` runs.
#[derive(Debug, Clone)]
pub struct CheckOptions {
    /// Generated queries to compare with rg (0 = no search check).
    pub queries: usize,
    /// Seed for the queries (`None` = a fresh one, printed).
    pub seed: Option<u64>,
    /// The ripgrep binary.
    pub rg: String,
    /// Run the graph oracles that are installed.
    pub graph: bool,
    /// Examples shown per difference.
    pub samples: usize,
}

impl Default for CheckOptions {
    fn default() -> Self {
        Self {
            queries: 200,
            seed: None,
            rg: "rg".into(),
            graph: true,
            samples: 5,
        }
    }
}

/// `fcs check`: index `config.paths` in memory, compare generated queries
/// with `rg -F` and the import graph with the installed oracles, and write
/// a markdown report to `out`. Returns the exit status: 1 when a search
/// differs from rg (a bug: please report it), else 0. Graph differences
/// are reported but do not fail: the support matrix lists known gaps.
pub fn run_check(
    config: &IndexerConfig,
    opts: &CheckOptions,
    out: &mut dyn std::io::Write,
    note: &dyn Fn(&str),
) -> Result<i32> {
    let mut config = config.clone();
    config.paths = config
        .paths
        .iter()
        .filter_map(|p| {
            std::fs::canonicalize(crate::config::expand_path(p, None))
                .map_err(|_| note(&format!("skipping {p}: not found")))
                .ok()
        })
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    if config.paths.is_empty() {
        anyhow::bail!("nothing to check: no indexed paths in the configuration (or --path)");
    }
    let started = std::time::Instant::now();
    note(&format!("indexing {} in memory…", config.paths.join(", ")));
    let corpus = Corpus::build(&config)?;
    note(&format!(
        "indexed {} files in {:.1} s",
        corpus.indexed.len(),
        started.elapsed().as_secs_f64()
    ));
    let mut code = 0;
    let mut md = String::from("# fcs check\n\n");
    let invariants = corpus.engine.check_invariants();
    if !invariants.is_clean() {
        code = 1;
        md += &format!(
            "## Index self-check\n\nA fresh index of these files does not agree with itself; \
             please report this.\n\n```\n{invariants}```\n\n"
        );
    }

    if opts.queries > 0 {
        md += "## Search vs ripgrep\n\n";
        if !search::rg_available(&opts.rg) {
            md += "Skipped: ripgrep (`rg`) is not installed.\n\n";
        } else {
            let seed = opts.seed.unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            });
            let queries = search::generate(&corpus, opts.queries, seed);
            note(&format!(
                "comparing {} generated queries with rg -F (seed {seed})…",
                queries.len()
            ));
            let mut differing = Vec::new();
            for q in &queries {
                let cmp = search::compare(&corpus, &opts.rg, q)?;
                if cmp.differs() {
                    differing.push((q.clone(), cmp));
                }
            }
            md += &format!(
                "{} queries made up from the files (seed {seed}; repeat with `--seed {seed}`): **{} differ** from `rg -F`.\n",
                queries.len(),
                differing.len()
            );
            if !differing.is_empty() {
                code = 1;
                md += "\nfcs should find exactly the lines ripgrep finds. Each query below is a bug; please report it with the shrunk query.\n";
                let mut cache = std::collections::HashMap::new();
                for (q, cmp) in &differing {
                    let small = search::shrink(&corpus, &opts.rg, q)?;
                    let flags = small.flags();
                    md += &format!(
                        "\n### `{}`{}\n\nrg finds {} lines, fcs {}.\n",
                        small.q.replace('`', "'"),
                        if flags.is_empty() {
                            String::new()
                        } else {
                            format!(" ({flags})")
                        },
                        search::count(&cmp.rg),
                        search::count(&cmp.fcs)
                    );
                    for (label, set) in [
                        ("Missing (rg finds, fcs does not)", &cmp.missing),
                        ("Extra (fcs finds, rg does not)", &cmp.extra),
                    ] {
                        if set.is_empty() {
                            continue;
                        }
                        md += &format!("\n{label}: {}\n\n```\n", set.len());
                        for (f, l) in set.iter().take(opts.samples) {
                            md += &search::line_text(&corpus, &mut cache, f, *l);
                            md += "\n";
                        }
                        md += "```\n";
                    }
                }
            }
            md += "\n";
        }
    }

    if opts.graph {
        for lang in [graph::Lang::Python, graph::Lang::Ts] {
            let has_sources = corpus.engine.dependency_index.file_ids().any(|id| {
                corpus
                    .engine
                    .dependency_index
                    .path_of(id)
                    .is_some_and(|p| lang.is_source(p))
            });
            if !has_sources {
                continue;
            }
            let mut oracle = graph::Oracle::default();
            let mut skipped = None;
            for root in &corpus.roots {
                note(&format!(
                    "resolving {} imports in {} with the language's own resolver…",
                    lang.name(),
                    root.display()
                ));
                match graph::run_oracle(lang, root)? {
                    Ok(o) => {
                        oracle.files.extend(o.files);
                        oracle.edges.extend(o.edges);
                    }
                    Err(graph::Unavailable(why)) => {
                        skipped = Some(why);
                        break;
                    }
                }
            }
            if let Some(why) = skipped {
                md += &format!(
                    "## Dependency graph ({})\n\nSkipped: the check {why}.\n\n",
                    lang.name()
                );
                continue;
            }
            if oracle.files.is_empty() {
                md += &format!(
                    "## Dependency graph ({})\n\nSkipped: the resolver found no files to analyse{}.\n\n",
                    lang.name(),
                    if lang == graph::Lang::Python {
                        " (it looks for packages directly under each indexed folder or its src/)"
                    } else {
                        ""
                    }
                );
                continue;
            }
            let report = graph::compare(&corpus.engine, lang, &oracle);
            md += &report.markdown(lang.name(), opts.samples);
            md += "\nMissing or extra edges are either a gap listed in the graph support matrix (docs: Reference, Dependency graph support) or a bug worth reporting.\n\n";
        }
    }
    out.write_all(md.as_bytes())?;
    Ok(code)
}
