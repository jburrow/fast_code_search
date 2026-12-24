//! The live-server check behind `/api/check` and `fcs check --server`, and
//! the background scrub.
//!
//! Three questions, each answered with counts first and examples second:
//!
//! - **Invariants:** does the index agree with itself
//!   ([`SearchEngine::check_invariants`])?
//! - **Content:** for indexed files, is what was indexed still on disk, and
//!   is every trigram of it in the index ([`SearchEngine::check_file`])?
//! - **Discovery:** does the set of indexed files match what a fresh walk
//!   of the disk, with the same settings, would index?
//!
//! Changes the watcher has yet to apply look like differences for a moment,
//! so differences are checked a second time once the watcher has caught up
//! (or after a few seconds), and only those that remain are reported.
//!
//! The engine lock is taken for reads only, in short pieces: the
//! invariants under one read lock (about a second on a million files),
//! file checks in small groups, the disk walk under none.
//!
//! The parallel parts (file checks, the disk walk's reads) run on a pool of
//! their own with half the CPUs ([`check_pool`]), not rayon's global pool:
//! searches scan on the global pool, and a check that filled it made every
//! search queue behind its tasks (a rare-word search went from 4 ms to
//! 201 ms at p95 while a check ran, soak probe of 2026-12-12).

use crate::config::IndexerConfig;
use crate::search::engine::{FileCheck, InvariantReport};
use crate::search::file_discovery::{add_skip, SkipReason, Skips};
use crate::search::{engine_lock, FileDiscoveryIterator, PartialIndexedFile, SearchEngine};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

/// Files checked per read-lock hold. Small, so a hold lasts milliseconds:
/// with 256 a hold took 50-260 ms under the soak's load, and the check's
/// holds followed each other so closely that the watcher could not get the
/// write lock for 2.5-3.2 s, while every new search held back for it (#310).
const FILES_PER_HOLD: usize = 32;

/// How long a second look waits for the watcher to catch up.
const SETTLE: Duration = Duration::from_secs(10);

/// What to check.
#[derive(Debug, Clone)]
pub struct IntegrityOptions {
    /// Files whose content to check (`None`: all of them). Spread evenly
    /// over the index.
    pub content_files: Option<usize>,
    /// Walk the disk and compare the file set.
    pub discovery: bool,
    /// Examples kept per kind of difference (they name files).
    pub examples: usize,
}

impl Default for IntegrityOptions {
    fn default() -> Self {
        Self {
            content_files: Some(2_000),
            discovery: true,
            examples: 5,
        }
    }
}

/// The result: counts by kind, and a few example paths per kind.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IntegrityReport {
    /// Live files in the index.
    pub files: usize,
    /// Index invariant violations by kind (see [`InvariantReport`]).
    pub invariants: BTreeMap<String, usize>,
    /// Files whose content was checked.
    pub content_checked: usize,
    /// Content checks that did not come back current, by kind: `changed`
    /// and `gone` (on disk but not in the index yet: a lost change if it
    /// lasts), `missing_trigrams` (a search would skip the file),
    /// `not_indexable`, `unreadable`.
    pub content: BTreeMap<String, usize>,
    /// Files on disk the index should hold (`None`: discovery not run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_disk: Option<usize>,
    /// Discovery differences by kind: `missing` (on disk and indexable, not
    /// in the index), `extra` (in the index, but gone or excluded now),
    /// `unreadable` (on disk, can't be read).
    pub discovery: BTreeMap<String, usize>,
    /// Files the walk came across that fcs does not index, by reason:
    /// `binary`, `too_large`, `not_utf8`, `excluded`, `other_extension`
    /// (examples: `skipped.binary`, …). Not problems. Files in folders left
    /// out whole, and files an ignore file names, are not counted.
    #[serde(default)]
    pub skipped: Skips,
    /// Changes the watcher still had to apply when the check ended.
    pub pending_changes: usize,
    /// Folders the last scan could not read: their files are not indexed,
    /// as ripgrep skips them (reported, not counted as problems). Example
    /// paths under `folders.unreadable`.
    #[serde(default)]
    pub unreadable_folders: usize,
    /// Folders the watcher could not watch (examples: `folders.unwatched`).
    #[serde(default)]
    pub unwatched_folders: usize,
    /// Branch-folder files out of step with the disk while no timed rescan
    /// of the branch folders (`[indexer.branches] rescan_secs`) has run
    /// since the check began: expected, as the branch root is not watched,
    /// so reported, not counted as problems. Examples under
    /// `branches.awaiting_rescan`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub awaiting_branch_rescan: usize,
    /// The startup build was still running (differences are expected).
    pub building: bool,
    /// How long the check took.
    pub elapsed_ms: u64,
    /// File watching is on (without it, changes since the last scan show
    /// up here as differences until the next restart).
    pub watching: bool,
    /// What the background scrub has found since the server started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scrub: Option<ScrubStats>,
    /// Example paths (display form) per kind, `kind` prefixed by its group
    /// (`invariants.path_map`, `content.changed`, `discovery.missing`).
    pub examples: BTreeMap<String, Vec<String>>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

impl IntegrityReport {
    /// Differences of every kind (invariants, content, discovery), not
    /// counting unreadable files, which are reported but are not the index's
    /// fault.
    pub fn problems(&self) -> usize {
        self.invariants.values().sum::<usize>()
            + self
                .content
                .iter()
                .chain(&self.discovery)
                .filter(|(k, _)| k.as_str() != "unreadable" && k.as_str() != "not_indexable")
                .map(|(_, n)| n)
                .sum::<usize>()
    }

