//! File watcher for incremental indexing
//!
//! Uses the notify crate to watch for file changes and trigger re-indexing.
//!
//! Events are treated as *hints*: each one only names paths that may have
//! changed, and the consumer ([`crate::search::apply_changes`]) looks at the
//! disk to decide what to do with each path (index it, drop it, or reconcile
//! a directory). Backends coalesce, reorder and lose events (a debouncer
//! used to turn "rename a file into a directory, then delete the directory"
//! into a lone delete of the directory, leaving the file's old name indexed
//! forever), so nothing here relies on event kinds or rename pairing. When
//! events are known to be lost (the OS queue overflowed, or our own queue
//! was full), [`FileWatcher::take_rescan`] says so and the consumer
//! reconciles the watched roots instead.

use crate::search::path_filter::PathFilter;
use crate::search::FolderProblems;
use anyhow::Result;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

/// File change event types for incremental indexing
#[derive(Debug, Clone)]
pub enum FileChange {
    /// A path that may have been created or modified (a file or a directory)
    Modified(PathBuf),
    /// A path that may have been deleted
    Deleted(PathBuf),
    /// A file was renamed from old path to new path
    Renamed { from: PathBuf, to: PathBuf },
}

impl FileChange {
    /// The paths this change names: one, or two for a rename.
    pub fn paths(&self) -> Vec<&PathBuf> {
        match self {
            Self::Modified(p) | Self::Deleted(p) => vec![p],
            Self::Renamed { from, to } => vec![from, to],
        }
    }
}

/// Configuration for the file watcher
#[derive(Debug, Clone)]
pub struct WatcherConfig {
    /// Paths to watch
    pub paths: Vec<PathBuf>,
    /// Glob patterns to exclude
    pub exclude_patterns: Vec<String>,
    /// Folders never watched, nor anything under them, even inside a
    /// watched path: the branch root, which is rescanned on a timer
    /// instead (a watch per branch folder would exhaust the OS limit).
    pub skip: Vec<PathBuf>,
}

impl Default for WatcherConfig {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            exclude_patterns: vec![
                "**/node_modules/**".to_string(),
                "**/target/**".to_string(),
                "**/.git/**".to_string(),
            ],
            skip: Vec::new(),
        }
    }
}

/// File watcher handle
pub struct FileWatcher {
    /// Channel receiver for file change events
    pub rx: Receiver<FileChange>,
    /// Keep the watcher alive
    watcher: RecommendedWatcher,
    /// Exclude patterns, for deciding which directories get a watch.
    exclude_filter: Arc<PathFilter>,
    /// One non-recursive watch per kept directory (Linux/inotify, where a
    /// recursive watch would install a handle in every excluded directory
    /// too — node_modules, target, .git/objects — and exhaust
    /// `max_user_watches`). Other platforms watch each root recursively.
    per_directory: bool,
    /// The watched roots, for a rescan.
    roots: Vec<PathBuf>,
    /// Set when events were lost and the roots need reconciling.
    rescan: Arc<AtomicBool>,
    /// Files with an event queued and not received yet; see
    /// [`Self::queued_counter`].
    queued: Arc<AtomicUsize>,
    /// How many queued events name each of those files.
    in_queue: Arc<Mutex<QueuedPaths>>,
    /// Folders that could not be watched; see [`Self::unwatched_folders`].
    unwatched: Arc<FolderProblems>,
    /// Folders never watched; see [`WatcherConfig::skip`].
    skip: Arc<[PathBuf]>,
}

/// Is `path` in (or is it) one of the `skip` folders?
fn is_skipped(skip: &[PathBuf], path: &Path) -> bool {
    skip.iter().any(|s| path.starts_with(s))
}

/// The paths named by queued events: how many events name each, and the
/// kind of the latest one. Editors and build tools raise several events per
/// file (a truncate and a write for every save on Linux, a rename into
/// place), and searches report the files, not the events.
type QueuedPaths = HashMap<PathBuf, Queued>;

