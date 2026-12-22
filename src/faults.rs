//! Fault injection for tests: make a named point in the code fail on purpose.
//!
//! Some failures cannot be produced from outside the process on demand (a
//! read that fails once and then works, a panic half way through applying a
//! watcher burst), and tests running as root cannot make a file unreadable
//! with `chmod`. A fault point is a call such as
//! `faults::io("parse.read", path)?` at the place the failure would happen.
//!
//! Without the `failpoints` cargo feature every point compiles to nothing.
//! With it, a test arms a point with `set`; the point then fails for the
//! paths it names, as many times as asked. CI runs the fault tests with
//! `cargo test --features failpoints --test fault_injection`.
//!
//! Points:
//! - `parse.read`: reading a file to index it (initial build and watcher),
//!   after its size and mtime were read: `NotFound` here is a file that
//!   vanished in between, [`Action::Delay`] a slow disk.
//! - `parse.panic`: the same place, panicking (a bug in reading or
//!   transcoding one file).
//! - `parse.symbols`: inside symbol extraction (a tree-sitter panic).
//! - `watch.apply`: installing a parsed watcher burst (panics).
//! - `watch.lose`: the watch loop drops a change event, as a backend that
//!   loses events would (the background scrub must find and fix it).
//! - `watch.overflow`: the watcher drops an event and asks for a rescan,
//!   as when the OS queue overflows.
//! - `save.write`: writing the index's temp file (disk full is
//!   `StorageFull`).
//! - `save.rename`: each attempt to move the temp file over the index.
//! - `save.step`: every file operation of a save in turn (create, lock,
//!   each write, seek, sync, map, unlock, each rename attempt). Armed with
//!   [`Fault::skip`], a test can fail the first, then the second, and so on
//!   until the save gets through.
//!
//! The same feature lets a test shrink the sizes at which the code switches
//! from one way of working to another ([`Limit`]), so a tree of a few files
//! takes the paths that otherwise need thousands.

use std::path::Path;

/// What an armed point does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Return an I/O error of this kind.
    IoError(std::io::ErrorKind),
    /// Return the OS error with this code (`EMFILE` is 24 on Linux and
    /// macOS), for errors that have no [`std::io::ErrorKind`] of their own.
    OsError(i32),
    /// Wait this long, then go on as normal (a slow disk).
    Delay(std::time::Duration),
    /// Panic.
    Panic,
}

/// An armed fault point.
#[derive(Debug, Clone)]
pub struct Fault {
    /// What the point does when it fires.
    pub action: Action,
    /// Fire only for paths containing this text (any path when `None`).
    pub path_contains: Option<String>,
    /// Fire this many times, then stop (`None`: every time).
    pub times: Option<usize>,
    /// Let the point pass this many times before it first fires.
    pub skip: usize,
    /// Set once it has fired; start with `false`.
    pub fired: bool,
}

/// A size at which the code switches to another way of doing the same work.
/// The answer must not depend on it, so `tests/lifecycle_model.rs` runs
/// with random small values (`set_limit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    /// Files installed per chunk of a watcher burst.
    InstallChunk,
    /// Changed files before the symbol-name dictionary is rebuilt.
    SymbolStaleFloor,
    /// Documents read per parallel step of a scan.
    ScanChunk,
    /// Candidates the first partial sort settles.
    OrderStep,
    /// Removed files a save handles with per-container groups.
    SaveVoidGroups,
    /// Changed trigrams a save filters with a small bitset.
    SaveHeapBloom,
    /// Bytes of unchanged posting lists a save writes straight from the
    /// mapped file instead of staging them.
    SaveDirectRun,
    /// Bytes a save stages before it writes them out.
    SaveStage,
    /// Waiting imports from which Python ones share one set of hints.
    ImportHints,
}

impl Limit {
    /// Every limit, for a test to draw from.
    pub const ALL: [Limit; 9] = [
        Limit::InstallChunk,
        Limit::SymbolStaleFloor,
        Limit::ScanChunk,
        Limit::OrderStep,
        Limit::SaveVoidGroups,
        Limit::SaveHeapBloom,
        Limit::SaveDirectRun,
        Limit::SaveStage,
        Limit::ImportHints,
    ];
}

#[cfg(feature = "failpoints")]
mod registry {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    static POINTS: Mutex<Vec<(String, Fault)>> = Mutex::new(Vec::new());

