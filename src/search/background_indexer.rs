//! Background indexing module for the keyword search engine.
//!
//! Handles file discovery, parallel batch indexing, persistence loading/saving,
//! and progress reporting via terminal and WebSocket broadcast.

use crate::config::IndexerConfig;
use crate::search::engine_lock;
use crate::search::file_discovery::{FileDiscoveryConfig, FileDiscoveryIterator};
use crate::search::{
    IndexingProgress, IndexingStatus, LoadIndexResult, LoadingPhase, PartialIndexedFile,
    PreIndexedFile, ProgressBroadcaster, SearchEngine, SharedIndexingProgress,
};
use crate::utils::{format_bytes, format_number};

use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tracing::{debug, info};

/// Channel buffer size for file discovery pipeline.
const CHANNEL_BUFFER: usize = 5000;

/// Configuration for the background indexer.
pub struct BackgroundIndexerConfig {
    /// The indexer configuration from the config file.
    pub indexer_config: IndexerConfig,

    /// Shared reference to the search engine.
    pub engine: Arc<RwLock<SearchEngine>>,

    /// Shared indexing progress state for UI visibility.
    pub progress: SharedIndexingProgress,

    /// Broadcast channel for WebSocket progress updates.
    pub progress_tx: ProgressBroadcaster,

    /// Set by the server on SIGINT/SIGTERM. The indexer stops discovering and
    /// batching as soon as it observes this, then falls through to its normal
    /// finalize + save so a partial checkpoint is persisted before exit.
    pub shutdown: Arc<AtomicBool>,
}

/// Helper to update progress and broadcast to WebSocket clients.
fn broadcast_progress(
    progress: &SharedIndexingProgress,
    tx: &ProgressBroadcaster,
    update_fn: impl FnOnce(&mut IndexingProgress),
) {
    if let Ok(mut p) = progress.write() {
        update_fn(&mut p);
        // Broadcast to WebSocket clients (ignore errors if no subscribers)
        let _ = tx.send(p.clone());
    }
}

/// Progress bar manager for terminal output.
struct ProgressBarManager {
    progress_bar: Arc<Mutex<ProgressBar>>,
    spinner_style: Arc<ProgressStyle>,
    bar_style: Arc<ProgressStyle>,
}

impl ProgressBarManager {
    fn new() -> Self {
        let spinner_style = ProgressStyle::default_spinner()
            .template("{spinner:.green} {msg}")
            .unwrap();

        let bar_style = ProgressStyle::default_bar()
            .template("{msg}\n{spinner:.green} [{elapsed_precise}] [{wide_bar:.cyan/blue}] {pos}/{len} ({eta})")
            .unwrap()
            .progress_chars("█▓░");

        let progress_bar = ProgressBar::new_spinner();
        progress_bar.set_style(spinner_style.clone());
        progress_bar.enable_steady_tick(std::time::Duration::from_millis(80));

        Self {
            progress_bar: Arc::new(Mutex::new(progress_bar)),
            spinner_style: Arc::new(spinner_style),
            bar_style: Arc::new(bar_style),
        }
    }

    fn set_spinner(&self, message: &str) {
        if let Ok(pb) = self.progress_bar.lock() {
            pb.set_style(self.spinner_style.as_ref().clone());
            pb.set_message(message.to_string());
        }
    }

    fn set_bar(&self, total: u64, position: u64, message: &str) {
        if let Ok(pb) = self.progress_bar.lock() {
            pb.set_style(self.bar_style.as_ref().clone());
            pb.set_length(total);
            pb.set_position(position);
            pb.set_message(message.to_string());
        }
    }

    fn finish(&self) {
        if let Ok(pb) = self.progress_bar.lock() {
            pb.finish_and_clear();
        }
    }

    /// Update the terminal progress bar based on loading phase.
    fn update_for_loading_phase(
        &self,
        phase: LoadingPhase,
        total: Option<usize>,
        processed: Option<usize>,
    ) {
        match phase {
            LoadingPhase::ReadingFile => {
                self.set_spinner("📖 Reading index file from disk...");
            }
            LoadingPhase::Deserializing => {
                self.set_spinner("🔄 Deserializing index data...");
            }
            LoadingPhase::CheckingFiles => {
                if let (Some(total), Some(processed)) = (total, processed) {
                    self.set_bar(
                        total as u64,
                        processed as u64,
                        "🔍 Checking files for changes",
                    );
                }
            }
            LoadingPhase::RestoringTrigrams => {
                self.set_spinner("🧠 Restoring search index...");
            }
            LoadingPhase::MappingFiles => {
                self.set_spinner("📁 Registering files...");
            }
            LoadingPhase::RebuildingSymbols => {
                if let (Some(total), Some(processed)) = (total, processed) {
                    self.set_bar(
                        total as u64,
                        processed as u64,
                        "🔧 Rebuilding symbols and imports",
                    );
                } else {
                    self.set_spinner("🔧 Rebuilding symbols and imports...");
                }
            }
            LoadingPhase::None => {}
        }
    }
}

