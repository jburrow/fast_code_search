//! Apply a single watcher event to the engine.
//!
//! The watcher reports *paths*; whether a path is a file or a directory is
//! only known here. Directory renames and deletes used to be silent no-ops
//! (`remove_file(dir)` matched nothing and `update_file(dir)` failed to read a
//! directory), leaving every file under the old name in the index forever.
//! This module handles both shapes and applies the same eligibility rules the
//! initial build uses (exclude patterns, include extensions, size cap,
//! exclude_files) when indexing a directory that appeared or was renamed in.

use crate::config::IndexerConfig;
use crate::search::file_discovery::{EligibilityProbe, FileDiscoveryConfig, FileDiscoveryIterator};
use crate::search::watcher::FileChange;
use crate::search::SearchEngine;
use rayon::prelude::*;
use std::path::{Path, PathBuf};

/// What applying a change did, for logging and save accounting.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ChangeOutcome {
    /// Files (re)indexed.
    pub indexed: usize,
    /// Files removed from the index.
    pub removed: usize,
}

impl std::ops::AddAssign for ChangeOutcome {
    fn add_assign(&mut self, other: Self) {
        self.indexed += other.indexed;
        self.removed += other.removed;
    }
}

impl ChangeOutcome {
    /// True if the index changed at all.
    pub fn changed(&self) -> bool {
        self.indexed > 0 || self.removed > 0
    }
}

/// A burst of changes worked out against the index and the disk, ready to
/// be parsed and applied. See [`plan_changes`].
#[derive(Debug, Default)]
pub struct ChangePlan {
    /// Ids to drop: deleted files and directories, files that became
    /// ineligible, and files in a changed directory that are gone.
    pub(crate) remove: Vec<u32>,
    /// Files to read and (re)index.
    pub(crate) index: Vec<PathBuf>,
    /// Parallel to `index`: true when the path is already registered verbatim
    /// in `engine.file_store`, so parsing can skip `canonicalize()`.
    pub(crate) canonical_known: Vec<bool>,
}

impl ChangePlan {
    /// Files the plan will read and (re)index.
    pub fn files_to_index(&self) -> &[PathBuf] {
        &self.index
    }
}

/// Apply a burst of changes in one go (plan, parse, install).
///
/// The watch loop runs the same three steps with the lock held only where
/// each needs it ([`plan_changes`] under a read lock, parsing under none,
/// [`apply_plan`] under the write lock), so searches keep being answered
/// while a burst is read from disk.
pub fn apply_changes(
    engine: &mut SearchEngine,
    changes: &[FileChange],
    config: &IndexerConfig,
) -> ChangeOutcome {
    let plan = plan_changes(engine, changes, config);
    let parsed = parse_planned(engine.file_parser(), &plan);
    apply_plan(engine, plan, parsed)
}

/// Work out what a burst of changes means for the index, touching only the
/// disk (stats, directory walks) and reading the engine, so it can run under
/// a read lock while searches go on.
///
/// Events are coalesced per path (the last event for a path wins; a rename
/// is a delete of `from` plus a modify of `to`). A directory hint is
/// reconciled with the disk; a path that vanished, or is no longer
/// eligible, is removed; and because a backend may drop the delete /
/// rename-away half of what happened (FSEvents does), the siblings of every
/// changed path are checked and entries whose file is gone are removed.
pub fn plan_changes(
    engine: &SearchEngine,
    changes: &[FileChange],
    config: &IndexerConfig,
) -> ChangePlan {
    use std::collections::HashMap;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Op {
        Delete,
        Modify,
    }

    // Ordered coalescing: insertion order is kept so directory removals happen
    // before files that were moved into a directory of the same name, etc.
    let mut order: Vec<PathBuf> = Vec::new();
    let mut ops: HashMap<PathBuf, Op> = HashMap::new();
    let mut set = |path: &PathBuf, op: Op| {
        if !ops.contains_key(path) {
            order.push(path.clone());
        }
        ops.insert(path.clone(), op);
    };
    let mut ignore_dirs: Vec<PathBuf> = Vec::new();
    for change in changes {
        let paths: &[&PathBuf] = match change {
            FileChange::Modified(p) => {
                set(p, Op::Modify);
                &[p]
            }
            FileChange::Deleted(p) => {
                set(p, Op::Delete);
                &[p]
            }
            FileChange::Renamed { from, to } => {
                set(from, Op::Delete);
                set(to, Op::Modify);
                &[from, to]
            }
        };
        ignore_dirs.extend(
            paths
                .iter()
                .filter(|p| is_ignore_file(p))
                .filter_map(|p| p.parent().map(Path::to_path_buf)),
        );
    }
    // An ignore file that changed, appeared or went away changes which files
    // under its directory are indexed: reconcile the directory with the
    // disk, as a restart would. (Each file used to keep its old state until
    // it changed itself, so a branch switch that edited `.gitignore` left
    // newly ignored files searchable and newly allowed ones missing.)
    for dir in ignore_dirs {
        set(&dir, Op::Modify);
    }

    // Each path is planned on its own (stats, directory walks), in
    // parallel for bursts (avoid Rayon dispatch overhead for a single file).
    let probe = EligibilityProbe::new(&discovery_config(config, config.paths.clone()));
    let plan_one = |path: &PathBuf| {
        crate::diagnostics::capture::watcher_progress(1);
        let mut part = ChangePlan::default();
        let meta = std::fs::metadata(path).ok();
        let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
        match ops[path] {
            Op::Delete => part.remove.extend(path_ids(engine, path)),
            Op::Modify => plan_path(engine, path, meta.as_ref(), config, &probe, &mut part),
        }
        let dir = if is_dir {
            Some(path.clone())
        } else {
            crate::utils::parent_fast(path).map(Path::to_path_buf)
        };
        (part, dir)
    };
    let parts: Vec<(ChangePlan, Option<PathBuf>)> = if order.len() <= 1 {
        order.iter().map(plan_one).collect()
    } else {
        order.par_iter().map(plan_one).collect()
    };

    let mut plan = ChangePlan::default();
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut seen_dirs = rustc_hash::FxHashSet::default();
    for (part, dir) in parts {
        plan.remove.extend(part.remove);
        plan.index.extend(part.index);
        plan.canonical_known.extend(part.canonical_known);
        if let Some(dir) = dir {
            if seen_dirs.insert(dir.clone()) {
                dirs.push(dir);
            }
        }
    }
    plan.remove.extend(engine.vanished_in(&dirs));
    plan
}