/// What is queued for one path; see [`QueuedPaths`].
#[derive(Debug, Clone, Copy)]
struct Queued {
    events: u32,
    /// The kind of the latest event queued for the path, when it was a
    /// one-path change (`Modified` or `Deleted`).
    last: Option<HintKind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HintKind {
    Modified,
    Deleted,
}

impl FileChange {
    /// The path and kind of a one-path change; `None` for a rename.
    fn single(&self) -> Option<(&PathBuf, HintKind)> {
        match self {
            Self::Modified(p) => Some((p, HintKind::Modified)),
            Self::Deleted(p) => Some((p, HintKind::Deleted)),
            Self::Renamed { .. } => None,
        }
    }
}

/// Does `change` repeat the latest change still queued for its path? The
/// consumer reads the disk only after it takes the queued change, so the
/// repeat would tell it nothing new; it is left out of the queue. A
/// branch switch that rewrites 40,000 files raises about 80,000 events, more
/// than [`EVENT_QUEUE_CAPACITY`]: when the switch outlasted one burst, the
/// rest filled the queue while the first part was applied, and the server
/// rescanned every root (the nightly deep-tree scoreboard, December 2026).
fn repeats_queued(in_queue: &QueuedPaths, change: &FileChange) -> bool {
    change.single().is_some_and(|(path, kind)| {
        in_queue
            .get(path)
            .is_some_and(|q| q.events > 0 && q.last == Some(kind))
    })
}

fn lock_queue(in_queue: &Mutex<QueuedPaths>) -> std::sync::MutexGuard<'_, QueuedPaths> {
    in_queue.lock().unwrap_or_else(|p| p.into_inner())
}

/// Is `event` a write to a file's content (not a create, remove, rename or
/// metadata change)? inotify raises one for the truncate and one for each
/// write of a save.
fn is_content_write(event: &Event) -> bool {
    use notify::event::ModifyKind;
    matches!(
        event.kind,
        EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Any)
    )
}

/// Are all of `paths` waiting with a `Modified` change queued? A content
/// write to them then adds nothing; see [`repeats_queued`].
fn repeats_queued_writes(in_queue: &QueuedPaths, paths: &[PathBuf]) -> bool {
    !paths.is_empty()
        && paths.iter().all(|p| {
            in_queue
                .get(p)
                .is_some_and(|q| q.events > 0 && q.last == Some(HintKind::Modified))
        })
}

/// Bound on OS events received and not yet sorted into changes (about
/// 250 bytes each, so 64 MB at most). The OS watcher's thread hands every
/// event to a sorting thread at once, so the OS queue (16,384 events by
/// default on Linux, `fs.inotify.max_queued_events`) stays drained while
/// the sorting does its disk checks; before, a busy machine let the OS
/// queue overflow during a 40,000-file branch switch (nightly deep-tree
/// scoreboard, 19 December 2026). Past this bound events are dropped and
/// the roots rescanned, as when the OS queue overflows.
const RAW_BACKLOG_LIMIT: usize = 262_144;

/// Bound on queued change events. The consumer applies batches under the
/// engine write lock, which can be held for a long time during the initial
/// load; an unbounded queue would grow without limit meanwhile. When the
/// queue is full the event is dropped and a rescan is requested instead.
/// An event that repeats the one already queued for its path is not queued
/// (see [`repeats_queued`]), so this bounds files waiting, not saves.
const EVENT_QUEUE_CAPACITY: usize = 65_536;

/// Is `dir` excluded as a directory? Patterns are written for files
/// (`**/target/**`), so probe the directory both as itself and via a child.
fn dir_is_excluded(filter: &PathFilter, dir: &Path) -> bool {
    let normalized = dir.to_string_lossy().replace('\\', "/");
    filter.is_excluded(&normalized)
        || filter.is_excluded(&format!("{}/_", normalized.trim_end_matches('/')))
}