    /// The report as text: numbers only, unless `with_paths`.
    pub fn render(&self, with_paths: bool) -> String {
        let mut out = String::new();
        let line = |out: &mut String, s: String| {
            out.push_str(&s);
            out.push('\n');
        };
        line(
            &mut out,
            format!(
                "index: {} files{}{}",
                self.files,
                if self.building {
                    ", first build still running"
                } else {
                    ""
                },
                if self.pending_changes > 0 {
                    format!(", {} changes still to apply", self.pending_changes)
                } else {
                    String::new()
                }
            ),
        );
        let section =
            |out: &mut String, title: &str, group: &str, counts: &BTreeMap<String, usize>| {
                if counts.is_empty() {
                    line(out, format!("{title}: ok"));
                    return;
                }
                line(out, format!("{title}:"));
                for (kind, n) in counts {
                    line(out, format!("  {kind}: {n}"));
                    if with_paths {
                        for e in self
                            .examples
                            .get(&format!("{group}.{kind}"))
                            .into_iter()
                            .flatten()
                        {
                            line(out, format!("    {e}"));
                        }
                    }
                }
            };
        section(&mut out, "invariants", "invariants", &self.invariants);
        section(
            &mut out,
            &format!("content ({} files read)", self.content_checked),
            "content",
            &self.content,
        );
        match self.on_disk {
            Some(n) => section(
                &mut out,
                &format!("discovery ({n} files on disk to index)"),
                "discovery",
                &self.discovery,
            ),
            None => line(&mut out, "discovery: not run".into()),
        }
        if !self.skipped.is_empty() {
            line(
                &mut out,
                format!(
                    "left out: {} files (not counted as problems)",
                    self.skipped.values().map(|s| s.files).sum::<usize>()
                ),
            );
            for (reason, skipped) in &self.skipped {
                line(&mut out, format!("  {reason}: {}", skipped.files));
                if with_paths {
                    for e in self
                        .examples
                        .get(&format!("skipped.{reason}"))
                        .into_iter()
                        .flatten()
                    {
                        line(&mut out, format!("    {e}"));
                    }
                }
            }
        }
        if self.awaiting_branch_rescan > 0 {
            line(
                &mut out,
                format!(
                    "branches: {} files changed since the last rescan of the branch folders \
                     (indexed at the next one)",
                    self.awaiting_branch_rescan
                ),
            );
            if with_paths {
                for e in self
                    .examples
                    .get("branches.awaiting_rescan")
                    .into_iter()
                    .flatten()
                {
                    line(&mut out, format!("    {e}"));
                }
            }
        }
        for (n, kind, what) in [
            (
                self.unreadable_folders,
                "unreadable",
                "could not be read (their files are not indexed)",
            ),
            (self.unwatched_folders, "unwatched", "could not be watched"),
        ] {
            if n == 0 {
                continue;
            }
            line(&mut out, format!("folders: {n} {what}"));
            if with_paths {
                for e in self
                    .examples
                    .get(&format!("folders.{kind}"))
                    .into_iter()
                    .flatten()
                {
                    line(&mut out, format!("    {e}"));
                }
            }
        }
        if let Some(s) = &self.scrub {
            let drift: u64 = s.drift.values().sum();
            line(
                &mut out,
                format!(
                    "background scrub: {} files checked ({} full passes), {} out of step{}; \
                     {} consistency checks, last {}",
                    s.files_checked,
                    s.passes,
                    drift,
                    if drift > 0 {
                        format!(
                            " ({}), all queued to index again",
                            s.drift
                                .iter()
                                .map(|(k, n)| format!("{k} {n}"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    } else {
                        String::new()
                    },
                    s.invariant_checks,
                    if s.invariant_checks == 0 {
                        "not run yet".to_string()
                    } else if s.invariant_violations.is_empty() {
                        "clean".to_string()
                    } else {
                        format!(
                            "{} violations",
                            s.invariant_violations.values().sum::<usize>()
                        )
                    }
                ),
            );
        }
        if !self.watching && self.problems() > 0 {
            line(
                &mut out,
                "note: file watching is off, so files changed since the last scan show up \
                 as changed, gone, missing or extra until the server rescans them"
                    .into(),
            );
        }
        line(
            &mut out,
            format!(
                "{} in {:.1} s",
                match self.problems() {
                    0 => "no problems found".to_string(),
                    n => format!("{n} problems found"),
                },
                self.elapsed_ms as f64 / 1000.0
            ),
        );
        out
    }

    /// Count a branch-folder file that no rescan has picked up yet.
    fn add_awaiting_rescan(&mut self, example: String, max_examples: usize) {
        self.awaiting_branch_rescan += 1;
        let examples = self
            .examples
            .entry("branches.awaiting_rescan".to_string())
            .or_default();
        if examples.len() < max_examples {
            examples.push(example);
        }
    }

    fn add(&mut self, group: &str, kind: &str, example: String, max_examples: usize) {
        let counts = match group {
            "content" => &mut self.content,
            "discovery" => &mut self.discovery,
            _ => &mut self.invariants,
        };
        *counts.entry(kind.to_string()).or_default() += 1;
        let examples = self.examples.entry(format!("{group}.{kind}")).or_default();
        if examples.len() < max_examples {
            examples.push(example);
        }
    }
}

/// The name a [`FileCheck`] is counted under; `None` for a current file.
pub fn file_check_kind(check: FileCheck) -> Option<&'static str> {
    match check {
        FileCheck::Current => None,
        FileCheck::Changed => Some("changed"),
        FileCheck::Gone => Some("gone"),
        FileCheck::Unreadable => Some("unreadable"),
        FileCheck::NotIndexable => Some("not_indexable"),
        FileCheck::MissingTrigrams(_) => Some("missing_trigrams"),
    }
}

/// The thread pool checks run on: half the CPUs (at least one), so the
/// global pool stays free for searches.
pub fn check_pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let threads = (std::thread::available_parallelism().map_or(2, |n| n.get()) / 2).max(1);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("fcs-check-{i}"))
            .build()
            .expect("check thread pool")
    })
}