/// Run the background indexing process.
///
/// This function handles:
/// - Loading persisted index if available
/// - Discovering files to index (new or stale)
/// - Parallel batch indexing with rayon
/// - Incremental import resolution
/// - Progress reporting to terminal and WebSocket
/// - Saving index after completion if configured
pub fn run(config: BackgroundIndexerConfig) {
    // Configure rayon with larger stack size (8MB) to handle tree-sitter recursion
    rayon::ThreadPoolBuilder::new()
        .stack_size(8 * 1024 * 1024)
        .build_global()
        .ok(); // Ignore error if already initialized

    let BackgroundIndexerConfig {
        indexer_config,
        engine: index_engine,
        progress: index_progress,
        progress_tx: index_progress_tx,
        shutdown,
    } = config;

    let total_start = Instant::now();
    // Everything on disk before this moment is in the index once the run
    // completes; later writes need the watcher (see `IndexFreshness`).
    let scan_started_ms = crate::search::unix_now_ms();
    info!("Background indexing {} path(s)", indexer_config.paths.len());

    // Propagate enable_symbols setting to the engine so that all code paths
    // (index_file, rebuild_symbols_and_dependencies, etc.) respect it.
    // Also register root paths so that search results and file_handler can
    // return root-relative display paths instead of full OS paths.
    {
        let mut engine = engine_lock::write(&index_engine);
        engine.enable_symbols = indexer_config.enable_symbols;
        engine.branches = indexer_config.branch_layout();
        engine.transcode_non_utf8 = indexer_config.transcode_non_utf8;
        engine.max_file_size = indexer_config.max_file_size;
        engine.show_root_name = indexer_config.show_root_name;
        engine.building = true;
        for path in &indexer_config.paths {
            engine.add_root_path(path);
        }
    }

    // Log active persistence settings so the user knows what to expect
    if let Some(ref p) = indexer_config.index_path {
        info!(
            index_path = %p,
            save_after_build = indexer_config.save_after_build,
            save_after_updates = indexer_config.save_after_updates,
            checkpoint_interval_files = indexer_config.checkpoint_interval_files,
            "Index persistence enabled"
        );
    } else {
        tracing::warn!(
            "Index persistence OFF: indexer.index_path is not set, so this index is kept \
             in memory only. It will be lost when the server stops and rebuilt from \
             scratch on the next start. Set index_path under [indexer] to keep it."
        );
    }

    // Initialize progress
    broadcast_progress(&index_progress, &index_progress_tx, |p| {
        *p = IndexingProgress::start()
    });

    // Try to load persisted index if configured
    let (load_result, loaded_from_persistence) = try_load_persisted_index(
        &indexer_config,
        &index_engine,
        &index_progress,
        &index_progress_tx,
    );

    // Determine what needs to be indexed.
    // When restoring from a checkpoint, always scan all configured paths so
    // that files not yet indexed at the time of the checkpoint (e.g. because
    // the process was killed mid-build) are picked up.  Files that are already
    // in the index and unchanged are skipped inside the discovery thread via
    // the `already_indexed_files` set.
    let paths_to_index: Vec<String> = if loaded_from_persistence {
        let mut paths = indexer_config.paths.clone();
        // Also include any completely new paths that weren't in the old config.
        if let Some(ref result) = load_result {
            for p in &result.new_paths {
                if !paths.contains(p) {
                    paths.push(p.clone());
                }
            }
        }
        paths
    } else if let Some(ref result) = load_result {
        result.new_paths.clone()
    } else {
        indexer_config.paths.clone()
    };

    // Build the skip set: files already validly indexed (unchanged mtime/size).
    // Only populated when we loaded from a checkpoint so that re-scanning the
    // configured paths doesn't re-index files that are already up to date.
    let already_indexed_files: std::collections::HashSet<PathBuf> = if loaded_from_persistence {
        load_result
            .as_ref()
            .map(|r| r.already_indexed_files.iter().cloned().collect())
            .unwrap_or_default()
    } else {
        std::collections::HashSet::new()
    };
    let already_indexed_files = Arc::new(already_indexed_files);

    if loaded_from_persistence && !already_indexed_files.is_empty() {
        info!(
            already_indexed = already_indexed_files.len(),
            scanning_paths = paths_to_index.len(),
            "Checkpoint loaded - scanning all paths for unindexed files (skipping already-indexed)"
        );
    }

    let stale_files: Vec<PathBuf> = load_result
        .as_ref()
        .map(|r| r.stale_files.clone())
        .unwrap_or_default();

    // Count removed entries so the final save is not skipped when files were
    // deleted from disk but no stale/new files needed re-indexing
    // (total_indexed == 0 but removed_files_count > 0 means the index changed).
    // Re-extracted symbols count as a change too: the file on disk still
    // holds the old extractor's output.
    let removed_files_count = load_result
        .as_ref()
        .map(|r| r.removed_files.len() + r.removed_paths.len() + usize::from(r.symbols_reextracted))
        .unwrap_or(0);

    // Run the indexing pipeline
    let (total_indexed, batch_num, final_discovered) = run_indexing_pipeline(
        &paths_to_index,
        stale_files,
        &indexer_config,
        &index_engine,
        &index_progress,
        &index_progress_tx,
        loaded_from_persistence,
        already_indexed_files,
        &shutdown,
    );
    if shutdown.load(Ordering::Acquire) {
        info!(
            files_indexed = total_indexed,
            "Indexing interrupted by shutdown; saving what was indexed as a checkpoint"
        );
    }

    // Final import resolution
    finalize_imports(&index_engine, &index_progress, &index_progress_tx);

    // Log completion stats
    let elapsed = total_start.elapsed();
    log_completion_stats(total_indexed, final_discovered, elapsed, &index_engine);

    // Save index if configured
    if indexer_config.save_after_build {
        save_index_if_needed(
            &indexer_config,
            &index_engine,
            loaded_from_persistence,
            total_indexed,
            removed_files_count,
            SaveKind::Checkpoint,
        );
    }

    // Update progress: completed
    let actual_file_count = index_engine
        .read()
        .map(|e| e.get_stats().num_files)
        .unwrap_or(0);

    let files_per_sec = if elapsed.as_secs_f64() > 0.0 {
        total_indexed as f64 / elapsed.as_secs_f64()
    } else {
        0.0
    };

    {
        let mut engine = engine_lock::write(&index_engine);
        engine.synced_at_ms = Some(scan_started_ms);
        engine.building = false;
        // Branch folders with no indexed file yet are branches too.
        engine.refresh_branch_dirs();
    }
    broadcast_progress(&index_progress, &index_progress_tx, |p| {
        p.status = IndexingStatus::Completed;
        p.files_indexed = actual_file_count;
        p.files_discovered = if loaded_from_persistence {
            actual_file_count
        } else {
            final_discovered
        };
        p.current_path = None;
        p.total_batches = batch_num;
        p.current_batch = batch_num;
        p.message = if loaded_from_persistence && total_indexed < actual_file_count {
            format!(
                "Ready: {} files loaded from cache, {} updated in {:.1}s",
                actual_file_count,
                total_indexed,
                elapsed.as_secs_f64()
            )
        } else {
            format!(
                "Indexing complete: {} files in {:.1}s ({:.0} files/sec)",
                actual_file_count,
                elapsed.as_secs_f64(),
                files_per_sec
            )
        };
    });
}