/// Add a non-recursive watch to every non-excluded directory under `root`
/// (`root` itself included). Returns `(watched, failed)`. A folder that can't
/// be listed or watched is recorded in `unwatched` (what was recorded under
/// `root` before is forgotten first), so searches report it.
fn watch_tree(
    watcher: &mut RecommendedWatcher,
    root: &Path,
    filter: &PathFilter,
    skip: &[PathBuf],
    unwatched: &FolderProblems,
) -> (usize, usize) {
    unwatched.forget_under(root);
    let mut watched = 0usize;
    let mut failed = 0usize;
    let walker = walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            e.depth() == 0
                || !e.file_type().is_dir()
                || !(dir_is_excluded(filter, e.path()) || skip.iter().any(|s| s == e.path()))
        });
    for entry in walker {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                // A folder that can't be listed: neither it nor anything
                // under it gets a watch (this used to be dropped silently).
                if e.io_error().is_some() {
                    let path = e.path().unwrap_or(root);
                    if failed == 0 {
                        warn!(path = %path.display(), error = %e, "Failed to watch directory");
                    }
                    unwatched.record(path, e.to_string());
                    failed += 1;
                }
                continue;
            }
        };
        if !entry.file_type().is_dir() {
            continue;
        }
        match watcher.watch(entry.path(), RecursiveMode::NonRecursive) {
            Ok(()) => watched += 1,
            Err(e) => {
                if failed == 0 {
                    warn!(path = %entry.path().display(), error = %e, "Failed to watch directory");
                }
                unwatched.record(entry.path(), e.to_string());
                failed += 1;
            }
        }
    }
    (watched, failed)
}

/// The shortest time between two rescans asked for by watcher errors. An
/// error from the OS watcher (its event stream failed to read) may have
/// lost events, so the roots are reconciled; a rescan of a million files
/// takes about 40 s, so an error that repeats must not keep one running.
const ERROR_RESCAN_GAP: Duration = Duration::from_secs(300);

impl FileWatcher {
    /// Create and start a new file watcher
    pub fn new(config: WatcherConfig) -> Result<Self> {
        Self::with_capacity(config, EVENT_QUEUE_CAPACITY)
    }

    /// [`Self::new`] with a queue of `capacity` events (tests use a small one).
    fn with_capacity(config: WatcherConfig, capacity: usize) -> Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<FileChange>(capacity);
        let per_directory = cfg!(target_os = "linux");
        let rescan = Arc::new(AtomicBool::new(false));

        // Compile exclude patterns into a real glob filter (same semantics as file
        // discovery). The previous approach trimmed `**/.git/**` down to `.git` and
        // substring-matched, which wrongly excluded `.github/` and `.gitignore` and
        // failed entirely on Windows backslash paths.
        let exclude_filter = Arc::new(
            PathFilter::exclude_only(&config.exclude_patterns).unwrap_or_else(|e| {
                warn!(
                    "Invalid watcher exclude pattern(s): {}; exclusions disabled",
                    e
                );
                PathFilter::default()
            }),
        );