/// Run the check against a live engine, on [`check_pool`].
pub fn check(
    engine: &Arc<RwLock<SearchEngine>>,
    config: &IndexerConfig,
    opts: &IntegrityOptions,
) -> IntegrityReport {
    check_pool().install(|| check_on_this_pool(engine, config, opts))
}

fn check_on_this_pool(
    engine: &Arc<RwLock<SearchEngine>>,
    config: &IndexerConfig,
    opts: &IntegrityOptions,
) -> IntegrityReport {
    let started = Instant::now();
    let mut report = IntegrityReport::default();

    // Invariants, under one read lock.
    let (invariants, ids) = {
        let e = read(engine);
        (e.check_invariants(), e.live_file_ids())
    };
    report.files = invariants.files;
    absorb_invariants(&mut report, &invariants, opts.examples);

    // Content of an even spread of files, a group at a time.
    let picked: Vec<u32> = match opts.content_files {
        None => ids,
        Some(n) if n >= ids.len() => ids,
        Some(0) => Vec::new(),
        Some(n) => {
            let step = ids.len() as f64 / n as f64;
            (0..n).map(|i| ids[(i as f64 * step) as usize]).collect()
        }
    };
    report.content_checked = picked.len();
    let rescans = BranchRescans::new(engine, config);
    let since = rescans.as_ref().map(BranchRescans::count);
    let mut differing = check_files(engine, &picked);
    // Look again once the watcher has caught up. A file that is changed
    // again meanwhile differs for a new reason at the second look (the soak
    // found this at 50 edits a second): while a file still differing has
    // moved on disk since the previous look, look again, up to
    // CONTENT_LOOKS times. A file whose disk copy stood still is reported.
    for _ in 1..CONTENT_LOOKS {
        if differing.is_empty() {
            break;
        }
        let before: Vec<(u32, Option<DiskStamp>)> = differing
            .iter()
            .map(|(id, _, _)| (*id, disk_stamp(engine, *id)))
            .collect();
        settle(engine);
        let again: Vec<u32> = before.iter().map(|(id, _)| *id).collect();
        differing = check_files(engine, &again);
        let moved = differing.iter().any(|(id, _, _)| {
            before
                .iter()
                .find(|(b, _)| b == id)
                .is_some_and(|(_, stamp)| *stamp != disk_stamp(engine, *id))
        });
        if !moved {
            break;
        }
    }
    if let (Some(r), Some(since)) = (&rescans, since) {
        let in_branch = |id: u32| {
            read(engine)
                .file_store
                .get_path(id)
                .is_some_and(|p| p.starts_with(&*r.root))
        };
        if differing.iter().any(|(id, _, _)| in_branch(*id)) {
            if r.wait_since(since) {
                let again: Vec<u32> = differing.iter().map(|(id, _, _)| *id).collect();
                differing = check_files(engine, &again);
            } else {
                let (waiting, rest) = differing.into_iter().partition(|(id, _, _)| in_branch(*id));
                differing = rest;
                for (_, path, _) in waiting {
                    report.add_awaiting_rescan(path, opts.examples);
                }
            }
        }
    }
    for (_, path, check) in differing {
        if let Some(kind) = file_check_kind(check) {
            report.add("content", kind, path, opts.examples);
        }
    }

    if opts.discovery {
        let since = rescans.as_ref().map(BranchRescans::count);
        let mut diff = discovery_diff(engine, config);
        if !diff.missing.is_empty() || !diff.extra.is_empty() || !diff.unreadable.is_empty() {
            settle(engine);
            diff = diff.still_in(discovery_diff(engine, config));
        }
        let mut waiting = Vec::new();
        if let (Some(r), Some(since)) = (&rescans, since) {
            if diff.touches(&r.root) {
                if r.wait_since(since) {
                    diff = diff.still_in(discovery_diff(engine, config));
                } else {
                    waiting = diff.take_under(&r.root);
                }
            }
        }
        report.on_disk = Some(diff.on_disk);
        report.skipped = std::mem::take(&mut diff.skipped);
        let e = read(engine);
        for (kind, paths) in [
            ("missing", &diff.missing),
            ("extra", &diff.extra),
            ("unreadable", &diff.unreadable),
        ] {
            for p in paths {
                report.add("discovery", kind, e.make_display_path(p), opts.examples);
            }
        }
        for (reason, skipped) in &report.skipped {
            let examples: Vec<String> = skipped
                .examples
                .iter()
                .take(opts.examples)
                .map(|p| e.make_display_path(p))
                .collect();
            if !examples.is_empty() {
                report
                    .examples
                    .insert(format!("skipped.{reason}"), examples);
            }
        }
        for p in waiting {
            report.add_awaiting_rescan(e.make_display_path(&p), opts.examples);
        }
    }

    {
        let e = read(engine);
        let freshness = e.freshness();
        report.pending_changes = freshness.pending_changes;
        report.unreadable_folders = freshness.unreadable_folders;
        report.unwatched_folders = freshness.unwatched_folders;
        for (kind, folders) in [
            ("unreadable", &e.watch_backlog.unreadable_folders),
            ("unwatched", &e.watch_backlog.unwatched_folders),
        ] {
            if kind == "unwatched" && !e.watching {
                continue;
            }
            let examples: Vec<String> = folders
                .list()
                .into_iter()
                .take(opts.examples)
                .map(|(p, _)| e.make_display_path(&p))
                .collect();
            if !examples.is_empty() {
                report.examples.insert(format!("folders.{kind}"), examples);
            }
        }
        report.building = e.building;
        report.watching = e.watching;
        let scrub = e
            .watch_backlog
            .scrub
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        report.scrub = scrub.enabled.then_some(scrub);
    }
    report.elapsed_ms = started.elapsed().as_millis() as u64;
    report
}