/// Try to load a persisted index from disk.
fn try_load_persisted_index(
    indexer_config: &IndexerConfig,
    index_engine: &Arc<RwLock<SearchEngine>>,
    index_progress: &SharedIndexingProgress,
    index_progress_tx: &ProgressBroadcaster,
) -> (Option<LoadIndexResult>, bool) {
    let Some(ref index_path_str) = indexer_config.index_path else {
        return (None, false);
    };

    let index_path = Path::new(index_path_str);
    if !index_path.exists() {
        return (None, false);
    }

    broadcast_progress(index_progress, index_progress_tx, |p| {
        p.status = IndexingStatus::LoadingIndex;
        p.loading_phase = LoadingPhase::ReadingFile;
        p.message = String::from("Loading persisted index...");
    });

    info!(path = %index_path.display(), "Attempting to load persisted index");

    let pb_manager = ProgressBarManager::new();
    pb_manager.set_spinner("📂 Loading persisted index...");

    // Load into a side engine with the same settings and swap it in under
    // one short write lock: the load takes seconds on a large tree, and
    // holding the engine's write lock for all of it turned searches away.
    let mut loaded = engine_lock::write(index_engine).empty_with_settings();
    let result = {
        let engine = &mut loaded;

        // Create a callback that updates both WebSocket progress and terminal progress bar
        let progress_ref = index_progress;
        let tx_ref = index_progress_tx;

        engine.load_index_with_progress(
            index_path,
            indexer_config,
            |phase, total, processed, message| {
                // Update broadcast progress for web UI
                broadcast_progress(progress_ref, tx_ref, |p| {
                    p.loading_phase = phase;
                    p.loading_total_files = total;
                    p.loading_files_processed = processed;
                    p.message = message.to_string();
                });

                // Update terminal progress bar
                pb_manager.update_for_loading_phase(phase, total, processed);
            },
        )
    };

    pb_manager.finish();

    match result {
        Ok(result) => {
            let files_loaded = loaded.get_stats().num_files;
            engine_lock::write(index_engine).adopt_index(loaded);
            crate::heap_size::return_freed_memory();

            println!(
                "✅ Loaded {} files from persisted index",
                format_number(files_loaded)
            );
            if !result.stale_files.is_empty() || !result.new_paths.is_empty() {
                println!(
                    "   {} stale files to re-index, {} new paths to scan",
                    result.stale_files.len(),
                    result.new_paths.len()
                );
            }

            info!(
                files_loaded = files_loaded,
                stale_files = result.stale_files.len(),
                removed_files = result.removed_files.len(),
                new_paths = result.new_paths.len(),
                config_compatible = result.config_compatible,
                "Loaded persisted index"
            );

            broadcast_progress(index_progress, index_progress_tx, |p| {
                p.files_indexed = files_loaded;
                p.files_loaded_from_cache = files_loaded;
                p.loading_phase = LoadingPhase::None;
                p.loading_total_files = None;
                p.loading_files_processed = None;
                p.message = format!("Loaded {} files from cache, reconciling...", files_loaded);
            });

            (Some(result), true)
        }
        Err(e) => {
            tracing::warn!(error = %e, "Failed to load persisted index, will rebuild");
            (None, false)
        }
    }
}

/// Run the main indexing pipeline with file discovery and batch processing.
#[allow(clippy::too_many_arguments)]
fn run_indexing_pipeline(
    paths_to_index: &[String],
    stale_files: Vec<PathBuf>,
    indexer_config: &IndexerConfig,
    index_engine: &Arc<RwLock<SearchEngine>>,
    index_progress: &SharedIndexingProgress,
    index_progress_tx: &ProgressBroadcaster,
    loaded_from_persistence: bool,
    already_indexed_files: Arc<std::collections::HashSet<PathBuf>>,
    shutdown: &Arc<AtomicBool>,
) -> (usize, usize, usize) {
    let (tx, rx) = mpsc::sync_channel::<PathBuf>(CHANNEL_BUFFER);

    // When reconciling after a cache load, seed the discovery counter with the
    // number of files already in the index so that `files_discovered` in the
    // progress struct always reflects the *total* file count (cached + new).
    // This prevents `files_indexed > files_discovered` in the UI, which looks
    // broken, and also lets `progress_percent` compute a meaningful percentage
    // for the reconciliation phase.
    let discovery_offset = if loaded_from_persistence {
        index_progress
            .read()
            .map(|p| p.files_loaded_from_cache)
            .unwrap_or(0)
    } else {
        0
    };

    // Shared counters for progress tracking
    let files_discovered = Arc::new(AtomicUsize::new(discovery_offset));
    let discovery_done = Arc::new(AtomicBool::new(false));
    let unreadable_folders = Arc::clone(
        &index_engine
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .watch_backlog
            .unreadable_folders,
    );

    // After a load, the saved folder stamps say which folders changed since
    // the last complete walk: only those are read (see `dir_stamps`).
    let restart_plan = if loaded_from_persistence {
        let roots: Vec<PathBuf> = paths_to_index.iter().map(PathBuf::from).collect();
        let engine = index_engine.read().unwrap_or_else(|p| p.into_inner());
        engine.dir_stamps.as_ref().and_then(|stamps| {
            crate::search::dir_stamps::plan_restart(stamps, &roots, &engine.indexed_files_per_dir())
        })
    } else {
        None
    };
    let stamps_out: Arc<std::sync::Mutex<Option<crate::index::DirStamps>>> = Arc::default();

    // Spawn file discovery thread
    let discovery_handle = spawn_discovery_thread(
        restart_plan,
        stamps_out.clone(),
        indexer_config.discovery_config(paths_to_index.to_vec()),
        unreadable_folders,
        stale_files,
        tx,
        files_discovered.clone(),
        discovery_done.clone(),
        index_progress.clone(),
        index_progress_tx.clone(),
        already_indexed_files,
        shutdown.clone(),
    );

    // Update status and pre-seed files_discovered to match the atomic offset so
    // the initial broadcast is consistent before the discovery thread fires.
    broadcast_progress(index_progress, index_progress_tx, |p| {
        if loaded_from_persistence {
            p.status = IndexingStatus::Reconciling;
            p.files_discovered = discovery_offset;
            p.message = String::from("Reconciling index with filesystem...");
        } else {
            p.status = IndexingStatus::Indexing;
            p.message = String::from("Discovering and indexing files...");
        }
    });

    // Main indexing loop
    let (total_indexed, batch_num) = process_batches(
        rx,
        &files_discovered,
        &discovery_done,
        index_engine,
        index_progress,
        index_progress_tx,
        indexer_config,
        loaded_from_persistence,
        shutdown,
    );

    // Wait for discovery thread; log if it panicked
    if let Err(e) = discovery_handle.join() {
        tracing::error!("File discovery thread panicked: {:?}", e);
    } else if let Some(stamps) = stamps_out.lock().ok().and_then(|mut s| s.take()) {
        // A walk cut short leaves the stamps from the load: they still
        // describe the last complete walk.
        index_engine
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .dir_stamps = Some(stamps);
    }

    let final_discovered = files_discovered.load(Ordering::Relaxed);

    // Update total batches
    broadcast_progress(index_progress, index_progress_tx, |p| {
        p.files_discovered = final_discovered;
        p.total_batches = batch_num;
        p.current_batch = batch_num;
    });

    (total_indexed, batch_num, final_discovered)
}