        let handler_exclude = Arc::clone(&exclude_filter);
        let handler_rescan = Arc::clone(&rescan);
        let queued = Arc::new(AtomicUsize::new(0));
        let handler_queued = Arc::clone(&queued);
        let in_queue = Arc::new(Mutex::new(QueuedPaths::new()));
        let handler_in_queue = Arc::clone(&in_queue);
        let unwatched = Arc::new(FolderProblems::default());
        let skip: Arc<[PathBuf]> = config.skip.clone().into();
        let handler_skip = Arc::clone(&skip);
        let mut last_error_rescan: Option<Instant> = None;
        // Sorting events into changes (disk checks, exclude matches, the
        // queue lock) runs on a thread of its own: the OS watcher's thread
        // only moves events into `raw`, so it keeps the OS queue drained.
        let mut sort_event = move |result: notify::Result<Event>| {
            match result {
                Ok(event) => {
                    if cfg!(feature = "failpoints")
                        && event
                            .paths
                            .iter()
                            .any(|p| crate::faults::fires("watch.overflow", p))
                    {
                        // As if the OS queue overflowed: this event is lost.
                        warn!("File watcher lost events; the watched paths will be rescanned");
                        handler_rescan.store(true, Ordering::Release);
                        return;
                    }
                    if event.need_rescan() {
                        warn!("File watcher lost events; the watched paths will be rescanned");
                        handler_rescan.store(true, Ordering::Release);
                    }
                    // A save of a file whose change is still queued: skip
                    // the disk checks and the exclude match as well (they
                    // made this thread fall behind the OS queue during
                    // bursts of saves).
                    if is_content_write(&event)
                        && repeats_queued_writes(&lock_queue(&handler_in_queue), &event.paths)
                    {
                        return;
                    }
                    for change in hints_for(&event, &handler_exclude)
                        .into_iter()
                        .filter(|c| !c.paths().iter().all(|p| is_skipped(&handler_skip, p)))
                    {
                        let paths: Vec<PathBuf> = change.paths().into_iter().cloned().collect();
                        let last = change.single().map(|(_, kind)| kind);
                        // Sent and counted under the lock, so the receiver
                        // never takes it off the count before it is on it.
                        let mut in_queue = lock_queue(&handler_in_queue);
                        if repeats_queued(&in_queue, &change) {
                            continue;
                        }
                        let sent = tx.try_send(change);
                        if sent.is_ok() {
                            for path in paths {
                                let queued = in_queue.entry(path).or_insert(Queued {
                                    events: 0,
                                    last: None,
                                });
                                if queued.events == 0 {
                                    handler_queued.fetch_add(1, Ordering::AcqRel);
                                }
                                queued.events += 1;
                                queued.last = last;
                            }
                        }
                        drop(in_queue);
                        match sent {
                            Ok(()) => {}
                            Err(mpsc::TrySendError::Full(_)) => {
                                if !handler_rescan.swap(true, Ordering::AcqRel) {
                                    warn!(
                                        capacity = EVENT_QUEUE_CAPACITY,
                                        "File change queue full; the watched paths will be rescanned"
                                    );
                                }
                            }
                            Err(mpsc::TrySendError::Disconnected(_)) => {
                                debug!("File watcher channel closed");
                                return;
                            }
                        }
                    }
                }
                Err(error) => {
                    // The OS watcher could not deliver events: some may be
                    // lost, so reconcile the roots (this used to only log),
                    // at most once per `ERROR_RESCAN_GAP`.
                    let due = last_error_rescan.is_none_or(|t| t.elapsed() >= ERROR_RESCAN_GAP);
                    if due {
                        last_error_rescan = Some(Instant::now());
                        error!(
                            "File watcher error: {:?}; the watched paths will be rescanned",
                            error
                        );
                        handler_rescan.store(true, Ordering::Release);
                    } else {
                        error!("File watcher error: {:?}", error);
                    }
                }
            }
        };
        let (raw_tx, raw_rx) = mpsc::channel::<notify::Result<Event>>();
        let raw_backlog = Arc::new(AtomicUsize::new(0));
        let sorter_backlog = Arc::clone(&raw_backlog);
        std::thread::Builder::new()
            .name("fcs-watch-events".into())
            .spawn(move || {
                // Ends when the OS watcher (and with it `raw_tx`) is dropped.
                while let Ok(result) = raw_rx.recv() {
                    sorter_backlog.fetch_sub(1, Ordering::AcqRel);
                    sort_event(result);
                }
            })?;
        let os_rescan = Arc::clone(&rescan);
        let mut watcher = RecommendedWatcher::new(
            move |result: notify::Result<Event>| {
                if raw_backlog.fetch_add(1, Ordering::AcqRel) >= RAW_BACKLOG_LIMIT {
                    raw_backlog.fetch_sub(1, Ordering::AcqRel);
                    if !os_rescan.swap(true, Ordering::AcqRel) {
                        warn!(
                            limit = RAW_BACKLOG_LIMIT,
                            "File events arrive faster than they are sorted; the watched paths will be rescanned"
                        );
                    }
                    return;
                }
                if raw_tx.send(result).is_err() {
                    raw_backlog.fetch_sub(1, Ordering::AcqRel);
                }
            },
            // Access events (a file opened, a file closed) say nothing
            // hints_for uses; not asking for them halves what a save puts
            // in the OS queue (open, truncate, write, close -> truncate,
            // write).
            notify::Config::default().with_event_kinds(notify::EventKindMask::CORE),
        )?;

        // Watch all configured paths; per-path failures are non-fatal so that a single
        // over-limit directory does not prevent watching the remaining paths.
        let mut watched = 0usize;
        let mut watch_errors = 0usize;
        let mut roots = Vec::new();
        for path in &config.paths {
            if is_skipped(&skip, path) {
                info!(path = %path.display(), "Not watching (rescanned on a timer instead)");
                continue;
            }
            if path.exists() {
                if per_directory {
                    let (ok, failed) =
                        watch_tree(&mut watcher, path, &exclude_filter, &skip, &unwatched);
                    if ok > 0 {
                        info!(
                            path = %path.display(),
                            directories = ok,
                            failed,
                            "Watching directory tree for changes"
                        );
                        watched += 1;
                        roots.push(path.clone());
                    } else {
                        warn!(path = %path.display(), failed, "Failed to watch path (skipping)");
                        watch_errors += 1;
                    }
                    continue;
                }
                match watcher.watch(path, RecursiveMode::Recursive) {
                    Ok(()) => {
                        info!(path = %path.display(), "Watching directory for changes");
                        watched += 1;
                        roots.push(path.clone());
                    }
                    Err(e) => {
                        warn!(
                            path = %path.display(),
                            error = %e,
                            "Failed to watch path (skipping)"
                        );
                        unwatched.record(path, e.to_string());
                        watch_errors += 1;
                    }
                }
            } else {
                warn!(path = %path.display(), "Watch path does not exist, skipping");
            }
        }