/// Files read and parsed for a plan; `None` for a file that is not indexed
/// (gone, too large, binary), whose entry is removed.
pub type ParsedFiles = Vec<(PathBuf, Option<crate::search::PreIndexedFile>)>;

/// Read and parse the files a plan will index, in parallel. Needs no lock.
/// A file that could not be read is removed (as the initial build leaves it
/// out); the watch loop uses [`parse_planned_checked`] to retry it instead.
pub fn parse_planned(
    parser: crate::search::engine::FileParser,
    plan: &ChangePlan,
) -> Vec<(PathBuf, Option<crate::search::PreIndexedFile>)> {
    let (mut parsed, unreadable) = parse_planned_checked(parser, plan);
    parsed.extend(unreadable.into_iter().map(|(p, _)| (p, None)));
    parsed
}

/// [`parse_planned`], keeping the files that could not be read (permission
/// denied, locked by another program, an I/O error) out of the parsed list
/// and returning them on their own, so their index entries stay as they
/// were until a retry reads them.
pub fn parse_planned_checked(
    parser: crate::search::engine::FileParser,
    plan: &ChangePlan,
) -> (ParsedFiles, Vec<(PathBuf, std::io::Error)>) {
    let parse_one = |idx: usize| {
        let p = &plan.index[idx];
        let known_canon = plan.canonical_known.get(idx).copied().unwrap_or(false);
        crate::diagnostics::capture::watcher_progress(1);
        (
            p.clone(),
            parser.parse_checked_with_canonical(p, known_canon),
        )
    };
    let results: Vec<(
        PathBuf,
        std::io::Result<Option<crate::search::PreIndexedFile>>,
    )> = if plan.index.len() <= 1 {
        (0..plan.index.len()).map(parse_one).collect()
    } else {
        (0..plan.index.len())
            .into_par_iter()
            .map(parse_one)
            .collect()
    };
    let mut parsed = Vec::with_capacity(results.len());
    let mut unreadable = Vec::new();
    for (path, result) in results {
        match result {
            Ok(file) => parsed.push((path, file)),
            Err(e) => unreadable.push((path, e)),
        }
    }
    (parsed, unreadable)
}

/// Apply a plan and its parsed files under the caller's write lock: the
/// removals in one pass over the trigram index, then the parsed files in
/// another, then import resolution for everything the batch touched.
pub fn apply_plan(
    engine: &mut SearchEngine,
    plan: ChangePlan,
    parsed: Vec<(PathBuf, Option<crate::search::PreIndexedFile>)>,
) -> ChangeOutcome {
    let mut outcome = ChangeOutcome {
        indexed: 0,
        removed: engine.remove_files_by_ids(&plan.remove),
    };
    let (indexed, removed) = engine.install_parsed(parsed);
    outcome.indexed += indexed;
    outcome.removed += removed;
    // Files that imported a removed file resolve their imports again (an
    // import may now fall back to the package, or stay unresolved).
    if outcome.removed > 0 {
        engine.resolve_imports_incremental();
    }
    if outcome.changed() {
        engine.updated_at_ms = Some(crate::search::unix_now_ms());
    }
    outcome
}

/// Apply one file-system change to the engine under the caller's write lock
/// (a one-element [`apply_changes`], including the vanished-sibling check).
pub fn apply_change(
    engine: &mut SearchEngine,
    change: &FileChange,
    config: &IndexerConfig,
) -> ChangeOutcome {
    apply_changes(engine, std::slice::from_ref(change), config)
}