/// Spawn the file discovery thread.
#[allow(clippy::too_many_arguments)]
fn spawn_discovery_thread(
    restart_plan: Option<crate::search::dir_stamps::RestartPlan>,
    stamps_out: Arc<std::sync::Mutex<Option<crate::index::DirStamps>>>,
    discovery_config: FileDiscoveryConfig,
    unreadable_folders: Arc<crate::search::FolderProblems>,
    stale_files: Vec<PathBuf>,
    tx: SyncSender<PathBuf>,
    files_discovered: Arc<AtomicUsize>,
    discovery_done: Arc<AtomicBool>,
    discovery_progress: SharedIndexingProgress,
    discovery_progress_tx: ProgressBroadcaster,
    already_indexed_files: Arc<std::collections::HashSet<PathBuf>>,
    shutdown: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        // Stale files are checked with the same rules discovery applies
        // (excludes, extensions, size cap, ignore files): a file that changed
        // since the save and is now ignored must not be indexed again. (This
        // used to apply only the size cap and excludes, so a file that a new
        // `.gitignore` rule covered came back after a restart if it had
        // changed too.)
        let probe = crate::search::EligibilityProbe::new(&discovery_config);
        // First, send stale files that need re-indexing. Remember what was sent
        // so the full scan below does not queue the same files a second time
        // (they are not in `already_indexed_files`, which only holds files that
        // were *valid* at load).
        let mut sent_stale: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        for stale_path in stale_files {
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            if !stale_path.exists() {
                continue;
            }
            if !probe.is_eligible_path(&stale_path, None) {
                tracing::debug!(
                    path = %stale_path.display(),
                    "Skipping stale file that is no longer eligible"
                );
                continue;
            }
            if let Ok(canonical) = stale_path.canonicalize() {
                sent_stale.insert(canonical);
            }
            sent_stale.insert(stale_path.clone());
            if tx.send(stale_path).is_err() {
                return; // Receiver dropped
            }
            files_discovered.fetch_add(1, Ordering::Relaxed);
        }

        // Then discover files from paths that need indexing: every folder,
        // or after a load only the folders that changed since the last
        // complete walk. Either way the walk records folder stamps for the
        // next restart.
        let mut walk = match restart_plan {
            Some(plan) => {
                info!(
                    folders_checked = plan.checked,
                    folders_changed = plan.changed.len(),
                    subtrees = plan.subtrees.len(),
                    "Reading only the folders that changed since the last walk"
                );
                FileDiscoveryIterator::for_restart(&discovery_config, plan)
            }
            None => FileDiscoveryIterator::new(&discovery_config).recording_stamps(),
        }
        .reporting_to(unreadable_folders);
        for path in &mut walk {
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            // Skip files already validly indexed from a checkpoint, and stale
            // files already queued above. We try both the original path and its
            // canonicalized form to match however the file_store stored the path.
            if should_skip_discovered(&path, &already_indexed_files, &sent_stale) {
                continue;
            }

            if tx.send(path).is_err() {
                break; // Receiver dropped
            }

            let count = files_discovered.fetch_add(1, Ordering::Relaxed) + 1;

            // Update progress periodically (every 1000 files)
            if count.is_multiple_of(1000) {
                if let Ok(mut p) = discovery_progress.write() {
                    p.files_discovered = count;
                    p.message = format!("Discovering... {} files found", count);
                    let _ = discovery_progress_tx.send(p.clone());
                }
            }
        }

        if !shutdown.load(Ordering::Acquire) {
            if let Ok(mut out) = stamps_out.lock() {
                *out = walk.take_stamps();
            }
        }

        // Signal discovery complete
        discovery_done.store(true, Ordering::Release);
        let final_count = files_discovered.load(Ordering::Relaxed);
        info!(file_count = final_count, "File discovery completed");
    })
}

/// Whether a discovered `path` was already indexed (valid at checkpoint load)
/// or already queued as a stale file, so the full scan must not re-send it.
fn should_skip_discovered(
    path: &Path,
    already_indexed: &std::collections::HashSet<PathBuf>,
    sent_stale: &std::collections::HashSet<PathBuf>,
) -> bool {
    if already_indexed.is_empty() && sent_stale.is_empty() {
        return false;
    }
    if already_indexed.contains(path) || sent_stale.contains(path) {
        return true;
    }
    match path.canonicalize() {
        Ok(canonical) => already_indexed.contains(&canonical) || sent_stale.contains(&canonical),
        Err(_) => false,
    }
}