    /// `usize::MAX`: not set, the code's own value applies.
    pub static LIMITS: [AtomicUsize; Limit::ALL.len()] =
        [const { AtomicUsize::new(usize::MAX) }; Limit::ALL.len()];

    pub fn set(name: &str, fault: Fault) {
        POINTS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((name.to_string(), fault));
    }

    pub fn clear(name: &str, path_contains: Option<&str>) {
        POINTS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|(n, f)| !(n == name && f.path_contains.as_deref() == path_contains));
    }

    pub fn fired(name: &str, path: &Path) -> bool {
        let points = POINTS.lock().unwrap_or_else(|p| p.into_inner());
        let path = path.to_string_lossy();
        points.iter().any(|(n, f)| {
            n == name && f.fired && f.path_contains.as_deref().is_none_or(|p| path.contains(p))
        })
    }

    pub fn fire(name: &str, path: &Path) -> Option<Action> {
        let mut points = POINTS.lock().unwrap_or_else(|p| p.into_inner());
        let path = path.to_string_lossy();
        let i = points.iter().position(|(n, f)| {
            n == name
                && f.times != Some(0)
                && f.path_contains.as_deref().is_none_or(|p| path.contains(p))
        })?;
        let fault = &mut points[i].1;
        if fault.skip > 0 {
            fault.skip -= 1;
            return None;
        }
        if let Some(t) = fault.times.as_mut() {
            *t -= 1;
        }
        fault.fired = true;
        Some(fault.action)
    }
}

/// Arm `name`. Several faults can be armed on one point (for different
/// paths); the first that matches fires.
#[cfg(feature = "failpoints")]
pub fn set(name: &str, fault: Fault) {
    registry::set(name, fault);
}

/// Disarm the faults on `name` armed with this `path_contains`.
#[cfg(feature = "failpoints")]
pub fn clear(name: &str, path_contains: Option<&str>) {
    registry::clear(name, path_contains);
}

/// Has a fault on `name` that is still armed for `path` fired?
#[cfg(feature = "failpoints")]
pub fn fired(name: &str, path: &Path) -> bool {
    registry::fired(name, path)
}

/// Use `value` for `limit` from now on (`None`: the code's own value).
#[cfg(feature = "failpoints")]
pub fn set_limit(limit: Limit, value: Option<usize>) {
    registry::LIMITS[limit as usize].store(
        value.unwrap_or(usize::MAX),
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// The value of `limit`: `default`, unless a test set another. Without the
/// `failpoints` feature this is `default`, known at compile time.
#[inline(always)]
pub fn limit(limit: Limit, default: usize) -> usize {
    #[cfg(feature = "failpoints")]
    {
        let set = registry::LIMITS[limit as usize].load(std::sync::atomic::Ordering::Relaxed);
        if set != usize::MAX {
            return set;
        }
    }
    let _ = limit;
    default
}

/// An I/O fault point: `Err` when `name` is armed for `path` with an
/// [`Action::IoError`] or [`Action::OsError`]; waits for an
/// [`Action::Delay`]; panics when armed with [`Action::Panic`].
#[inline]
pub fn io(name: &str, path: &Path) -> std::io::Result<()> {
    #[cfg(feature = "failpoints")]
    match registry::fire(name, path) {
        Some(Action::IoError(kind)) => {
            return Err(std::io::Error::new(kind, format!("injected fault {name}")))
        }
        Some(Action::OsError(code)) => return Err(std::io::Error::from_raw_os_error(code)),
        Some(Action::Delay(d)) => std::thread::sleep(d),
        Some(Action::Panic) => panic!("injected fault {name} at {}", path.display()),
        None => {}
    }
    let _ = (name, path);
    Ok(())
}

/// A decision fault point: true when `name` is armed for `path` (any
/// action), for faults that change what the code does rather than fail.
#[inline]
pub fn fires(name: &str, path: &Path) -> bool {
    #[cfg(feature = "failpoints")]
    if registry::fire(name, path).is_some() {
        return true;
    }
    let _ = (name, path);
    false
}

/// A panic fault point: panics when `name` is armed for `path`.
#[inline]
pub fn panic_point(name: &str, path: &Path) {
    #[cfg(feature = "failpoints")]
    if registry::fire(name, path).is_some() {
        panic!("injected fault {name} at {}", path.display());
    }
    let _ = (name, path);
}