fn absorb_invariants(report: &mut IntegrityReport, inv: &InvariantReport, max_examples: usize) {
    for (kind, n) in &inv.counts {
        report.invariants.insert(kind.clone(), *n);
        let examples = inv.examples.get(kind).cloned().unwrap_or_default();
        report.examples.insert(
            format!("invariants.{kind}"),
            examples.into_iter().take(max_examples).collect(),
        );
    }
}

/// A read lock that gives way to a waiting writer, as a search's does
/// ([`engine_lock::read_within`]): the check takes many holds in a row, and
/// a plain `read()` between them left no moment for the watcher to get in
/// (#310). Waits as long as it takes; the check has no deadline of its own.
fn read(engine: &Arc<RwLock<SearchEngine>>) -> engine_lock::ReadGuard<'_, SearchEngine> {
    loop {
        if let Some(guard) = engine_lock::read_within(engine, Duration::from_secs(60)) {
            return guard;
        }
    }
}

/// Check `ids`, a group per read lock; the ones not current, with their
/// display paths.
pub fn check_files(
    engine: &Arc<RwLock<SearchEngine>>,
    ids: &[u32],
) -> Vec<(u32, String, FileCheck)> {
    use rayon::prelude::*;
    let mut out = Vec::new();
    for group in ids.chunks(FILES_PER_HOLD) {
        let e = read(engine);
        let found: Vec<_> = group
            .par_iter()
            .filter_map(|&id| {
                let check = e.check_file(id)?;
                let path = e.get_file_path(id)?;
                (check != FileCheck::Current).then_some((id, path, check))
            })
            .collect();
        out.extend(found);
    }
    out
}

/// How many times a content difference is looked at, at most (see
/// `check_on_this_pool`).
const CONTENT_LOOKS: usize = 4;

/// A file's size and modification time on disk, to tell whether it changed
/// between two looks.
type DiskStamp = (u64, Option<std::time::SystemTime>);

fn disk_stamp(engine: &Arc<RwLock<SearchEngine>>, id: u32) -> Option<DiskStamp> {
    let path = read(engine).file_store.get_path(id)?.to_path_buf();
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()))
}