/// Process files in batches from the discovery channel.
#[allow(clippy::too_many_arguments)]
fn process_batches(
    rx: mpsc::Receiver<PathBuf>,
    files_discovered: &Arc<AtomicUsize>,
    discovery_done: &Arc<AtomicBool>,
    index_engine: &Arc<RwLock<SearchEngine>>,
    index_progress: &SharedIndexingProgress,
    index_progress_tx: &ProgressBroadcaster,
    indexer_config: &IndexerConfig,
    loaded_from_persistence: bool,
    shutdown: &Arc<AtomicBool>,
) -> (usize, usize) {
    let batch_size = indexer_config.batch_size.max(1);
    let branches = indexer_config.branch_layout();
    let mut batch: Vec<PathBuf> = Vec::with_capacity(batch_size);
    let mut total_indexed = 0usize;
    let mut batch_num = 0usize;
    // Track the total at the last checkpoint to compute a delta, avoiding the
    // LCM(batch_size, interval) trap that `is_multiple_of` creates when
    // total_indexed grows in fixed batch_size steps.
    let mut last_checkpoint_indexed = 0usize;

    loop {
        if shutdown.load(Ordering::Acquire) {
            // Stop pulling work; whatever is already in `batch` is indexed by
            // the flush below so the checkpoint is as complete as possible.
            break;
        }
        match rx.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(path) => {
                batch.push(path);

                if batch.len() >= batch_size {
                    let indexed = process_batch(
                        &mut batch,
                        &mut batch_num,
                        files_discovered,
                        index_engine,
                        index_progress,
                        index_progress_tx,
                        &indexer_config.exclude_files,
                        indexer_config.transcode_non_utf8,
                        indexer_config.enable_symbols,
                        branches.as_ref(),
                        indexer_config.max_file_size,
                    );
                    total_indexed += indexed;

                    // Checkpoint save during initial build every N files.
                    // Compare against a running delta so the checkpoint fires at the
                    // first batch boundary *after* `checkpoint_interval_files` new
                    // files have accumulated, regardless of common factors between
                    // batch_size and the configured interval.
                    // Checkpoints follow `save_after_build`: writing them while
                    // skipping the final save would leave an on-disk index that
                    // permanently lacks the tail of the build.
                    if indexer_config.save_after_build
                        && indexer_config.checkpoint_interval_files > 0
                        && total_indexed - last_checkpoint_indexed
                            >= indexer_config.checkpoint_interval_files
                    {
                        info!(
                            files_indexed = total_indexed,
                            interval = indexer_config.checkpoint_interval_files,
                            "Checkpoint: saving index mid-build"
                        );
                        save_index_if_needed(
                            indexer_config,
                            index_engine,
                            loaded_from_persistence,
                            total_indexed,
                            0,
                            SaveKind::Checkpoint,
                        );
                        last_checkpoint_indexed = total_indexed;
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if discovery_done.load(Ordering::Acquire) {
                    // Drain any straggler files the discovery thread enqueued just
                    // before setting discovery_done. The previous code called
                    // try_recv() purely as an emptiness probe and DISCARDED an
                    // Ok(path), silently dropping the last file(s). Push them into
                    // the batch instead; the final flush below indexes them.
                    let mut drained_any = false;
                    while let Ok(path) = rx.try_recv() {
                        batch.push(path);
                        drained_any = true;
                    }
                    if !drained_any {
                        break;
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break;
            }
        }
    }

    // Process remaining files
    if !batch.is_empty() {
        let indexed = process_batch(
            &mut batch,
            &mut batch_num,
            files_discovered,
            index_engine,
            index_progress,
            index_progress_tx,
            &indexer_config.exclude_files,
            indexer_config.transcode_non_utf8,
            indexer_config.enable_symbols,
            branches.as_ref(),
            indexer_config.max_file_size,
        );
        total_indexed += indexed;

        info!(
            batch = batch_num,
            files_indexed = total_indexed,
            "Final batch indexed"
        );
    }

    total_indexed += retry_unreadable(
        &mut batch_num,
        files_discovered,
        index_engine,
        index_progress,
        index_progress_tx,
        indexer_config,
        shutdown,
    );

    (total_indexed, batch_num)
}

/// Read the files the build could not read once more, after the first
/// retry wait. Any still unreadable are left to the watcher's retries, or,
/// with watching off, given up on and reported (see `ReadFailures`): the
/// build used to leave them out without a word.
#[allow(clippy::too_many_arguments)]
fn retry_unreadable(
    batch_num: &mut usize,
    files_discovered: &Arc<AtomicUsize>,
    index_engine: &Arc<RwLock<SearchEngine>>,
    index_progress: &SharedIndexingProgress,
    index_progress_tx: &ProgressBroadcaster,
    indexer_config: &IndexerConfig,
    shutdown: &Arc<AtomicBool>,
) -> usize {
    let branches = indexer_config.branch_layout();
    let read_failures = Arc::clone(
        &index_engine
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .watch_backlog
            .read_failures,
    );
    let mut indexed = 0;
    if let Some(due) = read_failures.next_due() {
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        let mut batch = read_failures.take_due(Instant::now());
        if !batch.is_empty() && !shutdown.load(Ordering::Acquire) {
            info!(
                files = batch.len(),
                "Reading files that could not be read the first time"
            );
            indexed = process_batch(
                &mut batch,
                batch_num,
                files_discovered,
                index_engine,
                index_progress,
                index_progress_tx,
                &indexer_config.exclude_files,
                indexer_config.transcode_non_utf8,
                indexer_config.enable_symbols,
                branches.as_ref(),
                indexer_config.max_file_size,
            );
        }
    }
    if !indexer_config.watch {
        let gave_up = read_failures.give_up_all();
        if !gave_up.is_empty() {
            tracing::warn!(
                files = gave_up.len(),
                first = ?&gave_up[..gave_up.len().min(20)],
                "Some files could not be read and are left out of the index"
            );
            let mut engine = engine_lock::write(index_engine);
            for path in &gave_up {
                engine.remove_file(path);
            }
        }
    }
    indexed
}

/// Process a single batch of files.
#[allow(clippy::too_many_arguments)]
fn process_batch(
    batch: &mut Vec<PathBuf>,
    batch_num: &mut usize,
    files_discovered: &Arc<AtomicUsize>,
    index_engine: &Arc<RwLock<SearchEngine>>,
    index_progress: &SharedIndexingProgress,
    index_progress_tx: &ProgressBroadcaster,
    exclude_files: &[String],
    transcode_non_utf8: bool,
    enable_symbols: bool,
    branches: Option<&crate::search::engine::BranchLayout>,
    max_file_size: u64,
) -> usize {
    *batch_num += 1;
    let batch_start = Instant::now();
    let batch_len = batch.len();

    // Update progress
    let discovered = files_discovered.load(Ordering::Relaxed);
    broadcast_progress(index_progress, index_progress_tx, |p| {
        p.current_batch = *batch_num;
        p.files_discovered = discovered;
        p.message = format!("Indexing batch {} ({} files)...", batch_num, batch_len);
    });

    // Phase 1 (parallel, pure Rust — no tree-sitter C FFI):
    // Extract file content and trigrams across rayon threads safely.
    // Files listed in `exclude_files` are silently skipped here.
    //
    // Pre-normalize the exclude patterns once to avoid repeated string
    // allocations inside the per-file parallel filter closure.
    let normalized_exclude_files: Vec<String> =
        exclude_files.iter().map(|e| e.replace('\\', "/")).collect();
    let read_failures = std::sync::Arc::clone(
        &index_engine
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .watch_backlog
            .read_failures,
    );
    let partial_with_flags: Vec<(PartialIndexedFile, bool)> = batch
        .par_iter()
        .filter(|path| {
            if normalized_exclude_files.is_empty() {
                return true;
            }
            let path_str = path.to_string_lossy().replace('\\', "/");
            let excluded = normalized_exclude_files.contains(&path_str);
            if excluded {
                tracing::warn!(path = %path.display(), "Skipping excluded file");
            }
            !excluded
        })
        .filter_map(|path| {
            tracing::debug!(path = %path.display(), "Phase1: reading and extracting trigrams");
            // Catch panics from Phase 1 (file IO, transcoding, trigram extraction)
            // so one pathological file cannot unwind the rayon worker and kill the
            // entire background-indexing thread.
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                PartialIndexedFile::process_checked(path, transcode_non_utf8, max_file_size)
            })) {
                Ok(Ok(opt)) => {
                    if !read_failures.is_empty() {
                        read_failures.cleared(path);
                    }
                    opt
                }
                Ok(Err(e)) => {
                    // Tried again at the end of the build, then by the
                    // watcher; counted until then (see `ReadFailures`).
                    tracing::debug!(path = %path.display(), error = %e, "Could not read file; will retry");
                    read_failures.failed(path, Instant::now());
                    None
                }
                Err(_) => {
                    // Tried again and reported like a file that could not
                    // be read; it used to be left out without a word.
                    tracing::error!(
                        path = %path.display(),
                        "Phase1 panicked during read/trigram extraction; will retry"
                    );
                    read_failures.failed(path, Instant::now());
                    None
                }
            }
        })
        .collect();

    let batch_transcoded: usize = partial_with_flags.iter().filter(|(_, t)| *t).count();
    let partial: Vec<PartialIndexedFile> = partial_with_flags.into_iter().map(|(p, _)| p).collect();

    // Phase 2 (parallel — tree-sitter `Parser` is `Send + Sync` in tree-sitter v0.26+,
    // so independent parser instances can run safely on concurrent rayon threads):
    let pre_indexed: Vec<PreIndexedFile> = partial
        .into_par_iter()
        .filter_map(|p| {
            // Clone path before moving `p` into the closure so the error
            // handler can still log which file triggered the panic.
            let path_for_log = p.path.clone();
            tracing::debug!(path = %path_for_log.display(), "Phase2: extracting symbols");

            // Catch panics from tree-sitter C FFI on malformed files.
            // from_partial already wraps individual tree-sitter calls, but this
            // outer catch_unwind provides defense-in-depth against unexpected
            // panics anywhere in the processing pipeline.
            let symbols = enable_symbols && !branches.is_some_and(|b| b.text_only(&p.path));
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                PreIndexedFile::from_partial(p, symbols)
            })) {
                Ok(result) => Some(result),
                Err(_) => {
                    tracing::error!(
                        path = %path_for_log.display(),
                        "Phase2 panicked during symbol extraction; will retry"
                    );
                    read_failures.failed(&path_for_log, Instant::now());
                    None
                }
            }
        })
        .collect();

    let batch_indexed_count = pre_indexed.len();

    // Merge into engine and incrementally resolve imports.
    // Taken when no search holds the lock, so a long search does not stop
    // the others (see `engine_lock`). A poisoned lock (a panic in some other
    // thread) is recovered rather than dropping this and every later batch:
    // index_batch only merges already-computed data.
    {
        let mut engine = engine_lock::write(index_engine);
        engine.index_batch(pre_indexed);
        engine.resolve_imports_incremental();
        // Capacity is released once, in finalize(): shrinking the trigram
        // map every N batches forced a rehash that the next batch undid.
    }

    // Update progress
    broadcast_progress(index_progress, index_progress_tx, |p| {
        p.files_indexed += batch_indexed_count;
        p.files_transcoded += batch_transcoded;
    });

    if (*batch_num).is_multiple_of(10) {
        info!(
            batch = *batch_num,
            files_discovered = discovered,
            batch_ms = batch_start.elapsed().as_millis(),
            "Batch indexed"
        );
    }

    batch.clear();
    batch_indexed_count
}