        if watched == 0 && watch_errors > 0 {
            anyhow::bail!(
                "OS file watch limit reached for all {} configured path(s). \
                On Linux, increase the limit with: \
                sudo sysctl -w fs.inotify.max_user_watches=524288 \
                (add to /etc/sysctl.conf to persist across reboots). \
                Alternatively, set `watch = false` in your config to disable file watching.",
                watch_errors
            );
        }

        if watch_errors > 0 {
            warn!(
                watched = watched,
                failed = watch_errors,
                "Some watch paths failed due to OS watch limit; \
                incremental indexing may miss changes in those directories. \
                On Linux: sudo sysctl -w fs.inotify.max_user_watches=524288"
            );
        }

        Ok(Self {
            rx,
            watcher,
            exclude_filter,
            per_directory,
            roots,
            rescan,
            queued,
            in_queue,
            unwatched,
            skip,
        })
    }

    /// Folders that could not be watched (the OS watch limit, a folder that
    /// can't be listed): changes in them are not seen until a rescan. The
    /// watch loop shares it with the engine, which reports the count.
    pub fn unwatched_folders(&self) -> Arc<FolderProblems> {
        Arc::clone(&self.unwatched)
    }

    /// Make sure `dir` (a directory that was just created or moved into a
    /// watched tree) and everything under it is watched. A no-op where roots
    /// are watched recursively, or when `dir` is excluded.
    pub fn ensure_watched(&mut self, dir: &Path) {
        if !self.per_directory
            || !dir.is_dir()
            || dir_is_excluded(&self.exclude_filter, dir)
            || is_skipped(&self.skip, dir)
        {
            return;
        }
        let (watched, failed) = watch_tree(
            &mut self.watcher,
            dir,
            &self.exclude_filter,
            &self.skip,
            &self.unwatched,
        );
        debug!(path = %dir.display(), watched, failed, "Added watches for new directory");
    }

    /// If events were lost since the last call, the watched roots (to be
    /// reconciled with the disk); otherwise empty.
    pub fn take_rescan(&self) -> Vec<PathBuf> {
        if self.rescan.swap(false, Ordering::AcqRel) {
            self.unwatched.forget_missing();
            self.roots.clone()
        } else {
            Vec::new()
        }
    }

    /// The count of files with an event queued and not received yet (not
    /// of events: one save can raise several), kept current by the watcher
    /// thread and the receive methods, so a search can report changes
    /// nobody has applied yet.
    pub fn queued_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.queued)
    }

    /// One event taken off the queue.
    fn received(&self, change: Option<FileChange>) -> Option<FileChange> {
        if let Some(change) = &change {
            let mut in_queue = lock_queue(&self.in_queue);
            for path in change.paths() {
                if let Some(queued) = in_queue.get_mut(path) {
                    queued.events -= 1;
                    if queued.events == 0 {
                        in_queue.remove(path);
                        self.queued.fetch_sub(1, Ordering::AcqRel);
                    }
                }
            }
        }
        change
    }

    /// Try to receive a file change event without blocking
    pub fn try_recv(&self) -> Option<FileChange> {
        self.received(self.rx.try_recv().ok())
    }

    /// Receive a file change event, blocking until one is available
    pub fn recv(&self) -> Option<FileChange> {
        self.received(self.rx.recv().ok())
    }

    /// Receive a file change event with a timeout
    pub fn recv_timeout(&self, timeout: Duration) -> Option<FileChange> {
        self.received(self.rx.recv_timeout(timeout).ok())
    }
}