/// The index entries `path` stands for: a single file, or — when no file
/// matches exactly (the path was a directory, or is already gone) — every
/// file under it.
fn path_ids(engine: &SearchEngine, path: &Path) -> Vec<u32> {
    match engine.find_file_id_exact(path) {
        Some(id) => vec![id],
        None => engine.file_ids_under(path),
    }
}

/// Add what a modified path needs to `plan`: the files to (re)index under
/// it, and the index entries to drop because the path is gone or no longer
/// eligible.
fn plan_path(
    engine: &SearchEngine,
    path: &Path,
    meta: Option<&std::fs::Metadata>,
    config: &IndexerConfig,
    probe: &EligibilityProbe,
    plan: &mut ChangePlan,
) {
    let Some(meta) = meta else {
        // Vanished between the event and now; treat as a delete.
        plan.remove.extend(path_ids(engine, path));
        return;
    };
    if meta.is_dir() {
        return reconcile_dir(engine, path, config, probe, plan);
    }
    if !meta.is_file() {
        // Not a regular file (symlink/fifo/vanished); treat as a delete.
        plan.remove.extend(path_ids(engine, path));
        return;
    }
    let already_registered = engine.is_registered_exact(path);
    let eligible = if config.is_file_excluded(path) {
        false
    } else if config.respect_gitignore
        && already_registered
        && !is_ignore_file(path)
        && engine.dir_stamps.as_ref().is_some_and(|stamps| {
            crate::utils::parent_fast(path).is_some_and(|dir| {
                crate::search::dir_stamps::is_dir_ignore_chain_unchanged(stamps, probe.roots(), dir)
            })
        })
    {
        // Already indexed and every ignore file governing its folder is
        // unchanged since the last complete walk: skip `.gitignore` DFA work.
        probe.accepts_with_size(path, Some(meta.len()))
    } else {
        probe.is_eligible_path(path, Some(meta.len()))
    };
    if !eligible {
        // A file that is not eligible (wrong extension, excluded) but was
        // previously indexed must be dropped rather than refreshed.
        plan.remove.extend(engine.find_file_id_exact(path));
        return;
    }
    plan.canonical_known.push(already_registered);
    plan.index.push(path.to_path_buf());
}

/// Bring everything under directory `dir` in line with the disk: index
/// eligible files that are new or changed (by size and mtime), and drop
/// indexed files under it that are gone or no longer eligible.
///
/// A directory hint means "something under here may have changed": it was
/// created, renamed in, or events for it were lost. Files whose size and
/// mtime match what was indexed are left alone, so reconciling a large
/// unchanged tree costs a walk and a stat per file, not a re-index.
fn reconcile_dir(
    engine: &SearchEngine,
    dir: &Path,
    config: &IndexerConfig,
    probe: &EligibilityProbe,
    plan: &mut ChangePlan,
) {
    // A folder ignored by the rules above it holds nothing to index (an
    // indexed root is always walked, as the initial build does).
    let is_root = engine.roots_with_labels().any(|(root, _)| root == dir);
    if !is_root && probe.is_dir_ignored(dir) {
        plan.remove.extend(engine.file_ids_under(dir));
        return;
    }
    let discovery = discovery_config(config, vec![dir.to_string_lossy().to_string()]);
    let mut keep = std::collections::HashSet::new();
    let walk = FileDiscoveryIterator::new(&discovery).reporting_to(std::sync::Arc::clone(
        &engine.watch_backlog.unreadable_folders,
    ));
    for file in walk.filter(|f| !config.is_file_excluded(f)) {
        match engine.find_file_id_exact(&file) {
            Some(id) => {
                keep.insert(id);
                if !engine.is_unchanged_on_disk(id, &file) {
                    plan.canonical_known.push(engine.is_registered_exact(&file));
                    plan.index.push(file);
                }
            }
            None => {
                plan.canonical_known.push(false);
                plan.index.push(file);
            }
        }
    }
    plan.remove.extend(
        engine
            .file_ids_under(dir)
            .into_iter()
            .filter(|id| !keep.contains(id)),
    );
}

/// Is `path` an ignore file whose rules decide what is indexed under its
/// directory (`.gitignore`, `.ignore`, `.rgignore`)?
fn is_ignore_file(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some(".gitignore" | ".ignore" | ".rgignore")
    )
}

/// `max_file_size = 0` means "the default" everywhere (engine, watcher,
/// gRPC Index and initial discovery alike).
pub(crate) fn effective_max_size(config: &IndexerConfig) -> u64 {
    if config.max_file_size == 0 {
        crate::search::PartialIndexedFile::DEFAULT_MAX_FILE_SIZE
    } else {
        config.max_file_size
    }
}

/// Discovery settings for `paths` with the indexer's eligibility rules.
fn discovery_config(config: &IndexerConfig, paths: Vec<String>) -> FileDiscoveryConfig {
    config.discovery_config(paths)
}