/// Finalize import resolution after all batches are processed.
///
/// Resolving every importer again takes seconds on a large tree (6 s at
/// 300,000 files), so it runs in steps that each hold the write lock for
/// about [`SETTLE_HOLD`], with searches answered in between; one hold for
/// all of it turned every search away at the end of each build.
fn finalize_imports(
    index_engine: &Arc<RwLock<SearchEngine>>,
    index_progress: &SharedIndexingProgress,
    index_progress_tx: &ProgressBroadcaster,
) {
    let mut settling = {
        let mut engine = engine_lock::write(index_engine);
        let pending_count = engine.pending_imports_count();
        if pending_count > 0 {
            broadcast_progress(index_progress, index_progress_tx, |p| {
                p.status = IndexingStatus::ResolvingImports;
                p.current_path = None;
                p.message = format!(
                    "Resolving {} remaining import dependencies...",
                    pending_count
                );
            });

            info!(
                pending_imports = pending_count,
                "Resolving remaining import dependencies..."
            );
        }
        // Always: besides the remaining imports, this resolves every importer
        // once against the complete file set and settles the graph for watch
        // updates.
        engine.begin_settling_imports()
    };
    let mut steps = 0usize;
    loop {
        let mut engine = engine_lock::write(index_engine);
        let held = Instant::now();
        let done = loop {
            if engine.settle_imports_step(&mut settling, SETTLE_CHUNK) {
                break true;
            }
            if held.elapsed() >= SETTLE_HOLD {
                break false;
            }
        };
        drop(engine);
        steps += 1;
        if done {
            break;
        }
        std::thread::sleep(SETTLE_GAP);
    }
    debug!(steps, "Import resolution settled");

    info!("Finalizing index...");
    let mut engine = engine_lock::write(index_engine);
    engine.finalize();

    let stats = engine.get_stats();
    drop(engine);
    SearchEngine::rebuild_symbol_names_if_due(index_engine);
    crate::heap_size::return_freed_memory();
    info!(
        dependency_edges = stats.dependency_edges,
        "Import resolution completed"
    );
}