/// The paths a notify event says may have changed, as hints.
///
/// Every non-excluded file path is reported: `Deleted` if it is gone now,
/// `Modified` otherwise (the consumer re-checks the disk either way, so a
/// stale guess is harmless). A directory is reported only when it appeared,
/// vanished or was renamed, since those change what is under it; metadata
/// and access events on a directory say nothing about its files.
fn hints_for(event: &Event, exclude_filter: &PathFilter) -> Vec<FileChange> {
    use notify::event::ModifyKind;
    if matches!(event.kind, EventKind::Access(_)) {
        return Vec::new();
    }
    let changes_tree = matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
    );
    event
        .paths
        .iter()
        .filter(|p| !should_exclude(p, exclude_filter))
        .filter_map(|p| {
            if p.is_dir() {
                changes_tree.then(|| FileChange::Modified(p.clone()))
            } else if p.exists() {
                Some(FileChange::Modified(p.clone()))
            } else {
                Some(FileChange::Deleted(p.clone()))
            }
        })
        .collect()
}

/// Check if a path should be excluded using the compiled glob filter.
pub fn should_exclude(path: &Path, exclude_filter: &PathFilter) -> bool {
    exclude_filter.is_excluded(&path.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_exclude() {
        let filter = PathFilter::exclude_only(&[
            "**/node_modules/**".to_string(),
            "**/.git/**".to_string(),
            "**/target/**".to_string(),
        ])
        .unwrap();

        // Files inside excluded directories are excluded.
        assert!(should_exclude(
            Path::new("/project/node_modules/package/index.js"),
            &filter
        ));
        assert!(should_exclude(
            Path::new("/project/.git/objects/abc"),
            &filter
        ));

        // Regression: `.git` must NOT swallow `.github/` or `.gitignore`.
        assert!(!should_exclude(
            Path::new("/project/.github/workflows/ci.yml"),
            &filter
        ));
        assert!(!should_exclude(Path::new("/project/.gitignore"), &filter));
        // Regression: `target` must NOT swallow `targeted.rs`.
        assert!(!should_exclude(
            Path::new("/project/src/targeted.rs"),
            &filter
        ));
        assert!(!should_exclude(Path::new("/project/src/main.rs"), &filter));
    }

    #[test]
    fn test_should_exclude_windows_paths() {
        let filter = PathFilter::exclude_only(&["**/target/**".to_string()]).unwrap();
        // Backslash paths must match too (previous substring approach failed here).
        assert!(should_exclude(
            Path::new(r"C:\proj\target\debug\app.exe"),
            &filter
        ));
        assert!(!should_exclude(Path::new(r"C:\proj\src\main.rs"), &filter));
    }

    #[test]
    fn test_bare_name_exclude_matches_contents() {
        // A bare directory name (no glob meta) must exclude its contents too.
        let filter = PathFilter::exclude_only(&["node_modules".to_string()]).unwrap();
        assert!(filter.is_excluded("/p/node_modules/pkg/index.js"));
        assert!(!filter.is_excluded("/p/src/main.rs"));
    }

    #[test]
    fn test_watcher_config_default() {
        let config = WatcherConfig::default();
        assert!(config.paths.is_empty());
        assert!(!config.exclude_patterns.is_empty());
    }

    /// One file saved many times is one change still to apply, not one per
    /// event (the scoreboard saw 372,534 pending for 250,000 changed files).
    #[test]
    fn queued_count_is_files_not_events() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let watcher = FileWatcher::new(WatcherConfig {
            paths: vec![root.clone()],
            exclude_patterns: Vec::new(),
            skip: Vec::new(),
        })
        .unwrap();
        let queued = watcher.queued_counter();
        let file = root.join("a.txt");
        let other = root.join("b.txt");
        for i in 0..20 {
            std::fs::write(&file, format!("version {i}")).unwrap();
        }
        std::fs::write(&other, "x").unwrap();

        // Let the events arrive, without taking any off the queue, until
        // the count has settled.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut last = usize::MAX;
        while std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(300));
            let now = queued.load(Ordering::Acquire);
            if now == last && now >= 2 {
                break;
            }
            last = now;
        }
        let pending = queued.load(Ordering::Acquire);
        let mut events = 0;
        let mut paths = std::collections::HashSet::new();
        while let Some(change) = watcher.recv_timeout(Duration::from_millis(500)) {
            events += 1;
            paths.extend(change.paths().into_iter().cloned());
        }
        // Some backends also name the folder (FSEvents on macOS), so the
        // paths are counted rather than assumed to be the two files.
        assert!(paths.contains(&file) && paths.contains(&other), "{paths:?}");
        assert_eq!(pending, paths.len(), "one per path: {paths:?}");
        // inotify raises several events per save; a repeat of the change
        // already waiting for a file is not queued.
        if cfg!(target_os = "linux") {
            assert_eq!(events, paths.len(), "one queued event per file");
        }
        assert_eq!(queued.load(Ordering::Acquire), 0, "all received");
    }

    /// Saving more files than the queue holds events, while nothing takes
    /// them off, used to fill the queue (two events a save on Linux) and
    /// rescan every root: the nightly deep-tree scoreboard's branch switch
    /// (40,000 files) did that on slow runners. Repeats are not queued now,
    /// so the queue holds one change per file and nothing is lost.
    #[test]
    fn saves_of_waiting_files_do_not_fill_the_queue() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let files: Vec<PathBuf> = (0..300).map(|i| root.join(format!("f{i}.py"))).collect();
        for f in &files {
            std::fs::write(f, "x = 0\n").unwrap();
        }
        let watcher = FileWatcher::with_capacity(
            WatcherConfig {
                paths: vec![root.clone()],
                exclude_patterns: Vec::new(),
                skip: Vec::new(),
            },
            400,
        )
        .unwrap();
        let queued = watcher.queued_counter();
        // Each file saved three times: at least 600 events on Linux, more
        // than the 400 the queue holds, for 300 files.
        for round in 1..=3 {
            for f in &files {
                std::fs::write(f, format!("x = {round}\n")).unwrap();
            }
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while queued.load(Ordering::Acquire) < files.len() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(300));
        assert!(watcher.take_rescan().is_empty(), "the queue overflowed");
        let mut seen = std::collections::HashSet::new();
        while let Some(change) = watcher.recv_timeout(Duration::from_millis(500)) {
            seen.extend(change.paths().into_iter().cloned());
        }
        for f in &files {
            assert!(seen.contains(f), "{} never queued", f.display());
        }
        assert_eq!(queued.load(Ordering::Acquire), 0, "all received");
    }

    /// A change of a different kind from the one waiting is still queued,
    /// and a save after the waiting change was taken is queued again.
    #[test]
    fn only_a_repeat_of_the_waiting_change_is_left_out() {
        let mut in_queue = QueuedPaths::new();
        let a = PathBuf::from("/r/a.py");
        let modified = FileChange::Modified(a.clone());
        let deleted = FileChange::Deleted(a.clone());
        let renamed = FileChange::Renamed {
            from: a.clone(),
            to: PathBuf::from("/r/b.py"),
        };
        assert!(!repeats_queued(&in_queue, &modified), "nothing waiting");
        in_queue.insert(
            a.clone(),
            Queued {
                events: 1,
                last: Some(HintKind::Modified),
            },
        );
        assert!(repeats_queued(&in_queue, &modified));
        assert!(!repeats_queued(&in_queue, &deleted));
        assert!(!repeats_queued(&in_queue, &renamed), "renames always queue");
        in_queue.insert(
            a.clone(),
            Queued {
                events: 2,
                last: None,
            },
        );
        assert!(!repeats_queued(&in_queue, &modified), "after a rename");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod unwatched_folder_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A folder the watcher cannot list gets no watch; it is now counted
    /// (it used to be dropped by `walker.flatten()` without a word).
    #[test]
    fn a_folder_that_cannot_be_listed_is_counted_as_unwatched() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let locked = root.join("locked");
        std::fs::create_dir_all(locked.join("inner")).unwrap();
        std::fs::create_dir_all(root.join("ok")).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&locked).is_ok() {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            eprintln!("skipped: permissions are not enforced for this user");
            return;
        }
        let watcher = FileWatcher::new(WatcherConfig {
            paths: vec![root.clone()],
            exclude_patterns: vec![],
            skip: Vec::new(),
        });
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let watcher = watcher.unwrap();
        let unwatched: Vec<PathBuf> = watcher
            .unwatched_folders()
            .list()
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        assert_eq!(unwatched, vec![locked]);
    }
}