/// Wait (up to [`SETTLE`]) until the watcher has nothing left to apply.
fn settle(engine: &Arc<RwLock<SearchEngine>>) {
    let deadline = Instant::now() + SETTLE;
    // A change written just now may not even be queued yet.
    std::thread::sleep(Duration::from_millis(500));
    while Instant::now() < deadline {
        let pending = engine_lock::read_within(engine, Duration::from_secs(1))
            .map(|e| e.freshness().pending_changes)
            .unwrap_or(1);
        if pending == 0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The longest a check waits for a timed rescan of the branch folders.
/// With a longer `rescan_secs` (300 by default), branch files changed
/// since the last rescan are reported as awaiting it instead.
const MAX_BRANCH_WAIT: Duration = Duration::from_secs(30);

/// The timed rescans of the branch folders, when the server runs them. The
/// branch root is not watched, so a branch file added, changed or removed
/// since the last rescan differs from the index until the next one, which
/// is how branch folders are meant to work, not a lost change.
struct BranchRescans {
    root: Arc<Path>,
    every: Duration,
    finished: Arc<AtomicU64>,
}

impl BranchRescans {
    fn new(engine: &Arc<RwLock<SearchEngine>>, config: &IndexerConfig) -> Option<Self> {
        let secs = config.branches.as_ref()?.rescan_secs;
        let root = config.branch_layout()?.root;
        let e = read(engine);
        (secs > 0 && e.watching).then(|| Self {
            root,
            every: Duration::from_secs(secs),
            finished: Arc::clone(&e.watch_backlog.branch_rescans),
        })
    }

    fn count(&self) -> u64 {
        self.finished.load(Ordering::Acquire)
    }

    /// Wait until a whole rescan has run since the count was `since` (the
    /// second to finish after it started after it), if that can happen
    /// within [`MAX_BRANCH_WAIT`]. Whether one has.
    fn wait_since(&self, since: u64) -> bool {
        let done = || self.count() >= since + 2;
        if done() {
            return true;
        }
        if self.every * 2 > MAX_BRANCH_WAIT {
            return false;
        }
        let deadline = Instant::now() + self.every * 2 + SETTLE;
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }
}

/// How the indexed file set differs from a fresh walk of the disk.
#[derive(Debug, Default)]
pub struct DiscoveryDiff {
    /// Files the walk finds that the indexer would index.
    pub on_disk: usize,
    /// On disk and indexable, not in the index.
    pub missing: Vec<PathBuf>,
    /// In the index, but not found by the walk (gone, or excluded now).
    pub extra: Vec<PathBuf>,
    /// On disk, not in the index, and can't be read.
    pub unreadable: Vec<PathBuf>,
    /// On disk, and left out by the settings or for what they hold.
    pub skipped: Skips,
}

impl DiscoveryDiff {
    /// Whether any difference is under `root`.
    fn touches(&self, root: &Path) -> bool {
        self.missing
            .iter()
            .chain(&self.extra)
            .chain(&self.unreadable)
            .any(|p| p.starts_with(root))
    }

    /// Take the differences under `root` out (all kinds together).
    fn take_under(&mut self, root: &Path) -> Vec<PathBuf> {
        let mut taken = Vec::new();
        for list in [&mut self.missing, &mut self.extra, &mut self.unreadable] {
            let (under, rest): (Vec<_>, Vec<_>) = std::mem::take(list)
                .into_iter()
                .partition(|p| p.starts_with(root));
            *list = rest;
            taken.extend(under);
        }
        taken
    }

    /// The differences of `self` that `again`, a later walk, finds too
    /// (with `again`'s file count). A second walk while files keep changing
    /// finds other passing differences, the files changed during it; only a
    /// path that differs both times is out of step.
    pub fn still_in(&self, again: DiscoveryDiff) -> DiscoveryDiff {
        let keep = |first: &[PathBuf], second: Vec<PathBuf>| -> Vec<PathBuf> {
            let first: HashSet<&PathBuf> = first.iter().collect();
            second.into_iter().filter(|p| first.contains(p)).collect()
        };
        DiscoveryDiff {
            on_disk: again.on_disk,
            missing: keep(&self.missing, again.missing),
            extra: keep(&self.extra, again.extra),
            unreadable: keep(&self.unreadable, again.unreadable),
            skipped: again.skipped,
        }
    }
}

/// Walk the configured paths (no lock held) and compare with the index.
pub fn discovery_diff(engine: &Arc<RwLock<SearchEngine>>, config: &IndexerConfig) -> DiscoveryDiff {
    use rayon::prelude::*;
    let roots: Vec<String> = config
        .paths
        .iter()
        .filter_map(|p| std::fs::canonicalize(crate::config::expand_path(p, None)).ok())
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let mut excluded_files = Vec::new();
    let mut walk =
        FileDiscoveryIterator::new(&config.discovery_config(roots.clone())).counting_skips();
    let walked: HashSet<PathBuf> = walk
        .by_ref()
        .filter(|p| {
            let excluded = config.is_file_excluded(p);
            if excluded {
                excluded_files.push(p.clone());
            }
            !excluded
        })
        .map(|p| p.canonicalize().unwrap_or(p))
        .collect();
    let mut skipped = walk.take_skips();
    for p in &excluded_files {
        add_skip(&mut skipped, SkipReason::Excluded, p);
    }
    let indexed: HashSet<PathBuf> = {
        let e = read(engine);
        roots
            .iter()
            .flat_map(|r| e.file_ids_under(std::path::Path::new(r)))
            .filter_map(|id| e.file_store.get_path(id).map(|p| p.to_path_buf()))
            .collect()
    };
    // Discovered but not indexed: read it to see whether the indexer would
    // index it (it skips binary content and, without transcoding, non-UTF-8).
    let candidates: Vec<&PathBuf> = walked.difference(&indexed).collect();
    let classified: Vec<(PathBuf, std::io::Result<Option<SkipReason>>)> = candidates
        .par_iter()
        .map(|p| {
            let reason =
                PartialIndexedFile::skip_reason(p, config.transcode_non_utf8, config.max_file_size);
            ((*p).clone(), reason)
        })
        .collect();
    let mut diff = DiscoveryDiff::default();
    let mut not_indexable = 0;
    for (path, state) in classified {
        match state {
            Ok(None) => diff.missing.push(path),
            Ok(Some(reason)) => {
                not_indexable += 1;
                add_skip(&mut skipped, reason, &path);
            }
            Err(_) => diff.unreadable.push(path),
        }
    }
    diff.skipped = skipped;
    diff.on_disk = walked.len() - not_indexable;
    diff.extra = indexed.difference(&walked).cloned().collect();
    diff.missing.sort();
    diff.extra.sort();
    diff.unreadable.sort();
    diff
}

/// Settings for [`run_scrub`] (`[diagnostics]` scrub keys).
#[derive(Debug, Clone)]
pub struct ScrubConfig {
    /// Files read and checked per minute (0: no content checks).
    pub files_per_minute: usize,
    /// How often the invariants are checked (`None`: never).
    pub invariants_every: Option<Duration>,
    /// How long a file must stay out of step before it counts as drift
    /// (a change being applied settles well within the default minute).
    pub suspect_for: Duration,
}

/// How long a file that looks out of step must stay so before it counts:
/// a change being applied, or about to be, settles well within this.
pub const SUSPECT_FOR: Duration = Duration::from_secs(60);

/// What the background scrub has checked and found since the server
/// started. Drift is the index disagreeing with the disk for longer than a
/// change takes to apply: a lost change. Each one is logged and queued for
/// the watcher to index again.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScrubStats {
    /// The scrub runs.
    pub enabled: bool,
    /// Files read and checked.
    pub files_checked: u64,
    /// Passes over the whole index completed.
    pub passes: u64,
    /// Lasting differences found, by kind (`changed`, `gone`,
    /// `missing_trigrams`, `not_indexable`).
    pub drift: BTreeMap<String, u64>,
    /// Files queued for the watcher to index again.
    pub requeued: u64,
    /// Invariant checks run.
    pub invariant_checks: u64,
    /// What the last invariant check found, by kind (empty: clean).
    pub invariant_violations: BTreeMap<String, usize>,
    /// How long the last invariant check took (it holds a read lock).
    pub last_invariant_check_ms: u64,
}

/// Check the index a little at a time until `shutdown`: `files_per_minute`
/// files a minute, round the index, and the invariants every
/// `invariants_every`. Runs on its own thread; holds the engine's read lock
/// for one small group of files at a time.
pub fn run_scrub(
    engine: Arc<RwLock<SearchEngine>>,
    cfg: ScrubConfig,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::Ordering;
    let stats = read(&engine).watch_backlog.scrub.clone();
    stats.lock().unwrap_or_else(|p| p.into_inner()).enabled = true;
    let tick = Duration::from_secs(1);
    let mut ids: Vec<u32> = Vec::new();
    let mut cursor = 0usize;
    let mut budget = 0f64;
    let mut suspects: std::collections::HashMap<u32, (Instant, FileCheck)> = Default::default();
    // Files queued for the watcher, and when. Until the watcher has had
    // time to index one again it still looks out of step, and finding it
    // again then would count the same difference twice.
    let mut requeued: std::collections::HashMap<u32, Instant> = Default::default();
    let mut last_invariants = Instant::now();
    while !shutdown.load(Ordering::Acquire) {
        std::thread::sleep(tick);
        let (building, watching) = {
            let e = read(&engine);
            (e.building, e.watching)
        };
        if building {
            continue;
        }
        if let Some(every) = cfg.invariants_every {
            if last_invariants.elapsed() >= every {
                last_invariants = Instant::now();
                let started = Instant::now();
                let report = read(&engine).check_invariants();
                let mut s = stats.lock().unwrap_or_else(|p| p.into_inner());
                s.invariant_checks += 1;
                s.last_invariant_check_ms = started.elapsed().as_millis() as u64;
                s.invariant_violations = report.counts.clone();
                if !report.is_clean() {
                    tracing::warn!("Index scrub: {report}");
                }
            }
        }
        if cfg.files_per_minute == 0 {
            continue;
        }
        budget += cfg.files_per_minute as f64 / 60.0;
        let n = budget as usize;
        if n == 0 {
            continue;
        }
        budget -= n as f64;
        if cursor >= ids.len() {
            if !ids.is_empty() {
                stats.lock().unwrap_or_else(|p| p.into_inner()).passes += 1;
            }
            ids = read(&engine).live_file_ids();
            cursor = 0;
        }
        let batch: Vec<u32> = ids[cursor..(cursor + n).min(ids.len())].to_vec();
        cursor += batch.len();
        // Files that looked out of step a while ago, checked again.
        let due: Vec<u32> = suspects
            .iter()
            .filter(|(_, (since, _))| since.elapsed() >= cfg.suspect_for)
            .map(|(id, _)| *id)
            .collect();
        for id in &due {
            suspects.remove(id);
        }
        requeued.retain(|_, at| at.elapsed() < REQUEUE_GRACE);
        stats
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .files_checked += (batch.len() + due.len()) as u64;
        for (id, path, check) in check_files(&engine, &due) {
            if watching
                && check != FileCheck::Unreadable
                && !requeued.contains_key(&id)
                && record_drift(&engine, &stats, id, &path, check)
            {
                requeued.insert(id, Instant::now());
            }
        }
        for (id, path, check) in check_files(&engine, &batch) {
            if requeued.contains_key(&id) {
                continue;
            }
            match check {
                // A search would skip this file: fix it now.
                FileCheck::MissingTrigrams(_) => {
                    if record_drift(&engine, &stats, id, &path, check) {
                        requeued.insert(id, Instant::now());
                    }
                }
                // Retried and reported by the read-failure handling.
                FileCheck::Unreadable => {}
                // Without a watcher, changes since the last scan are
                // expected (and searches say so).
                _ if !watching => {}
                _ => {
                    suspects.entry(id).or_insert((Instant::now(), check));
                }
            }
        }
    }
}

/// How long a file the scrub queued for the watcher is left alone before
/// it is checked again.
const REQUEUE_GRACE: Duration = Duration::from_secs(10);

/// Count a lasting difference, log it and queue the file for the watcher.
/// Returns whether it was counted.
fn record_drift(
    engine: &Arc<RwLock<SearchEngine>>,
    stats: &Arc<std::sync::Mutex<ScrubStats>>,
    id: u32,
    path: &str,
    check: FileCheck,
) -> bool {
    let Some(kind) = file_check_kind(check) else {
        return false;
    };
    let e = read(engine);
    let Some(p) = e.file_store.get_path(id) else {
        return false;
    };
    let mut requeue = e
        .watch_backlog
        .requeue
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    // Found again before the watcher took it off the queue (it looks up to
    // a second later): the same difference, already counted and queued.
    if requeue.iter().any(|q| q == p) {
        return false;
    }
    tracing::warn!(
        file = path,
        kind,
        "Index scrub: the index is out of step with this file; indexing it again"
    );
    let mut s = stats.lock().unwrap_or_else(|p| p.into_inner());
    *s.drift.entry(kind.to_string()).or_default() += 1;
    requeue.push(p.to_path_buf());
    s.requeued += 1;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::{create_progress_broadcaster, run_background_indexer};
    use crate::search::{BackgroundIndexerConfig, IndexingProgress};

    fn build(config: &IndexerConfig) -> Arc<RwLock<SearchEngine>> {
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

    /// A second walk while files keep changing finds other passing
    /// differences; only a path that differs in both walks is reported
    /// (found by the soak: a check while files changed reported a file
    /// renamed during the second walk).
    #[test]
    fn discovery_keeps_only_what_differs_twice() {
        let p = |s: &str| PathBuf::from(s);
        let first = DiscoveryDiff {
            on_disk: 10,
            missing: vec![p("/r/lost.rs"), p("/r/new_then_indexed.rs")],
            extra: vec![p("/r/stale.rs"), p("/r/renamed_from.rs")],
            unreadable: vec![p("/r/locked.rs"), p("/r/gone_meanwhile.rs")],
            skipped: Skips::new(),
        };
        let again = DiscoveryDiff {
            on_disk: 11,
            missing: vec![p("/r/lost.rs"), p("/r/renamed_during_second.rs")],
            extra: vec![p("/r/stale.rs"), p("/r/deleted_during_second.rs")],
            unreadable: vec![p("/r/locked.rs")],
            skipped: Skips::new(),
        };
        let kept = first.still_in(again);
        assert_eq!(kept.on_disk, 11);
        assert_eq!(kept.missing, vec![p("/r/lost.rs")]);
        assert_eq!(kept.extra, vec![p("/r/stale.rs")]);
        assert_eq!(kept.unreadable, vec![p("/r/locked.rs")]);
    }

    /// Every file the walk comes across is either to index or counted as
    /// left out, once, under its reason, with an example.
    #[test]
    fn check_counts_left_out_files_by_reason() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for (name, content) in [
            ("a.py", &b"x = 1\n"[..]),
            ("blob.mo", b"\x00\x01binary"),
            ("logo.PNG", b"\x89PNG"),
            ("big.txt", &[b'x'; 3000]),
            ("latin.txt", b"caf\xe9 cr\xe8me\n"),
            ("app.min.js", b"var x;\n"),
            ("named.txt", b"left out by name\n"),
        ] {
            std::fs::write(root.join(name), content).unwrap();
        }
        let config = IndexerConfig {
            paths: vec![root.to_string_lossy().to_string()],
            exclude_patterns: vec!["**/*.min.js".into()],
            exclude_files: vec![root.join("named.txt").to_string_lossy().to_string()],
            max_file_size: 2000,
            transcode_non_utf8: false,
            ..Default::default()
        };
        let engine = build(&config);
        let report = check(&engine, &config, &IntegrityOptions::default());
        assert_eq!(report.problems(), 0, "{report:?}");
        assert_eq!((report.files, report.on_disk), (1, Some(1)));
        let counts: Vec<(&str, usize)> = report
            .skipped
            .iter()
            .map(|(k, s)| (k.as_str(), s.files))
            .collect();
        assert_eq!(
            counts,
            [
                ("binary", 2),
                ("excluded", 2),
                ("not_utf8", 1),
                ("too_large", 1)
            ]
        );
        assert_eq!(report.skipped["binary"].by_extension["mo"], 1);
        assert_eq!(report.skipped["binary"].by_extension["PNG"], 1);
        assert!(report.examples["skipped.too_large"][0].ends_with("big.txt"));
        let text = report.render(false);
        assert!(text.contains("left out: 6 files"), "{text}");
        assert!(!text.contains("big.txt"), "{text}");
        assert!(report.render(true).contains("big.txt"));
    }

    /// Clean after a build; then, with nothing watching, a changed, a
    /// deleted and a new file are each reported under their kind, and the
    /// text output names no file unless asked to.
    #[test]
    fn check_reports_each_kind_and_hides_paths_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for i in 0..20 {
            std::fs::write(root.join(format!("m{i}.py")), format!("x = {i}\n")).unwrap();
        }
        std::fs::write(root.join("blob.py"), b"\x00\x01binary").unwrap();
        let config = IndexerConfig {
            paths: vec![root.to_string_lossy().to_string()],
            watch: false,
            ..Default::default()
        };
        let engine = build(&config);
        let opts = IntegrityOptions {
            content_files: None,
            ..Default::default()
        };
        let report = check(&engine, &config, &opts);
        assert_eq!(report.problems(), 0, "{}", report.render(true));
        assert_eq!((report.files, report.on_disk), (20, Some(20)));
        assert_eq!(report.content_checked, 20);

        std::fs::write(root.join("m1.py"), "x = 'a longer line'\n").unwrap();
        std::fs::remove_file(root.join("m2.py")).unwrap();
        std::fs::write(root.join("new.py"), "y = 1\n").unwrap();
        let report = check(&engine, &config, &opts);
        assert_eq!(report.content.get("changed"), Some(&1));
        assert_eq!(report.content.get("gone"), Some(&1));
        assert_eq!(report.discovery.get("missing"), Some(&1));
        assert_eq!(report.discovery.get("extra"), Some(&1));
        assert_eq!(report.problems(), 4);
        let text = report.render(false);
        assert!(
            !text.contains("m1.py") && !text.contains("new.py"),
            "{text}"
        );
        assert!(text.contains("file watching is off"), "{text}");
        let text = report.render(true);
        assert!(text.contains("m1.py") && text.contains("new.py"), "{text}");

        // A sample spreads over the index.
        let sampled = check(
            &engine,
            &config,
            &IntegrityOptions {
                content_files: Some(5),
                discovery: false,
                examples: 5,
            },
        );
        assert_eq!((sampled.content_checked, sampled.on_disk), (5, None));
    }

    /// The check runs on a pool of its own: with every thread of rayon's
    /// global pool busy, as under a search load, it still finishes. When
    /// it shared the global pool, each search queued behind its tasks.
    #[test]
    fn check_does_not_wait_for_the_global_pool() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for i in 0..50 {
            std::fs::write(root.join(format!("m{i}.py")), format!("x = {i}\n")).unwrap();
        }
        let config = IndexerConfig {
            paths: vec![root.to_string_lossy().to_string()],
            watch: false,
            ..Default::default()
        };
        let engine = build(&config);
        let release = Arc::new(AtomicBool::new(false));
        for _ in 0..rayon::current_num_threads() {
            let release = release.clone();
            rayon::spawn(move || {
                while !release.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let opts = IntegrityOptions {
            content_files: None,
            ..Default::default()
        };
        std::thread::spawn(move || {
            let _ = tx.send(check(&engine, &config, &opts).problems());
        });
        let got = rx.recv_timeout(Duration::from_secs(60));
        release.store(true, Ordering::Release);
        assert_eq!(got.expect("the check waited for rayon's global pool"), 0);
    }

    /// The branch root is not watched: a branch file written since the last
    /// timed rescan is not in the index yet, by design. With a rescan too
    /// far off to wait for, the check reports it as awaiting the rescan,
    /// not as a problem; a base file is still a problem. With a short
    /// rescan the check waits for one, and a file a whole rescan missed is
    /// a problem (found by the soak: `discovery.missing` for a branch
    /// folder made just before a check).
    #[test]
    fn branch_files_wait_for_the_branch_rescan() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap();
        let (base, branches) = (top.join("base"), top.join("branches"));
        std::fs::create_dir_all(branches.join("feat")).unwrap();
        std::fs::create_dir_all(&base).unwrap();
        for i in 0..5 {
            std::fs::write(base.join(format!("m{i}.py")), format!("x = {i}\n")).unwrap();
        }
        std::fs::write(branches.join("feat/m1.py"), "x = 'feat'\n").unwrap();
        let config_with = |rescan_secs| {
            let mut c = IndexerConfig {
                paths: vec![base.to_string_lossy().to_string()],
                watch: false,
                branches: Some(crate::config::BranchesConfig {
                    root: branches.to_string_lossy().into_owned(),
                    base: Some(base.to_string_lossy().into_owned()),
                    symbols: false,
                    rescan_secs,
                }),
                ..Default::default()
            };
            c.include_branch_roots();
            c
        };
        let config = config_with(300);
        let engine = build(&config);
        engine.write().unwrap().watching = true;
        let opts = IntegrityOptions {
            content_files: None,
            ..Default::default()
        };
        let report = check(&engine, &config, &opts);
        assert_eq!(report.problems(), 0, "{}", report.render(true));
        assert_eq!(report.awaiting_branch_rescan, 0);

        // A new branch folder and a changed branch file, plus a new base
        // file (watched, so a lost change when nothing picks it up).
        std::fs::create_dir_all(branches.join("fix")).unwrap();
        std::fs::write(branches.join("fix/m2.py"), "x = 'fix'\n").unwrap();
        std::fs::write(branches.join("feat/m1.py"), "x = 'feat, longer now'\n").unwrap();
        std::fs::write(base.join("new.py"), "y = 1\n").unwrap();
        let report = check(&engine, &config, &opts);
        assert_eq!(report.awaiting_branch_rescan, 2, "{}", report.render(true));
        assert_eq!(report.discovery.get("missing"), Some(&1));
        assert_eq!(report.problems(), 1, "{}", report.render(true));
        let text = report.render(true);
        assert!(
            text.contains("fix/m2.py") && text.contains("since the last rescan"),
            "{text}"
        );

        // A one-second rescan: the check waits for one. These rescans
        // index nothing, so the branch files are problems now.
        let config = config_with(1);
        let rescans = Arc::clone(&engine.read().unwrap().watch_backlog.branch_rescans);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ticker = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(200));
                    rescans.fetch_add(1, Ordering::AcqRel);
                }
            })
        };
        let report = check(&engine, &config, &opts);
        stop.store(true, Ordering::Release);
        ticker.join().unwrap();
        assert_eq!(report.awaiting_branch_rescan, 0, "{}", report.render(true));
        assert_eq!(report.discovery.get("missing"), Some(&2));
        assert_eq!(report.content.get("changed"), Some(&1));
    }
}