/// Importers resolved at a time while settling the graph at the end of a
/// build; a step resolves chunks until it has held the lock [`SETTLE_HOLD`].
const SETTLE_CHUNK: usize = 1024;

/// About the longest one settling step holds the write lock.
const SETTLE_HOLD: Duration = Duration::from_millis(250);

/// The pause between settling steps, so waiting searches are answered.
const SETTLE_GAP: Duration = Duration::from_millis(20);

/// Log completion statistics.
fn log_completion_stats(
    total_indexed: usize,
    final_discovered: usize,
    elapsed: std::time::Duration,
    index_engine: &Arc<RwLock<SearchEngine>>,
) {
    let files_per_sec = if elapsed.as_secs_f64() > 0.0 {
        total_indexed as f64 / elapsed.as_secs_f64()
    } else {
        0.0
    };

    let indexed_size = index_engine
        .read()
        .map(|e| e.get_stats().total_content_bytes)
        .unwrap_or(0);

    // Get current process memory usage
    let process_memory = {
        use sysinfo::{Pid, ProcessesToUpdate, System};
        let pid = Pid::from_u32(std::process::id());
        match System::new() {
            Ok(mut sys) => {
                sys.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
                sys.process(pid).map(|p| p.memory()).unwrap_or(0)
            }
            Err(_) => 0,
        }
    };

    info!(
        elapsed_secs = format!("{:.1}", elapsed.as_secs_f64()),
        files_indexed = %format_number(total_indexed),
        files_discovered = %format_number(final_discovered),
        files_per_sec = format!("{:.0}", files_per_sec),
        indexed_size = %format_bytes(indexed_size),
        process_memory = %format_bytes(process_memory),
        "Background indexing completed"
    );
}

/// Called by the file-watcher loop after each applied batch with the number
/// of file updates (indexed + removed) since the last save. Saves once that
/// reaches `save_after_updates` and returns whether it saved, so the caller
/// can reset its counter. A save that failed (disk full) returns false, so
/// the updates still count and the next batch, or the shutdown, tries
/// again; they used to be forgotten, and the shutdown skipped its save.
pub fn save_on_watcher_update(
    indexer_config: &IndexerConfig,
    engine: &Arc<RwLock<SearchEngine>>,
    updates_since_save: usize,
) -> bool {
    indexer_config.save_after_updates > 0
        && updates_since_save >= indexer_config.save_after_updates
        && save_index_if_needed(
            indexer_config,
            engine,
            true,
            updates_since_save,
            0,
            SaveKind::Checkpoint,
        )
}

/// Save the index on shutdown if any watcher updates were applied since the
/// last save. Called by the watcher thread after it observes the shutdown
/// flag so edits made while the server ran are not lost.
pub fn save_after_watcher_shutdown(
    indexer_config: &IndexerConfig,
    engine: &Arc<RwLock<SearchEngine>>,
    updates_since_save: usize,
) {
    if updates_since_save == 0 {
        return;
    }
    info!(
        updates = updates_since_save,
        "Shutdown: saving index with pending watcher updates"
    );
    save_index_if_needed(
        indexer_config,
        engine,
        true,
        updates_since_save,
        0,
        SaveKind::Full,
    );
}

/// Which save: while the server runs, a checkpoint keeps every file's id
/// (`SearchEngine::checkpoint_index`); at shutdown a full save drops the
/// removed files' slots (`SearchEngine::save_index`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum SaveKind {
    Checkpoint,
    Full,
}

/// Save the index to disk if configured and appropriate. False when a
/// save was due and failed.
fn save_index_if_needed(
    indexer_config: &IndexerConfig,
    index_engine: &Arc<RwLock<SearchEngine>>,
    loaded_from_persistence: bool,
    total_indexed: usize,
    removed_files_count: usize,
    kind: SaveKind,
) -> bool {
    let Some(ref index_path_str) = indexer_config.index_path else {
        return true;
    };
    if indexer_config.index_read_only {
        info!(
            path = %index_path_str,
            "Not saving the index: another server holds its lock (see the error at startup)"
        );
        return true;
    }

    // Only save if the index actually changed since it was loaded.
    // `removed_files_count` covers the case where files were deleted from disk
    // but no new/stale files were re-indexed — the in-memory index is already
    // correct (deleted-file entries are absent) but the on-disk copy still has
    // them, so we must resave to avoid re-processing the same deletions on every
    // subsequent startup.
    let should_save = if loaded_from_persistence {
        total_indexed > 0 || removed_files_count > 0
    } else {
        true
    };

    if !should_save {
        info!("Index unchanged, skipping save");
        return true;
    }

    let index_path = Path::new(index_path_str);
    info!(path = %index_path.display(), "Saving index to disk...");
    let need = std::fs::metadata(index_path)
        .map(|m| m.len() * 2)
        .unwrap_or(0);
    for problem in crate::storage::check_index_storage(index_path, need) {
        tracing::warn!("Storage: {problem}");
    }

    let saved = match index_engine.read() {
        Ok(engine) => {
            let result = match kind {
                SaveKind::Checkpoint => engine.checkpoint_index(index_path, indexer_config),
                SaveKind::Full => engine.save_index(index_path, indexer_config),
            };
            if let Err(e) = result {
                let hint = crate::storage::explain_no_space(&e, index_path).unwrap_or_default();
                tracing::error!(
                    error = %format!("{e:#}"),
                    path = %index_path.display(),
                    "Failed to save index. {hint}"
                );
                false
            } else {
                info!(
                    path = %index_path.display(),
                    files = engine.get_stats().num_files,
                    "Index saved successfully"
                );
                true
            }
        }
        Err(e) => {
            tracing::error!(error = %e, "Failed to acquire read lock to save index");
            false
        }
    };
    if saved {
        // The save left the posting lists readable in place from the file
        // just written; free the heap copies now rather than at the next
        // change.
        engine_lock::write(index_engine).trigram_index.settle();
    }
    saved
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn test_engine() -> Arc<RwLock<SearchEngine>> {
        Arc::new(RwLock::new(SearchEngine::new()))
    }

    /// Roadmap 2.9: the batch loop drains the channel in `batch_size` groups,
    /// flushes the straggler tail, counts only files that actually indexed,
    /// and honours the checkpoint cadence (a checkpoint after every N files
    /// is a save; here index_path is unset so it is a no-op we can count via
    /// batch numbering).
    #[test]
    fn test_process_batches_drains_and_flushes_tail() {
        let temp = tempfile::TempDir::new().unwrap();
        let mut paths = Vec::new();
        for i in 0..7 {
            let p = temp.path().join(format!("f{i}.rs"));
            std::fs::write(&p, format!("fn batch_fn_{i}() {{}}\n")).unwrap();
            paths.push(p);
        }
        // A binary-looking file is skipped by process() and must not count.
        let bin = temp.path().join("blob.rs");
        std::fs::write(&bin, [0u8, 159, 146, 150, 0, 0, 1, 2]).unwrap();
        paths.push(bin);

        let (tx, rx) = mpsc::sync_channel::<PathBuf>(64);
        for p in &paths {
            tx.send(p.clone()).unwrap();
        }
        drop(tx);

        let engine = test_engine();
        let progress: SharedIndexingProgress = Arc::new(RwLock::new(IndexingProgress::default()));
        let progress_tx = crate::search::create_progress_broadcaster();
        let config = IndexerConfig {
            batch_size: 3,
            ..Default::default()
        };
        let (indexed, batches) = process_batches(
            rx,
            &Arc::new(AtomicUsize::new(paths.len())),
            &Arc::new(AtomicBool::new(true)),
            &engine,
            &progress,
            &progress_tx,
            &config,
            false,
            &Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(indexed, 7, "binary file must not be counted");
        assert_eq!(batches, 3, "3 + 3 + tail of 2");
        let eng = engine.read().unwrap();
        assert_eq!(eng.get_stats().num_files, 7);
        assert_eq!(eng.search("batch_fn_6", 5).len(), 1);
    }

    /// Roadmap 2.9: a shutdown flag observed mid-run stops pulling work but
    /// still flushes what was already batched.
    #[test]
    fn test_process_batches_stops_on_shutdown() {
        let temp = tempfile::TempDir::new().unwrap();
        let (tx, rx) = mpsc::sync_channel::<PathBuf>(64);
        for i in 0..4 {
            let p = temp.path().join(format!("s{i}.rs"));
            std::fs::write(&p, format!("fn shut_{i}() {{}}\n")).unwrap();
            tx.send(p).unwrap();
        }
        // Keep `tx` alive: the loop must exit because of the flag, not because
        // the channel disconnected.
        let engine = test_engine();
        let progress: SharedIndexingProgress = Arc::new(RwLock::new(IndexingProgress::default()));
        let progress_tx = crate::search::create_progress_broadcaster();
        let config = IndexerConfig {
            batch_size: 100,
            ..Default::default()
        };
        let shutdown = Arc::new(AtomicBool::new(true));
        let (indexed, _) = process_batches(
            rx,
            &Arc::new(AtomicUsize::new(4)),
            &Arc::new(AtomicBool::new(false)),
            &engine,
            &progress,
            &progress_tx,
            &config,
            false,
            &shutdown,
        );
        assert_eq!(indexed, 0, "flag was set before any recv; nothing pulled");
        drop(tx);
    }

    /// Roadmap 2.9: a poisoned engine lock is recovered by the batch merge
    /// rather than dropping the batch.
    #[test]
    fn test_process_batch_recovers_poisoned_lock() {
        let temp = tempfile::TempDir::new().unwrap();
        let p = temp.path().join("after_poison.rs");
        std::fs::write(&p, "fn survived_poison() {}\n").unwrap();

        let engine = test_engine();
        // Poison the lock: panic while holding the write guard.
        let e2 = engine.clone();
        let _ = std::thread::spawn(move || {
            let _guard = e2.write().unwrap();
            panic!("poison");
        })
        .join();
        assert!(engine.write().is_err(), "lock should be poisoned");

        let progress: SharedIndexingProgress = Arc::new(RwLock::new(IndexingProgress::default()));
        let progress_tx = crate::search::create_progress_broadcaster();
        let mut batch = vec![p];
        let mut batch_num = 0;
        let indexed = process_batch(
            &mut batch,
            &mut batch_num,
            &Arc::new(AtomicUsize::new(1)),
            &engine,
            &progress,
            &progress_tx,
            &[],
            true,
            true,
            None,
            0,
        );
        assert_eq!(indexed, 1);
        let eng = engine.read().unwrap_or_else(|e| e.into_inner());
        assert_eq!(eng.search("survived_poison", 5).len(), 1);
    }

    /// Roadmap 2.7: after a checkpoint load, stale files were sent explicitly
    /// and then sent again by the full scan (they are not "already indexed").
    #[test]
    fn test_should_skip_discovered_covers_stale_and_indexed() {
        let temp = tempfile::TempDir::new().unwrap();
        let stale = temp.path().join("stale.rs");
        let valid = temp.path().join("valid.rs");
        let fresh = temp.path().join("fresh.rs");
        for p in [&stale, &valid, &fresh] {
            std::fs::write(p, "x").unwrap();
        }
        let indexed: HashSet<PathBuf> = [valid.canonicalize().unwrap()].into_iter().collect();
        let sent: HashSet<PathBuf> = [stale.canonicalize().unwrap()].into_iter().collect();

        assert!(should_skip_discovered(&valid, &indexed, &sent));
        assert!(should_skip_discovered(&stale, &indexed, &sent));
        // Non-canonical spelling of the same file is still recognised.
        let dotted = temp.path().join(".").join("stale.rs");
        assert!(should_skip_discovered(&dotted, &indexed, &sent));
        assert!(!should_skip_discovered(&fresh, &indexed, &sent));
        // Fast path: nothing to skip when both sets are empty.
        assert!(!should_skip_discovered(
            &valid,
            &HashSet::new(),
            &HashSet::new()
        ));
    }
}
