//! Dependency tracking module for Fast Code Search
//!
//! Tracks import relationships between files to enable dependency-based
//! ranking of search results. Files that are imported by many other files
//! receive a ranking boost.

pub mod graph;
pub mod scope;

use crate::utils::{file_name_fast, parent_fast, FastArcPath, FastPath, FastPathBuf};
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Whether two paths are in the same folder, compared as bytes (paths are
/// canonical, so equal folders are spelled alike).
#[inline]
fn same_parent(a: &Path, b: &Path) -> bool {
    parent_fast(a).map(Path::as_os_str) == parent_fast(b).map(Path::as_os_str)
}

/// Compact set of parent directories containing a given Python first segment.
/// Most names live under a single directory (`One`: zero heap allocation);
/// common names like `models`, `tests`, or `__init__` promote to an O(1) hash set.
enum RootSet<'a> {
    One(&'a Path),
    Small(Vec<&'a Path>),
    Large(FxHashSet<&'a std::ffi::OsStr>),
}

impl<'a> RootSet<'a> {
    #[inline]
    fn insert(&mut self, parent: &'a Path) {
        let key = parent.as_os_str();
        match self {
            RootSet::One(existing) => {
                if existing.as_os_str() != key {
                    let first = *existing;
                    *self = RootSet::Small(vec![first, parent]);
                }
            }
            RootSet::Small(vec) => {
                if vec.iter().any(|p| p.as_os_str() == key) {
                    return;
                }
                if vec.len() < 8 {
                    vec.push(parent);
                } else {
                    let mut set = FxHashSet::with_capacity_and_hasher(16, Default::default());
                    for p in vec.iter() {
                        set.insert(p.as_os_str());
                    }
                    set.insert(key);
                    *self = RootSet::Large(set);
                }
            }
            RootSet::Large(set) => {
                set.insert(key);
            }
        }
    }

    #[inline]
    fn contains(&self, root: &Path) -> bool {
        let key = root.as_os_str();
        match self {
            RootSet::One(p) => p.as_os_str() == key,
            RootSet::Small(vec) => vec.iter().any(|p| p.as_os_str() == key),
            RootSet::Large(set) => set.contains(key),
        }
    }
}

/// Read-only snapshot mapping each indexed Python first segment (directory name
/// in `files_below` or `.py` file stem in `filename_to_paths`) to the exact
/// parent directories that contain it. Enables O(1) rejection of stdlib/external
/// imports and skips probing unrelated ancestor roots during batch resolution.
pub struct PyResolveBatchHints<'a> {
    roots_for_first: FxHashMap<&'a str, RootSet<'a>>,
}

/// Owned per-directory Python candidate roots, cached across all files and
/// parked imports sharing the same directory within a worker thread.
struct PythonDirContext {
    ancestors: Vec<(PathBuf, bool)>,
    primary_roots: Vec<(PathBuf, bool)>,
    has_any_pkg: bool,
    dir_is_clean: bool,
    fallback_roots: Option<Vec<PathBuf>>,
}

impl PythonDirContext {
    fn fallback_roots(&mut self, index: &DependencyIndex, dir: &Path) -> &[PathBuf] {
        if self.fallback_roots.is_none() {
            let mut roots = Vec::new();
            let mut repo_root: Option<Option<PathBuf>> = None;
            let n = self.ancestors.len();
            for i in 0..n {
                let (ref b, is_pkg) = self.ancestors[i];
                let parent_is_pkg = i + 1 < n && self.ancestors[i + 1].1;
                if !is_pkg || parent_is_pkg {
                    continue;
                }
                let rr = repo_root.get_or_insert_with(|| index.js_repo_root(dir));
                let nothing_above = self.ancestors[i + 1..]
                    .iter()
                    .all(|(a, _)| !index.files_per_dir.contains_key(FastPath::new(a)));
                if rr.as_deref() == Some(b.as_path()) || nothing_above {
                    roots.push(b.clone());
                }
            }
            self.fallback_roots = Some(roots);
        }
        self.fallback_roots.as_deref().unwrap_or(&[])
    }
}

/// Per-worker cache of `(root_dir_osstr, import_rest) -> Option<(matched_segs, doc_id)>`
/// and per-directory Python ancestor/package contexts, valid for the duration of
/// one immutable batch resolution pass.
#[derive(Default)]
pub struct PyResolveWorkerCache {
    candidates: FxHashMap<std::ffi::OsString, FxHashMap<String, Option<(usize, u32)>>>,
    dir_contexts: FxHashMap<std::ffi::OsString, PythonDirContext>,
    rust_lib_names: FxHashMap<std::ffi::OsString, Option<String>>,
    rust_crate_srcs: FxHashMap<std::ffi::OsString, PathBuf>,
    buf: PathBuf,
}

/// Tracks import/dependency relationships between files in the index.
///
/// Maintains bidirectional mappings:
/// - `imports`: file_id -> set of file_ids it imports
/// - `imported_by`: file_id -> set of file_ids that import it
#[derive(Debug, Default)]
pub struct DependencyIndex {
    /// Map from file_id to the set of file_ids it imports
    imports: FxHashMap<u32, FxHashSet<u32>>,
    /// Reverse index: file_id -> files that import it
    imported_by: FxHashMap<u32, FxHashSet<u32>>,
    /// Cached import counts for fast scoring lookups
    import_counts: FxHashMap<u32, u32>,
    /// Map from normalized path to file_id for import resolution
    /// The three path tables share one allocation per file, normally the
    /// file store's own.
    path_to_id: FxHashMap<FastArcPath, u32>,
    /// Inverted index: filename -> list of full paths (for fast non-relative import lookup)
    filename_to_paths: FxHashMap<String, Vec<Arc<Path>>>,
    /// Reverse of `path_to_id`, so removal and re-registration are O(1)
    /// instead of a full scan (and so `filename_to_paths` can be pruned).
    id_to_path: FxHashMap<u32, Arc<Path>>,
    /// Directory -> how many indexed files sit directly in it. A directory
    /// missing here holds no indexed file of its own (it is outside the
    /// index, or only holds folders).
    files_per_dir: FxHashMap<FastPathBuf, u32>,
    /// Directory -> how many indexed files sit anywhere below it. Python's
    /// import search asks "is there anything under `root/a`?" for every
    /// ancestor of every importing file; one lookup here answers it, where
    /// probing each candidate path cost 40% of a build.
    files_below: FxHashMap<FastPathBuf, u32>,
    /// Rust crate directory (the one holding `Cargo.toml`) -> the name the
    /// crate's own binaries and tests `use` it by, or `None` when the
    /// manifest names no package. Read once per crate.
    rust_crate_names: std::sync::RwLock<FxHashMap<PathBuf, Option<String>>>,
    /// Directory of a Rust source file -> `src/` (or crate root) of its
    /// nearest enclosing crate. Cached to avoid repeated filesystem `is_file`/`is_dir`
    /// probes on every `use crate::` import.
    rust_crate_srcs: std::sync::RwLock<FxHashMap<PathBuf, PathBuf>>,
    /// tsconfig.json / jsconfig.json `baseUrl` and `paths`, read on demand.
    js_configs: std::sync::RwLock<JsConfigCache>,
    /// Workspace packages: `name` of each indexed package.json -> the
    /// package. Built on first use; `None` until then.
    js_packages: std::sync::RwLock<Option<std::sync::Arc<FxHashMap<String, JsPackage>>>>,
}

/// A package.json in the index, for imports of a workspace package by name.
#[derive(Debug)]
struct JsPackage {
    dir: PathBuf,
    /// Entry points it declares (`types`, `source`, `module`, `main`, and
    /// `exports["."]`), relative to `dir`, in the order they are tried.
    entries: Vec<String>,
}

/// Module resolution settings from the nearest tsconfig.json or
/// jsconfig.json, with its `extends` chain applied.
#[derive(Debug, Default)]
struct JsConfig {
    /// `compilerOptions.baseUrl`, absolute.
    base_url: Option<PathBuf>,
    /// `compilerOptions.paths`: pattern (at most one `*`) -> targets.
    paths: Vec<(String, Vec<String>)>,
    /// Directory `paths` targets are relative to: `baseUrl` when set,
    /// otherwise the directory of the config that declared `paths`.
    paths_base: PathBuf,
}

#[derive(Debug, Default)]
struct JsConfigCache {
    /// Directory of an importing file -> its nearest config file.
    nearest: FxHashMap<PathBuf, Option<PathBuf>>,
    /// Config file -> its parsed settings (`None` if unreadable).
    parsed: FxHashMap<PathBuf, Option<std::sync::Arc<JsConfig>>>,
    /// Directory of an importing file -> its repository root (the nearest
    /// ancestor holding `.git`).
    repo_root: FxHashMap<PathBuf, Option<PathBuf>>,
}

/// Precomputed candidate roots for resolving all absolute imports of one
/// Python file, avoiding repeated ancestor/package walks and `js_configs`
/// lock acquisitions across every import in the file.
struct PythonFileContext<'a> {
    ancestors: Vec<(&'a Path, bool)>,
    primary_roots: Vec<(PathBuf, bool)>,
    has_any_pkg: bool,
    fallback_roots: Option<Vec<&'a Path>>,
}

impl<'a> PythonFileContext<'a> {
    fn fallback_roots(&mut self, index: &DependencyIndex, dir: &Path) -> &[&'a Path] {
        if self.fallback_roots.is_none() {
            let mut roots = Vec::new();
            let mut repo_root: Option<Option<PathBuf>> = None;
            let n = self.ancestors.len();
            for i in 0..n {
                let (b, is_pkg) = self.ancestors[i];
                let parent_is_pkg = i + 1 < n && self.ancestors[i + 1].1;
                if !is_pkg || parent_is_pkg {
                    continue;
                }
                let rr = repo_root.get_or_insert_with(|| index.js_repo_root(dir));
                let nothing_above = self.ancestors[i + 1..]
                    .iter()
                    .all(|&(a, _)| !index.files_per_dir.contains_key(FastPath::new(a)));
                if rr.as_deref() == Some(b) || nothing_above {
                    roots.push(b);
                }
            }
            self.fallback_roots = Some(roots);
        }
        self.fallback_roots.as_deref().unwrap_or(&[])
    }
}

/// Per-file cached JS/TS resolution context, hoisting `js_config(dir)`,
/// `js_repo_root(dir)`, and the `package.json` presence check once per file
/// instead of repeating lock acquisitions and map lookups per import.
struct JsFileContext<'a> {
    dir: &'a Path,
    has_package_json: bool,
    config: Option<Option<std::sync::Arc<JsConfig>>>,
    repo_root: Option<Option<PathBuf>>,
}

impl<'a> JsFileContext<'a> {
    fn new(index: &DependencyIndex, dir: &'a Path) -> Self {
        Self {
            dir,
            has_package_json: index.filename_to_paths.contains_key("package.json"),
            config: None,
            repo_root: None,
        }
    }

    fn config(&mut self, index: &DependencyIndex) -> Option<&std::sync::Arc<JsConfig>> {
        self.config
            .get_or_insert_with(|| index.js_config(self.dir))
            .as_ref()
    }

    fn repo_root(&mut self, index: &DependencyIndex) -> Option<&Path> {
        self.repo_root
            .get_or_insert_with(|| index.js_repo_root(self.dir))
            .as_deref()
    }
}

/// Per-file cached Rust resolution context, hoisting `rust_module_dir`,
/// `rust_crate_src`, and `rust_library_name` once per file instead of
/// repeating ancestor walks, `RwLock` reads, and `PathBuf`/`String` clones
/// on every `use` statement.
struct RustFileContext<'a> {
    from_file: &'a Path,
    module_dir: Option<Option<PathBuf>>,
    module_dir_has_files: Option<bool>,
    crate_src: Option<PathBuf>,
    library_name: Option<Option<String>>,
}

impl<'a> RustFileContext<'a> {
    fn new(from_file: &'a Path) -> Self {
        Self {
            from_file,
            module_dir: None,
            module_dir_has_files: None,
            crate_src: None,
            library_name: None,
        }
    }

    fn module_dir(&mut self) -> Option<&Path> {
        self.module_dir
            .get_or_insert_with(|| DependencyIndex::rust_module_dir(self.from_file))
            .as_deref()
    }

    /// True if any indexed file sits under this file's `module_dir` (cached
    /// once per file so sibling probes on leaf `.rs` files reject in O(1)).
    fn module_dir_has_files(&mut self, index: &DependencyIndex) -> bool {
        if let Some(has) = self.module_dir_has_files {
            return has;
        }
        let has = self
            .module_dir()
            .is_some_and(|d| index.files_below.contains_key(FastPath::new(d)));
        self.module_dir_has_files = Some(has);
        has
    }

    fn crate_src(
        &mut self,
        index: &DependencyIndex,
        worker: Option<&mut PyResolveWorkerCache>,
    ) -> &Path {
        if self.crate_src.is_none() {
            let resolved = match worker {
                Some(cache) => {
                    if let Some(parent) = parent_fast(self.from_file) {
                        if let Some(cached) = cache.rust_crate_srcs.get(parent.as_os_str()) {
                            cached.clone()
                        } else {
                            let val = index.rust_crate_src(self.from_file);
                            cache
                                .rust_crate_srcs
                                .insert(parent.as_os_str().to_os_string(), val.clone());
                            val
                        }
                    } else {
                        PathBuf::new()
                    }
                }
                None => index.rust_crate_src(self.from_file),
            };
            self.crate_src = Some(resolved);
        }
        self.crate_src.as_deref().unwrap_or(Path::new(""))
    }

    fn library_name(
        &mut self,
        index: &DependencyIndex,
        buf: &mut PathBuf,
        worker: Option<&mut PyResolveWorkerCache>,
    ) -> Option<&str> {
        if self.library_name.is_none() {
            let resolved = match worker {
                Some(cache) => {
                    if let Some(parent) = parent_fast(self.from_file) {
                        if let Some(cached) = cache.rust_lib_names.get(parent.as_os_str()) {
                            cached.clone()
                        } else {
                            let val = index.rust_library_name(self.from_file, buf);
                            cache
                                .rust_lib_names
                                .insert(parent.as_os_str().to_os_string(), val.clone());
                            val
                        }
                    } else {
                        None
                    }
                }
                None => index.rust_library_name(self.from_file, buf),
            };
            self.library_name = Some(resolved);
        }
        self.library_name.as_ref().and_then(|o| o.as_deref())
    }
}

/// Whether an import is written as a path into the project rather than a
/// package name: relative (`./x`, `../x`, Python `.x`), Rust `crate::`,
/// `self::` or `super::`, or a `@/` / `~/` alias. One of these that does
/// not resolve is a broken import or a gap in fcs, not an external package.
pub fn is_local_spec(spec: &str) -> bool {
    let s = spec.trim();
    s.starts_with('.')
        || s.starts_with("crate::")
        || s.starts_with("self::")
        || s.starts_with("super::")
        || s.starts_with("@/")
        || s.starts_with("~/")
}

/// Resolve `.` and `..` components without touching the file system.
///
/// Correct for paths whose existing prefix is already canonical (no
/// symlinked directories), which is what every candidate built from a
/// registered path is. A `..` that would climb above the root is dropped.
pub fn normalize_lexically(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    None | Some(Component::RootDir) | Some(Component::Prefix(_))
                ) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn is_js_config_name(name: &str) -> bool {
    name == "jsconfig.json" || (name.starts_with("tsconfig") && name.ends_with(".json"))
}

/// Read a tsconfig/jsconfig, applying its `extends` chain (relative and
/// absolute entries; configs from npm packages are skipped). `None` when
/// the file cannot be read or parsed.
fn load_js_config(file: &Path, depth: usize) -> Option<JsConfig> {
    const MAX_EXTENDS_DEPTH: usize = 8;
    let text = std::fs::read_to_string(file).ok()?;
    let value: serde_json::Value = serde_json::from_str(&strip_jsonc(&text)).ok()?;
    let dir = file.parent()?;
    let mut config = JsConfig {
        paths_base: dir.to_path_buf(),
        ..JsConfig::default()
    };
    let mut paths_dir = None;
    if depth < MAX_EXTENDS_DEPTH {
        let extends: Vec<&str> = match value.get("extends") {
            Some(serde_json::Value::String(s)) => vec![s.as_str()],
            Some(serde_json::Value::Array(a)) => a.iter().filter_map(|v| v.as_str()).collect(),
            _ => Vec::new(),
        };
        // Later entries override earlier ones.
        for parent in extends {
            let parent_path = Path::new(parent);
            if !(parent.starts_with('.') || parent_path.is_absolute()) {
                continue;
            }
            let mut parent_file = normalize_lexically(&dir.join(parent_path));
            if parent_file.extension().is_none_or(|e| e != "json") {
                parent_file.as_mut_os_string().push(".json");
            }
            if let Some(inherited) = load_js_config(&parent_file, depth + 1) {
                if inherited.base_url.is_some() {
                    config.base_url = inherited.base_url;
                }
                if !inherited.paths.is_empty() {
                    config.paths = inherited.paths;
                    paths_dir = Some(inherited.paths_base);
                }
            }
        }
    }
    let options = value.get("compilerOptions");
    if let Some(base) = options
        .and_then(|o| o.get("baseUrl"))
        .and_then(|b| b.as_str())
    {
        config.base_url = Some(normalize_lexically(&dir.join(base)));
    }
    if let Some(paths) = options
        .and_then(|o| o.get("paths"))
        .and_then(|p| p.as_object())
    {
        config.paths = paths
            .iter()
            .map(|(pattern, targets)| {
                let targets = targets
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|t| t.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                (pattern.clone(), targets)
            })
            .collect();
        paths_dir = Some(dir.to_path_buf());
    }
    config.paths_base = config
        .base_url
        .clone()
        .or(paths_dir)
        .unwrap_or_else(|| dir.to_path_buf());
    Some(config)
}

/// tsconfig files are JSON with comments and trailing commas: drop both so
/// `serde_json` can parse them.
fn strip_jsonc(text: &str) -> String {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut no_comments = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            no_comments.push(c);
            match c {
                '\\' => no_comments.extend(chars.next()),
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match (c, chars.peek()) {
            ('/', Some('/')) => {
                if chars.by_ref().any(|c| c == '\n') {
                    no_comments.push('\n');
                }
            }
            ('/', Some('*')) => {
                chars.next();
                let mut prev = ' ';
                chars
                    .by_ref()
                    .find(|&c| std::mem::replace(&mut prev, c) == '*' && c == '/');
                no_comments.push(' ');
            }
            _ => {
                in_string = c == '"';
                no_comments.push(c);
            }
        }
    }
    let mut out = String::with_capacity(no_comments.len());
    let mut chars = no_comments.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            match c {
                '\\' => out.extend(chars.next()),
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        in_string = c == '"';
        // A trailing comma: the next significant character closes.
        if c == ',' && matches!(chars.clone().find(|c| !c.is_whitespace()), Some('}' | ']')) {
            continue;
        }
        out.push(c);
    }
    out
}

impl DependencyIndex {
    /// Estimated heap bytes: (edges and counts, path tables). See
    /// [`crate::heap_size`].
    pub fn heap_bytes(&self) -> (u64, u64) {
        use crate::heap_size as h;
        let edges = h::map(&self.imports)
            + self.imports.values().map(h::set).sum::<u64>()
            + h::map(&self.imported_by)
            + self.imported_by.values().map(h::set).sum::<u64>()
            + h::map(&self.import_counts);
        // The paths themselves are the file store's (counted there).
        let paths = h::map(&self.path_to_id)
            + h::map(&self.filename_to_paths)
            + self
                .filename_to_paths
                .iter()
                .map(|(k, v)| h::string(k) + h::vec(v))
                .sum::<u64>()
            + h::map(&self.id_to_path)
            + h::map(&self.files_per_dir)
            + self
                .files_per_dir
                .keys()
                .map(|k| h::path_buf(&k.0))
                .sum::<u64>()
            + h::map(&self.files_below)
            + self
                .files_below
                .keys()
                .map(|k| h::path_buf(&k.0))
                .sum::<u64>();
        (edges, paths)
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// Register a file path with its ID for import resolution.
    ///
    /// Re-registering an id (the watcher's update path) is idempotent: the
    /// previous path mapping for that id is dropped first, so repeated edits
    /// of one file never accumulate duplicate `filename_to_paths` entries.
    pub fn register_file(&mut self, file_id: u32, path: &Path) {
        // Only a path we have not seen needs the realpath walk.
        if self.path_to_id.get(FastPath::new(path)) == Some(&file_id) {
            return;
        }
        let stored_path = match path.canonicalize() {
            Ok(canonical) => canonical,
            // Fallback to the path as-is if canonicalization fails
            Err(_) => path.to_path_buf(),
        };
        self.register_canonical_file(file_id, stored_path.into());
    }

    /// [`Self::register_file`] for a path that is already canonical (the
    /// file store's key, a persisted path): no file-system access at all.
    /// Restoring a 61k-file index spent 16 s in realpath walks here. Pass
    /// the file store's interned path so the tables hold no copy of it.
    pub fn register_canonical_file(&mut self, file_id: u32, stored_path: Arc<Path>) {
        self.register_canonical(file_id, stored_path, None, true);
    }

    /// [`Self::register_canonical_file`] for many files at once (a load).
    /// Each directory's ancestors are counted once for all of its files,
    /// rather than once per file: hashing every ancestor of every file was
    /// most of this at 302,000 files.
    pub fn register_canonical_files(&mut self, files: impl IntoIterator<Item = (u32, Arc<Path>)>) {
        let files = files.into_iter();
        let expected = match files.size_hint() {
            (_, Some(most)) => most,
            (least, None) => least,
        };
        self.path_to_id.reserve(expected);
        self.id_to_path.reserve(expected);
        let mut per_dir: FxHashMap<FastPathBuf, u32> = FxHashMap::default();
        // Files come in id order, which is walk order, so neighbours share a
        // folder: count each run of one folder's files with one lookup
        // instead of hashing the folder for every file (a third of
        // registering 302,000 files at load).
        let mut run: Option<(Arc<Path>, u32)> = None;
        let mut flush = |this: &mut Self, run: Option<(Arc<Path>, u32)>| {
            let Some((path, n)) = run else { return };
            let Some(dir) = parent_fast(&path) else {
                return;
            };
            for counts in [&mut this.files_per_dir, &mut per_dir] {
                match counts.get_mut(FastPath::new(dir)) {
                    Some(count) => *count += n,
                    None => {
                        counts.insert(FastPathBuf(dir.to_path_buf()), n);
                    }
                }
            }
        };
        for (file_id, stored_path) in files {
            if !self.register_canonical(file_id, stored_path.clone(), None, false) {
                continue;
            }
            match &mut run {
                Some((path, n)) if same_parent(path, &stored_path) => *n += 1,
                _ => {
                    let done = run.replace((stored_path, 1));
                    flush(self, done);
                }
            }
        }
        flush(self, run.take());
        for (dir, n) in per_dir {
            let mut cur: Option<&Path> = Some(&dir);
            while let Some(above) = cur {
                match self.files_below.get_mut(FastPath::new(above)) {
                    Some(count) => *count += n,
                    None => {
                        self.files_below.insert(FastPathBuf(above.to_path_buf()), n);
                    }
                }
                cur = parent_fast(above);
            }
        }
    }

    /// Registers one file; false when it already was. With `per_dir`, the
    /// `files_below` counts are left to the caller: the file is counted in
    /// its directory's entry there. Without `count_dir`, the caller counts
    /// the file in `files_per_dir` and `per_dir` too.
    fn register_canonical(
        &mut self,
        file_id: u32,
        stored_path: Arc<Path>,
        per_dir: Option<&mut FxHashMap<FastPathBuf, u32>>,
        count_dir: bool,
    ) -> bool {
        // `path_to_id` maps the path to `file_id` exactly when `id_to_path`
        // maps `file_id` to the path, so one lookup by id (not by path,
        // whose hash walks every component) tells whether it is registered.
        if let Some(previous) = self.id_to_path.get(&file_id) {
            if *previous == stored_path {
                return false; // already registered under exactly this path
            }
            self.unregister_path_lookups(file_id);
        }

        // Parsing the name via memrchr on clean Unix paths: once, not per check.
        let name = file_name_fast(&stored_path).and_then(|s| s.to_str());

        // Add to filename inverted index for fast non-relative lookups
        if let Some(filename) = name {
            match self.filename_to_paths.get_mut(filename) {
                Some(paths) => paths.push(stored_path.clone()),
                None => {
                    self.filename_to_paths
                        .insert(filename.to_string(), vec![stored_path.clone()]);
                }
            }
        }

        if name == Some("Cargo.toml") {
            if let Some(root) = parent_fast(&stored_path) {
                self.rust_crate_names
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(root);
            }
            self.rust_crate_srcs
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
        if name.is_some_and(is_js_config_name) {
            // An edited config can change any directory's resolution
            // (through `extends`), so start over.
            *self.js_configs.write().unwrap_or_else(|e| e.into_inner()) = JsConfigCache::default();
        }
        if name == Some("package.json") {
            *self.js_packages.write().unwrap_or_else(|e| e.into_inner()) = None;
        }
        if let Some(dir) = count_dir.then(|| parent_fast(&stored_path)).flatten() {
            match self.files_per_dir.get_mut(FastPath::new(dir)) {
                Some(n) => *n += 1,
                None => {
                    self.files_per_dir.insert(FastPathBuf(dir.to_path_buf()), 1);
                }
            }
            match per_dir {
                Some(per_dir) => match per_dir.get_mut(FastPath::new(dir)) {
                    Some(n) => *n += 1,
                    None => {
                        per_dir.insert(FastPathBuf(dir.to_path_buf()), 1);
                    }
                },
                None => {
                    let mut cur: Option<&Path> = Some(dir);
                    while let Some(above) = cur {
                        match self.files_below.get_mut(FastPath::new(above)) {
                            Some(n) => *n += 1,
                            None => {
                                self.files_below.insert(FastPathBuf(above.to_path_buf()), 1);
                            }
                        }
                        cur = parent_fast(above);
                    }
                }
            }
        }
        self.path_to_id
            .insert(FastArcPath(stored_path.clone()), file_id);
        self.id_to_path.insert(file_id, stored_path);
        true
    }

    /// Drop `file_id` from `path_to_id`, `id_to_path` and `filename_to_paths`.
    fn unregister_path_lookups(&mut self, file_id: u32) {
        let Some(path) = self.id_to_path.remove(&file_id) else {
            return;
        };
        self.path_to_id.remove(FastPath::new(&path));
        if let Some(dir) = parent_fast(&path) {
            if let Some(n) = self.files_per_dir.get_mut(FastPath::new(dir)) {
                *n -= 1;
                if *n == 0 {
                    self.files_per_dir.remove(FastPath::new(dir));
                }
            }
            let mut cur: Option<&Path> = Some(dir);
            while let Some(above) = cur {
                if let Some(n) = self.files_below.get_mut(FastPath::new(above)) {
                    *n -= 1;
                    if *n == 0 {
                        self.files_below.remove(FastPath::new(above));
                    }
                }
                cur = parent_fast(above);
            }
        }
        if let Some(filename) = path.file_name().and_then(|s| s.to_str()) {
            if let Some(paths) = self.filename_to_paths.get_mut(filename) {
                paths.retain(|p| *p != path);
                if paths.is_empty() {
                    self.filename_to_paths.remove(filename);
                }
            }
        }
    }

    /// Add an import relationship: `from_file` imports `to_file`
    pub fn add_import(&mut self, from_file: u32, to_file: u32) {
        // Add forward edge
        self.imports.entry(from_file).or_default().insert(to_file);

        // Add reverse edge
        self.imported_by
            .entry(to_file)
            .or_default()
            .insert(from_file);

        // Update cached count
        let count = self.imported_by.get(&to_file).map(|s| s.len()).unwrap_or(0);
        self.import_counts.insert(to_file, count as u32);
    }

    /// Whether `path` is a manifest/config file whose contents affect how
    /// other files' imports resolve (`Cargo.toml`, `package.json`,
    /// `jsconfig.json`, `tsconfig*.json`).
    pub fn is_config_file(path: &Path) -> bool {
        matches!(
            path.file_name().and_then(|s| s.to_str()),
            Some("Cargo.toml" | "package.json")
        ) || path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(is_js_config_name)
    }

    /// Drop cached manifest/config data if `path` is a config file edited in
    /// place (where its path stays registered under the same id).
    pub fn invalidate_config_if_needed(&self, path: &Path) {
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            return;
        };
        if name == "Cargo.toml" {
            if let Some(root) = path.parent() {
                self.rust_crate_names
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(root);
            }
            self.rust_crate_srcs
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        } else if is_js_config_name(name) {
            *self.js_configs.write().unwrap_or_else(|e| e.into_inner()) = JsConfigCache::default();
        } else if name == "package.json" {
            *self.js_packages.write().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    /// Add import from raw import path string, resolving it relative to the source file
    pub fn add_import_from_path(
        &mut self,
        from_file_id: u32,
        from_file_path: &Path,
        import_path: &str,
    ) -> Option<u32> {
        let to_file_id = self.resolve_import_to_id(from_file_path, import_path)?;
        self.add_import(from_file_id, to_file_id);
        Some(to_file_id)
    }

    /// Resolve an import path directly to the target file's indexed ID,
    /// avoiding a `PathBuf` allocation and a second `path_to_id` lookup.
    pub fn resolve_import_to_id(&self, from_file: &Path, import_path: &str) -> Option<u32> {
        self.resolve_import_to_id_cached(from_file, import_path, None, None)
    }

    /// Batch variant of [`Self::resolve_import_to_id`] that reuses shared Python
    /// batch hints and a per-worker resolution cache.
    pub fn resolve_import_to_id_cached(
        &self,
        from_file: &Path,
        import_path: &str,
        py_hints: Option<&PyResolveBatchHints<'_>>,
        py_cache: Option<&mut PyResolveWorkerCache>,
    ) -> Option<u32> {
        let literal = Path::new(import_path);
        if literal.is_absolute() {
            return self.indexed_id(literal);
        }
        let canonical;
        let from_file = if self.path_to_id.contains_key(FastPath::new(from_file)) {
            from_file
        } else {
            match from_file.canonicalize() {
                Ok(c) => {
                    canonical = c;
                    &canonical
                }
                Err(_) => from_file,
            }
        };
        let ext = crate::utils::extension_fast(from_file)
            .and_then(|e| e.to_str())
            .unwrap_or("");
        match ext {
            "rs" => self.resolve_rust_id_cached(from_file, import_path, py_cache),
            "py" | "pyi" | "pyw" => {
                let mut py_ctx: Option<PythonFileContext<'_>> = None;
                let mut local_buf = if py_cache.is_some() {
                    PathBuf::new()
                } else {
                    PathBuf::with_capacity(from_file.as_os_str().len() + 64)
                };
                self.resolve_python_id_with_ctx(
                    from_file,
                    import_path,
                    &mut py_ctx,
                    &mut local_buf,
                    py_hints,
                    py_cache,
                )
            }
            "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => {
                self.resolve_js_id(from_file, import_path)
            }
            _ => {
                if ext.eq_ignore_ascii_case("rs") {
                    self.resolve_rust_id_cached(from_file, import_path, py_cache)
                } else if ext.eq_ignore_ascii_case("py")
                    || ext.eq_ignore_ascii_case("pyi")
                    || ext.eq_ignore_ascii_case("pyw")
                {
                    let mut py_ctx: Option<PythonFileContext<'_>> = None;
                    let mut local_buf = if py_cache.is_some() {
                        PathBuf::new()
                    } else {
                        PathBuf::with_capacity(from_file.as_os_str().len() + 64)
                    };
                    self.resolve_python_id_with_ctx(
                        from_file,
                        import_path,
                        &mut py_ctx,
                        &mut local_buf,
                        py_hints,
                        py_cache,
                    )
                } else if ext.eq_ignore_ascii_case("js")
                    || ext.eq_ignore_ascii_case("jsx")
                    || ext.eq_ignore_ascii_case("mjs")
                    || ext.eq_ignore_ascii_case("cjs")
                    || ext.eq_ignore_ascii_case("ts")
                    || ext.eq_ignore_ascii_case("tsx")
                    || ext.eq_ignore_ascii_case("mts")
                    || ext.eq_ignore_ascii_case("cts")
                {
                    self.resolve_js_id(from_file, import_path)
                } else {
                    None
                }
            }
        }
    }

    /// Build read-only hints for batch Python import resolution: maps each
    /// indexed directory name and `.py` stem to the exact parent directories
    /// containing it. Returns `None` if any indexed path is non-clean (forcing
    /// the normal `FastPath` lookup fallback).
    pub fn py_resolve_batch_hints(&self) -> Option<PyResolveBatchHints<'_>> {
        #[cfg(not(unix))]
        {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let mut roots_for_first: FxHashMap<&str, RootSet<'_>> =
                FxHashMap::with_capacity_and_hasher(
                    self.files_below.len() + self.filename_to_paths.len() / 2,
                    Default::default(),
                );
            for dir in self.files_below.keys() {
                if !crate::utils::is_clean_unix_path(dir.as_os_str().as_bytes()) {
                    return None;
                }
                if let (Some(name), Some(parent)) = (
                    file_name_fast(dir).and_then(|s| s.to_str()),
                    parent_fast(dir),
                ) {
                    roots_for_first
                        .entry(name)
                        .and_modify(|s| s.insert(parent))
                        .or_insert(RootSet::One(parent));
                }
            }
            for (filename, paths) in &self.filename_to_paths {
                let Some(stem) = filename.strip_suffix(".py") else {
                    continue;
                };
                for path in paths {
                    if !crate::utils::is_clean_unix_path(path.as_os_str().as_bytes()) {
                        return None;
                    }
                    if let Some(parent) = parent_fast(path) {
                        roots_for_first
                            .entry(stem)
                            .and_modify(|s| s.insert(parent))
                            .or_insert(RootSet::One(parent));
                    }
                }
            }
            Some(PyResolveBatchHints { roots_for_first })
        }
    }

    /// Resolve all imports of one file at once, hoisting per-file work
    /// (canonical verification, extension dispatch, Python ancestor/package
    /// root discovery, and JS config/repo-root lookups) once per file instead
    /// of repeating it per import.
    pub fn resolve_imports_for_file(
        &self,
        file_id: u32,
        from_file: &Path,
        import_paths: Vec<String>,
    ) -> (Vec<(u32, u32)>, Vec<String>) {
        self.resolve_imports_for_file_cached(file_id, from_file, import_paths, None, None)
    }

    /// Batch variant of [`Self::resolve_imports_for_file`] that reuses shared
    /// Python known-name hints and a per-worker resolution cache across files.
    pub fn resolve_imports_for_file_cached(
        &self,
        file_id: u32,
        from_file: &Path,
        import_paths: Vec<String>,
        py_hints: Option<&PyResolveBatchHints<'_>>,
        mut py_cache: Option<&mut PyResolveWorkerCache>,
    ) -> (Vec<(u32, u32)>, Vec<String>) {
        if import_paths.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let canonical;
        let from_file = if self.path_to_id.contains_key(FastPath::new(from_file)) {
            from_file
        } else {
            match from_file.canonicalize() {
                Ok(c) => {
                    canonical = c;
                    &canonical
                }
                Err(_) => from_file,
            }
        };
        let ext = file_name_fast(from_file)
            .and_then(|s| s.to_str())
            .and_then(|name| name.rsplit_once('.').map(|(_, e)| e))
            .unwrap_or("");
        enum Lang {
            Rust,
            Python,
            Js,
            Other,
        }
        let lang = match ext {
            "rs" => Lang::Rust,
            "py" | "pyi" | "pyw" => Lang::Python,
            "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => Lang::Js,
            _ if ext.eq_ignore_ascii_case("rs") => Lang::Rust,
            _ if ext.eq_ignore_ascii_case("py")
                || ext.eq_ignore_ascii_case("pyi")
                || ext.eq_ignore_ascii_case("pyw") =>
            {
                Lang::Python
            }
            _ if ext.eq_ignore_ascii_case("js")
                || ext.eq_ignore_ascii_case("jsx")
                || ext.eq_ignore_ascii_case("mjs")
                || ext.eq_ignore_ascii_case("cjs")
                || ext.eq_ignore_ascii_case("ts")
                || ext.eq_ignore_ascii_case("tsx")
                || ext.eq_ignore_ascii_case("mts")
                || ext.eq_ignore_ascii_case("cts") =>
            {
                Lang::Js
            }
            _ => Lang::Other,
        };

        let mut resolved = Vec::new();
        let mut unresolved = Vec::new();
        match lang {
            Lang::Python => {
                let mut py_ctx: Option<PythonFileContext<'_>> = None;
                let mut buf = PathBuf::with_capacity(from_file.as_os_str().len() + 64);
                for import_path in import_paths {
                    let hit = if Path::new(&import_path).is_absolute() {
                        self.indexed_id(Path::new(&import_path))
                    } else {
                        self.resolve_python_id_with_ctx(
                            from_file,
                            &import_path,
                            &mut py_ctx,
                            &mut buf,
                            py_hints,
                            py_cache.as_deref_mut(),
                        )
                    };
                    if let Some(to_id) = hit {
                        resolved.push((file_id, to_id));
                    } else {
                        unresolved.push(import_path);
                    }
                }
            }
            Lang::Rust => {
                let mut rs_ctx = RustFileContext::new(from_file);
                let mut buf = PathBuf::with_capacity(from_file.as_os_str().len() + 64);
                for import_path in import_paths {
                    let hit = if Path::new(&import_path).is_absolute() {
                        self.indexed_id(Path::new(&import_path))
                    } else {
                        self.resolve_rust_id_with_ctx(
                            &mut rs_ctx,
                            &import_path,
                            &mut buf,
                            py_cache.as_deref_mut(),
                        )
                    };
                    if let Some(to_id) = hit {
                        resolved.push((file_id, to_id));
                    } else {
                        unresolved.push(import_path);
                    }
                }
            }
            Lang::Js => {
                let mut js_ctx = parent_fast(from_file).map(|dir| JsFileContext::new(self, dir));
                let mut buf = PathBuf::with_capacity(from_file.as_os_str().len() + 64);
                for import_path in import_paths {
                    let hit = if Path::new(&import_path).is_absolute() {
                        self.indexed_id(Path::new(&import_path))
                    } else if let Some(ctx) = js_ctx.as_mut() {
                        self.resolve_js_id_with_ctx(ctx, &import_path, &mut buf)
                    } else {
                        None
                    };
                    if let Some(to_id) = hit {
                        resolved.push((file_id, to_id));
                    } else {
                        unresolved.push(import_path);
                    }
                }
            }
            Lang::Other => {
                for import_path in import_paths {
                    let literal = Path::new(&import_path);
                    if literal.is_absolute() {
                        if let Some(to_id) = self.indexed_id(literal) {
                            resolved.push((file_id, to_id));
                            continue;
                        }
                    }
                    unresolved.push(import_path);
                }
            }
        }
        (resolved, unresolved)
    }

    /// Resolve an import path to an indexed file, using the *importing* file's
    /// language (by extension) to pick the resolution rules.
    ///
    /// Only structural resolutions are attempted: Rust module paths against
    /// the crate root / module directory, Python relative and package
    /// imports, JS/TS relative paths (with extension and `index` probing) and
    /// `@/`-style source-root aliases. Bare package names (`react`, `os`,
    /// `serde`) resolve to `None`; there is deliberately no "any file with that
    /// name anywhere in the repo" fallback, which produced false edges that
    /// inflated the "heavily imported" ranking boost on unrelated files.
    ///
    /// An absolute `import_path` is an edge the engine re-queued when its
    /// target was removed (`SearchEngine::park_dependents`); it resolves
    /// only to that exact indexed path. No supported language spells an
    /// import as an absolute file-system path.
    ///
    /// This method is thread-safe and only requires `&self`.
    pub fn resolve_import_path(&self, from_file: &Path, import_path: &str) -> Option<PathBuf> {
        let id = self.resolve_import_to_id(from_file, import_path)?;
        self.id_to_path.get(&id).map(|p| p.to_path_buf())
    }

    /// Is `candidate` an indexed file? Returns its file ID without allocating
    /// a `PathBuf` on hit.
    #[inline]
    fn indexed_id(&self, candidate: &Path) -> Option<u32> {
        if let Some(&id) = self.path_to_id.get(FastPath::new(candidate)) {
            return Some(id);
        }
        let needs_normalizing = candidate.components().any(|c| {
            matches!(
                c,
                std::path::Component::CurDir | std::path::Component::ParentDir
            )
        });
        if !needs_normalizing {
            return None;
        }
        let normalized = normalize_lexically(candidate);
        if normalized != candidate {
            return self
                .path_to_id
                .get(FastPath::new(normalized.as_path()))
                .copied();
        }
        None
    }

    /// Fast lookup for a candidate built from a canonical directory plus
    /// plain identifier segments (never containing `.` or `..`).
    #[inline]
    fn indexed_clean_id(&self, candidate: &Path) -> Option<u32> {
        self.path_to_id.get(FastPath::new(candidate)).copied()
    }

    // ---------------------------------------------------------------- Rust

    /// Directory that holds the *child modules* of `file`: `foo/` for
    /// `foo.rs`, the containing directory for `mod.rs` / `lib.rs` / `main.rs`
    /// (and any other crate-root style file such as `build.rs` or a bin).
    fn rust_module_dir(file: &Path) -> Option<PathBuf> {
        let parent = file.parent()?;
        let stem = file.file_stem()?.to_str()?;
        Some(match stem {
            "mod" | "lib" | "main" => parent.to_path_buf(),
            _ => parent.join(stem),
        })
    }

    /// `src/` of the nearest enclosing crate (directory with `Cargo.toml`),
    /// falling back to the file's own directory. Cached per directory to avoid
    /// repeating `stat` syscalls on every `use crate::` import.
    fn rust_crate_src(&self, file: &Path) -> PathBuf {
        let Some(parent) = parent_fast(file) else {
            return PathBuf::new();
        };
        if let Some(cached) = self
            .rust_crate_srcs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(parent)
        {
            return cached.clone();
        }
        let mut found = None;
        let mut dir = Some(parent);
        while let Some(d) = dir {
            if d.join("Cargo.toml").is_file() {
                let src = d.join("src");
                found = Some(if src.is_dir() { src } else { d.to_path_buf() });
                break;
            }
            dir = parent_fast(d);
        }
        let result = found.unwrap_or_else(|| parent.to_path_buf());
        self.rust_crate_srcs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(parent.to_path_buf(), result.clone());
        result
    }

    /// The name the crate `file` belongs to is imported by (`[lib] name`,
    /// else `[package] name` with `-` mapped to `_`), from its indexed
    /// `Cargo.toml`.
    pub fn rust_crate_name(&self, file: &Path) -> Option<String> {
        let mut buf = PathBuf::new();
        self.rust_library_name(file, &mut buf)
    }

    /// The name a crate's binaries, tests and examples import its library
    /// by: `[lib] name`, else `[package] name` with `-` mapped to `_`.
    ///
    /// The crate root is found through the *indexed* `Cargo.toml` (no
    /// file-system walk: this runs for every external `use serde::…`), and
    /// each manifest is read once.
    fn rust_library_name(&self, file: &Path, buf: &mut PathBuf) -> Option<String> {
        let mut cur = parent_fast(file);
        let mut root = None;
        while let Some(d) = cur {
            if self.files_per_dir.contains_key(FastPath::new(d)) {
                buf.clear();
                buf.push(d);
                buf.push("Cargo.toml");
                if self.path_to_id.contains_key(FastPath::new(buf.as_path())) {
                    root = Some(d);
                    break;
                }
            }
            cur = parent_fast(d);
        }
        let root = root?;
        if let Some(cached) = self
            .rust_crate_names
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(root)
        {
            return cached.clone();
        }
        let name = std::fs::read_to_string(root.join("Cargo.toml"))
            .ok()
            .and_then(|manifest| toml::from_str::<toml::Value>(&manifest).ok())
            .and_then(|value| {
                let name = value
                    .get("lib")
                    .and_then(|l| l.get("name"))
                    .or_else(|| value.get("package").and_then(|p| p.get("name")))?;
                Some(name.as_str()?.replace('-', "_"))
            });
        self.rust_crate_names
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(root.to_path_buf(), name.clone());
        name
    }

    fn resolve_rust_id_cached(
        &self,
        from_file: &Path,
        import_path: &str,
        worker: Option<&mut PyResolveWorkerCache>,
    ) -> Option<u32> {
        let mut ctx = RustFileContext::new(from_file);
        let mut buf = PathBuf::new();
        self.resolve_rust_id_with_ctx(&mut ctx, import_path, &mut buf, worker)
    }

    fn resolve_rust_id_with_ctx(
        &self,
        ctx: &mut RustFileContext<'_>,
        import_path: &str,
        buf: &mut PathBuf,
        mut worker: Option<&mut PyResolveWorkerCache>,
    ) -> Option<u32> {
        // `use a::b::{c, d};` / `use a::*;` -> drop the group / glob tail.
        let cleaned = import_path
            .split('{')
            .next()
            .unwrap_or("")
            .trim()
            .trim_end_matches("::")
            .trim_end_matches('*')
            .trim_end_matches("::");
        // `use x as y` -> x
        let cleaned = cleaned.split_whitespace().next().unwrap_or("");
        let mut stack_segs = [""; 8];
        let mut overflow_segs: Vec<&str> = Vec::new();
        let mut seg_len = 0usize;
        for seg in cleaned.split("::").map(str::trim).filter(|s| !s.is_empty()) {
            if overflow_segs.is_empty() && seg_len < stack_segs.len() {
                stack_segs[seg_len] = seg;
                seg_len += 1;
            } else {
                if overflow_segs.is_empty() {
                    overflow_segs.extend_from_slice(&stack_segs[..seg_len]);
                }
                overflow_segs.push(seg);
            }
        }
        let segments: &[&str] = if overflow_segs.is_empty() {
            &stack_segs[..seg_len]
        } else {
            &overflow_segs
        };
        if segments.is_empty() {
            return None;
        }

        // Base directory the remaining segments are resolved against.
        match segments[0] {
            "crate" => {
                let src = ctx.crate_src(self, worker);
                self.resolve_rust_segments_id(src, &segments[1..], buf)
            }
            "self" => {
                let dir = ctx.module_dir()?;
                self.resolve_rust_segments_id(dir, &segments[1..], buf)
            }
            "super" => {
                let mut dir = ctx.module_dir()?;
                let mut idx = 0;
                while segments.get(idx) == Some(&"super") {
                    idx += 1;
                    dir = parent_fast(dir)?;
                }
                if let Some(id) = self.resolve_rust_segments_id(dir, &segments[idx..], buf) {
                    return Some(id);
                }
                // `use super::f;`: no module file below the ancestor is
                // named, so `f` is an item of the ancestor module itself
                // (as rustc resolves it): its file, `dir.rs` or
                // `dir/mod.rs`, or `lib.rs` (else `main.rs`) when the
                // ancestor is the crate root.
                if idx < segments.len() {
                    if let Some(id) = self.resolve_rust_segments_id(dir, &[], buf) {
                        return Some(id);
                    }
                }
                let dir = dir.to_path_buf();
                if dir.as_path() == ctx.crate_src(self, worker) {
                    for root in ["lib.rs", "main.rs"] {
                        buf.clear();
                        buf.push(&dir);
                        buf.push(root);
                        if let Some(id) = self.indexed_id(buf) {
                            return Some(id);
                        }
                    }
                }
                None
            }
            // `mod foo;` or `use foo::bar` naming a sibling module, the
            // crate's own library by name (`use my_crate::x` from `main.rs`,
            // a bin or `tests/`), or an external crate, which resolves to
            // nothing.
            first => {
                if ctx.module_dir_has_files(self) {
                    let dir = ctx.module_dir()?;
                    if let Some(found) = self.resolve_rust_segments_id(dir, segments, buf) {
                        return Some(found);
                    }
                }
                if ctx.library_name(self, buf, worker.as_deref_mut()) != Some(first) {
                    return None;
                }
                let rest = &segments[1..];
                let src = ctx.crate_src(self, worker);
                if rest.is_empty() {
                    buf.clear();
                    buf.push(src);
                    buf.push("lib.rs");
                    return self.indexed_id(buf);
                }
                self.resolve_rust_segments_id(src, rest, buf)
            }
        }
    }

    /// Module path `segments` under the module directory `base`.
    fn resolve_rust_segments_id(
        &self,
        base: &Path,
        segments: &[&str],
        buf: &mut PathBuf,
    ) -> Option<u32> {
        if segments.is_empty() {
            // `use crate;` / `use super::*;` etc. — the module file itself.
            buf.clear();
            buf.push(base);
            buf.push("mod.rs");
            if let Some(id) = self.indexed_id(buf) {
                return Some(id);
            }
            buf.clear();
            buf.push(base);
            buf.set_extension("rs");
            return self.indexed_id(buf);
        }
        // Try the longest module prefix first: `crate::a::b::Item` is the
        // file `a/b.rs` (or `a/b/mod.rs`); `Item` is a symbol, not a file.
        let clean = segments.iter().all(|s| *s != "." && *s != "..");
        if clean {
            if !self.files_below.contains_key(FastPath::new(base)) {
                return None;
            }
            buf.clear();
            buf.push(base);
            buf.push(segments[0]);
            if !self.files_below.contains_key(FastPath::new(buf.as_path())) {
                // Neither `base/seg0/mod.rs` nor any nested file under
                // `base/seg0/` exists; only `base/seg0.rs` can exist.
                if !self.files_per_dir.contains_key(FastPath::new(base)) {
                    return None;
                }
                buf.as_mut_os_string().push(".rs");
                return self.indexed_clean_id(buf);
            }
        }
        for k in (1..=segments.len()).rev() {
            buf.clear();
            buf.push(base);
            for seg in &segments[..k - 1] {
                buf.push(seg);
            }
            let last = segments[k - 1];
            buf.push(last);
            buf.as_mut_os_string().push(".rs");
            if let Some(id) = if clean {
                self.indexed_clean_id(buf)
            } else {
                self.indexed_id(buf)
            } {
                return Some(id);
            }
            buf.clear();
            buf.push(base);
            for seg in &segments[..k] {
                buf.push(seg);
            }
            buf.push("mod.rs");
            if let Some(id) = if clean {
                self.indexed_clean_id(buf)
            } else {
                self.indexed_id(buf)
            } {
                return Some(id);
            }
        }
        None
    }

    // -------------------------------------------------------------- Python

    fn resolve_python_id_with_ctx<'a>(
        &self,
        from_file: &'a Path,
        import_path: &str,
        py_ctx: &mut Option<PythonFileContext<'a>>,
        buf: &mut PathBuf,
        py_hints: Option<&PyResolveBatchHints<'_>>,
        mut py_cache: Option<&mut PyResolveWorkerCache>,
    ) -> Option<u32> {
        let dots = import_path.bytes().take_while(|&b| b == b'.').count();
        let rest = &import_path[dots..];
        let mut stack_segs = [""; 8];
        let mut n_segs = 0usize;
        let mut overflow_segs: Vec<&str> = Vec::new();
        for seg in rest.split('.') {
            if seg.is_empty() {
                continue;
            }
            if n_segs < stack_segs.len() {
                stack_segs[n_segs] = seg;
                n_segs += 1;
            } else {
                if overflow_segs.is_empty() {
                    overflow_segs.extend_from_slice(&stack_segs);
                }
                overflow_segs.push(seg);
            }
        }
        let segments: &[&str] = if overflow_segs.is_empty() {
            &stack_segs[..n_segs]
        } else {
            &overflow_segs
        };
        let dir = parent_fast(from_file)?;

        if dots > 0 {
            let work_buf = match py_cache.as_deref_mut() {
                Some(c) => &mut c.buf,
                None => buf,
            };
            // `.foo` = sibling package/module, `..foo` = parent package, ...
            let mut base = dir;
            for _ in 1..dots {
                base = parent_fast(base)?;
            }
            // `from .a import name` is the module `a.name` or `name` from
            // `a`; nothing shorter (Python fails the import). `from . import
            // name` where `name` is not a module imports it from the
            // package itself.
            let base_has_files = self.files_per_dir.contains_key(FastPath::new(base));
            return match self.python_candidates_id_fast(base, base_has_files, segments, work_buf) {
                Some((k, id)) if k + 1 >= segments.len() => Some(id),
                Some(_) => None,
                None if segments.len() <= 1 => {
                    work_buf.clear();
                    work_buf.push(base);
                    work_buf.push("__init__.py");
                    self.indexed_clean_id(work_buf)
                }
                None => None,
            };
        }

        // Fast O(1) rejection for stdlib / third-party absolute imports: if
        // `segments[0]` does not exist anywhere in the index, no root can match.
        let hint_roots: Option<&RootSet<'_>> = if let Some(hints) = py_hints {
            if let Some(&first) = segments.first() {
                if !first.contains(['/', '\\']) {
                    Some(hints.roots_for_first.get(first)?)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        // Cached batch path: reuse per-directory ancestor/package contexts and
        // scratch PathBuf across every Python file and parked import in the
        // same directory.
        if let Some(cache) = py_cache {
            let PyResolveWorkerCache {
                candidates,
                dir_contexts,
                buf: cache_buf,
                ..
            } = cache;
            let dir_ctx = match dir_contexts.get_mut(dir.as_os_str()) {
                Some(ctx) => ctx,
                None => {
                    let built = self.build_python_dir_context(dir, cache_buf);
                    dir_contexts
                        .entry(dir.as_os_str().to_os_string())
                        .or_insert(built)
                }
            };
            let valid_roots = hint_roots.filter(|_| dir_ctx.dir_is_clean);
            let mut best: Option<(usize, u32)> = None;
            let mut probe = |root: &Path, has_files: bool| -> Option<(usize, u32)> {
                if let Some(inner) = candidates.get(root.as_os_str()) {
                    if let Some(&hit) = inner.get(rest) {
                        return hit;
                    }
                }
                let res = self.python_candidates_id_fast(root, has_files, segments, cache_buf);
                candidates
                    .entry(root.as_os_str().to_os_string())
                    .or_default()
                    .insert(rest.to_string(), res);
                res
            };
            for &(ref root, has_files) in &dir_ctx.primary_roots {
                if let Some(vroots) = valid_roots {
                    if !vroots.contains(root) {
                        continue;
                    }
                }
                if let Some((k, id)) = probe(root, has_files) {
                    if k == segments.len() {
                        return Some(id);
                    }
                    if k + 1 >= segments.len() && best.is_none_or(|(bk, _)| k > bk) {
                        best = Some((k, id));
                    }
                }
            }
            if best.is_none() && dir_ctx.has_any_pkg {
                let may_hit_fallback = match valid_roots {
                    None => true,
                    Some(vroots) => dir_ctx
                        .ancestors
                        .iter()
                        .any(|(a, is_pkg)| *is_pkg && vroots.contains(a)),
                };
                if may_hit_fallback {
                    let fallback_roots = dir_ctx.fallback_roots(self, dir);
                    for root in fallback_roots {
                        if let Some(vroots) = valid_roots {
                            if !vroots.contains(root) {
                                continue;
                            }
                        }
                        if let Some((k, id)) = probe(root, true) {
                            if k == segments.len() {
                                return Some(id);
                            }
                            if k + 1 >= segments.len() && best.is_none_or(|(bk, _)| k > bk) {
                                best = Some((k, id));
                            }
                        }
                    }
                }
            }
            return best.map(|(_, id)| id);
        }

        let valid_roots: Option<&RootSet<'_>> = hint_roots.and_then(|roots| {
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                if crate::utils::is_clean_unix_path(dir.as_os_str().as_bytes()) {
                    Some(roots)
                } else {
                    None
                }
            }
            #[cfg(not(unix))]
            {
                let _ = roots;
                None
            }
        });

        // Uncached single-file path: compute the importing directory's candidate
        // roots once per file and reuse across every import in that file.
        let ctx = py_ctx.get_or_insert_with(|| self.build_python_file_context(dir, buf));
        let mut best: Option<(usize, u32)> = None;
        for &(ref root, has_files) in &ctx.primary_roots {
            if let Some(vroots) = valid_roots {
                if !vroots.contains(root) {
                    continue;
                }
            }
            if let Some((k, id)) = self.python_candidates_id_fast(root, has_files, segments, buf) {
                if k == segments.len() {
                    return Some(id);
                }
                if k + 1 >= segments.len() && best.is_none_or(|(bk, _)| k > bk) {
                    best = Some((k, id));
                }
            }
        }
        if best.is_none() && ctx.has_any_pkg {
            let may_hit_fallback = match valid_roots {
                None => true,
                Some(vroots) => ctx
                    .ancestors
                    .iter()
                    .any(|&(a, is_pkg)| is_pkg && vroots.contains(a)),
            };
            if may_hit_fallback {
                let fallback_roots = ctx.fallback_roots(self, dir);
                for &root in fallback_roots {
                    if let Some(vroots) = valid_roots {
                        if !vroots.contains(root) {
                            continue;
                        }
                    }
                    if let Some((k, id)) = self.python_candidates_id_fast(root, true, segments, buf)
                    {
                        if k == segments.len() {
                            return Some(id);
                        }
                        if k + 1 >= segments.len() && best.is_none_or(|(bk, _)| k > bk) {
                            best = Some((k, id));
                        }
                    }
                }
            }
        }
        best.map(|(_, id)| id)
    }

    fn build_python_dir_context(&self, dir: &Path, buf: &mut PathBuf) -> PythonDirContext {
        let mut ancestors: Vec<(PathBuf, bool)> = Vec::with_capacity(8);
        let mut primary_roots: Vec<(PathBuf, bool)> = Vec::with_capacity(8);
        let mut src_buf = PathBuf::with_capacity(dir.as_os_str().len() + 8);
        let mut has_any_pkg = false;

        #[cfg(unix)]
        let dir_is_clean = {
            use std::os::unix::ffi::OsStrExt;
            crate::utils::is_clean_unix_path(dir.as_os_str().as_bytes())
        };
        #[cfg(not(unix))]
        let dir_is_clean = false;

        let mut cur = Some(dir);
        while let Some(b) = cur {
            let has_files = self.files_per_dir.contains_key(FastPath::new(b));
            let is_pkg = if has_files {
                buf.clear();
                buf.push(b);
                buf.push("__init__.py");
                self.path_to_id.contains_key(FastPath::new(buf.as_path()))
            } else {
                false
            };
            if is_pkg {
                has_any_pkg = true;
            } else {
                primary_roots.push((b.to_path_buf(), has_files));
                src_buf.clear();
                src_buf.push(b);
                src_buf.push("src");
                if self.files_below.contains_key(FastPath::new(&src_buf)) {
                    let src_has_files = self.files_per_dir.contains_key(FastPath::new(&src_buf));
                    primary_roots.push((src_buf.clone(), src_has_files));
                }
            }
            ancestors.push((b.to_path_buf(), is_pkg));
            cur = parent_fast(b);
        }
        PythonDirContext {
            ancestors,
            primary_roots,
            has_any_pkg,
            dir_is_clean,
            fallback_roots: None,
        }
    }

    fn build_python_file_context<'a>(
        &self,
        dir: &'a Path,
        buf: &mut PathBuf,
    ) -> PythonFileContext<'a> {
        let mut ancestors: Vec<(&'a Path, bool)> = Vec::with_capacity(8);
        let mut primary_roots: Vec<(PathBuf, bool)> = Vec::with_capacity(8);
        let mut src_buf = PathBuf::with_capacity(dir.as_os_str().len() + 8);
        let mut has_any_pkg = false;

        let mut cur = Some(dir);
        while let Some(b) = cur {
            let has_files = self.files_per_dir.contains_key(FastPath::new(b));
            let is_pkg = if has_files {
                buf.clear();
                buf.push(b);
                buf.push("__init__.py");
                self.path_to_id.contains_key(FastPath::new(buf.as_path()))
            } else {
                false
            };
            if is_pkg {
                has_any_pkg = true;
            } else {
                primary_roots.push((b.to_path_buf(), has_files));
                src_buf.clear();
                src_buf.push(b);
                src_buf.push("src");
                if self.files_below.contains_key(FastPath::new(&src_buf)) {
                    let src_has_files = self.files_per_dir.contains_key(FastPath::new(&src_buf));
                    primary_roots.push((src_buf.clone(), src_has_files));
                }
            }
            ancestors.push((b, is_pkg));
            cur = parent_fast(b);
        }
        PythonFileContext {
            ancestors,
            primary_roots,
            has_any_pkg,
            fallback_roots: None,
        }
    }

    /// `a.b.c` under `base` -> `a/b/c.py`, `a/b/c/__init__.py`, and for
    /// `from a.b import name` where `name` is a symbol, `a/b.py` /
    /// `a/b/__init__.py`. Returns how many segments matched, with the file ID.
    fn python_candidates_id_fast(
        &self,
        base: &Path,
        base_has_files: bool,
        segments: &[&str],
        buf: &mut PathBuf,
    ) -> Option<(usize, u32)> {
        if segments.is_empty() {
            if !base_has_files {
                return None;
            }
            buf.clear();
            buf.push(base);
            buf.push("__init__.py");
            return self.indexed_clean_id(buf).map(|id| (0, id));
        }
        // Every candidate is `base/a.py` or a file under `base/a/`. For most
        // roots tried (every ancestor of the importer, for every import of
        // the standard library) neither exists, and one lookup says so.
        buf.clear();
        buf.push(base);
        buf.push(segments[0]);
        let has_subdir = self.files_below.contains_key(FastPath::new(buf.as_path()));
        if !has_subdir {
            if !base_has_files {
                return None;
            }
            buf.as_mut_os_string().push(".py");
            return self.indexed_clean_id(buf).map(|id| (1, id));
        }
        for k in (1..=segments.len()).rev() {
            buf.clear();
            buf.push(base);
            for seg in &segments[..k] {
                buf.push(seg);
            }
            buf.as_mut_os_string().push(".py");
            if let Some(id) = self.indexed_clean_id(buf) {
                return Some((k, id));
            }
            // Strip `.py` by clearing and re-using `base` + segments + `__init__.py`
            // only if we couldn't pop; stripping 3 ASCII bytes from `OsString` via
            // rebuilding keeps Windows/Unix portability clean.
            buf.clear();
            buf.push(base);
            for seg in &segments[..k] {
                buf.push(seg);
            }
            buf.push("__init__.py");
            if let Some(id) = self.indexed_clean_id(buf) {
                return Some((k, id));
            }
        }
        None
    }

    // --------------------------------------------------------------- JS/TS

    const JS_EXTENSIONS: [&'static str; 10] = [
        "ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts", "d.ts", "json",
    ];

    fn resolve_js_id(&self, from_file: &Path, import_path: &str) -> Option<u32> {
        let dir = parent_fast(from_file)?;
        let mut ctx = JsFileContext::new(self, dir);
        let mut buf = PathBuf::with_capacity(from_file.as_os_str().len() + 64);
        self.resolve_js_id_with_ctx(&mut ctx, import_path, &mut buf)
    }

    fn resolve_js_id_with_ctx(
        &self,
        ctx: &mut JsFileContext<'_>,
        import_path: &str,
        buf: &mut PathBuf,
    ) -> Option<u32> {
        let dir = ctx.dir;
        let spec = import_path.trim();
        if spec.starts_with("./") || spec.starts_with("../") || spec == "." || spec == ".." {
            return self.js_candidates_id(&dir.join(spec), buf);
        }
        // tsconfig/jsconfig `paths`, then `baseUrl`, as tsc resolves them.
        let has_config_rules = if let Some(config) = ctx.config(self).cloned() {
            if let Some(found) = self.resolve_js_config_id(&config, spec, buf) {
                return Some(found);
            }
            config.base_url.is_some() || !config.paths.is_empty()
        } else {
            false
        };
        // Workspace packages: an indexed package.json carries that name.
        if ctx.has_package_json {
            if let Some(found) = self.resolve_js_workspace_id(spec, buf) {
                return Some(found);
            }
        }
        // Source-root aliases (`@/x`, `~/x`) with no `paths` entry (bundler
        // aliases): nearest ancestor with a package.json or tsconfig.json,
        // else the repository root; then `src/x` or `x` under it.
        if let Some(rest) = spec.strip_prefix("@/").or_else(|| spec.strip_prefix("~/")) {
            let root = dir
                .ancestors()
                .find(|d| d.join("package.json").is_file() || d.join("tsconfig.json").is_file())
                .map(Path::to_path_buf)
                .or_else(|| ctx.repo_root(self).map(Path::to_path_buf))?;
            return self
                .js_candidates_id(&root.join("src").join(rest), buf)
                .or_else(|| self.js_candidates_id(&root.join(rest), buf));
        }
        // No tsconfig, or one without `baseUrl`/`paths`: treat the
        // repository root as `baseUrl`, so `components/Button` or
        // `src/lib/x` resolve when that file exists. Anything else
        // (`react`, `lodash/merge`) is an external package.
        if !has_config_rules {
            if let Some(root) = ctx.repo_root(self) {
                return self.js_candidates_id(&root.join(spec), buf);
            }
        }
        None
    }

    /// Nearest ancestor of `dir` holding `.git` (a directory, or a file in a
    /// worktree), cached per directory.
    fn js_repo_root(&self, dir: &Path) -> Option<PathBuf> {
        if let Some(cached) = self
            .js_configs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .repo_root
            .get(dir)
        {
            return cached.clone();
        }
        let root = dir
            .ancestors()
            .find(|d| d.join(".git").exists())
            .map(Path::to_path_buf);
        self.js_configs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .repo_root
            .insert(dir.to_path_buf(), root.clone());
        root
    }

    /// `@acme/shared` or `@acme/shared/sub` where some indexed package.json
    /// is named `@acme/shared`: its declared entry points, then `src/index`
    /// and `index` (a subpath: `src/sub`, then `sub`).
    fn resolve_js_workspace_id(&self, spec: &str, buf: &mut PathBuf) -> Option<u32> {
        // The name is `@scope/pkg` or `pkg`; anything after it is a subpath.
        let skip = usize::from(spec.starts_with('@'));
        let name_len = spec
            .match_indices('/')
            .nth(skip)
            .map_or(spec.len(), |(i, _)| i);
        let sub = spec.get(name_len + 1..).filter(|s| !s.is_empty());
        self.resolve_js_package_id(&spec[..name_len], sub, buf)
    }

    fn resolve_js_package_id(
        &self,
        name: &str,
        sub: Option<&str>,
        buf: &mut PathBuf,
    ) -> Option<u32> {
        let packages = self.js_packages();
        let package = packages.get(name)?;
        match sub {
            Some(sub) => self
                .js_candidates_id(&package.dir.join("src").join(sub), buf)
                .or_else(|| self.js_candidates_id(&package.dir.join(sub), buf)),
            None => package
                .entries
                .iter()
                .find_map(|entry| self.js_candidates_id(&package.dir.join(entry), buf))
                .or_else(|| self.js_candidates_id(&package.dir.join("src").join("index"), buf))
                .or_else(|| self.js_candidates_id(&package.dir.join("index"), buf)),
        }
    }

    /// Indexed package.json files by package name (read once, rebuilt after
    /// a package.json is registered).
    fn js_packages(&self) -> std::sync::Arc<FxHashMap<String, JsPackage>> {
        if let Some(packages) = self
            .js_packages
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            return packages.clone();
        }
        let mut packages = FxHashMap::default();
        for manifest in self
            .filename_to_paths
            .get("package.json")
            .into_iter()
            .flatten()
        {
            let Some(value) = std::fs::read_to_string(manifest)
                .ok()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            else {
                continue;
            };
            let (Some(name), Some(dir)) = (
                value.get("name").and_then(|n| n.as_str()),
                manifest.parent(),
            ) else {
                continue;
            };
            let mut entries: Vec<String> = ["types", "typings", "source", "module", "main"]
                .iter()
                .filter_map(|field| value.get(*field)?.as_str().map(String::from))
                .collect();
            let dot = match value.get("exports") {
                Some(serde_json::Value::Object(o)) => o.get(".").or(Some(&value["exports"])),
                other => other,
            };
            match dot {
                Some(serde_json::Value::String(s)) => entries.push(s.clone()),
                Some(serde_json::Value::Object(o)) => {
                    for condition in ["types", "source", "import", "require", "default"] {
                        if let Some(s) = o.get(condition).and_then(|v| v.as_str()) {
                            entries.push(s.to_string());
                        }
                    }
                }
                _ => {}
            }
            packages.insert(
                name.to_string(),
                JsPackage {
                    dir: dir.to_path_buf(),
                    entries,
                },
            );
        }
        let packages = std::sync::Arc::new(packages);
        *self.js_packages.write().unwrap_or_else(|e| e.into_inner()) = Some(packages.clone());
        packages
    }

    /// Resolve a non-relative specifier through `paths` (exact pattern
    /// first, then the wildcard pattern with the longest prefix; each of
    /// its targets in order), then under `baseUrl`.
    fn resolve_js_config_id(
        &self,
        config: &JsConfig,
        spec: &str,
        buf: &mut PathBuf,
    ) -> Option<u32> {
        let exact = config.paths.iter().find(|(pattern, _)| pattern == spec);
        let matched = exact.map(|(_, targets)| (targets, "")).or_else(|| {
            config
                .paths
                .iter()
                .filter_map(|(pattern, targets)| {
                    let (prefix, suffix) = pattern.split_once('*')?;
                    let star = spec.strip_prefix(prefix)?.strip_suffix(suffix)?;
                    Some((prefix.len(), targets, star))
                })
                .max_by_key(|(len, _, _)| *len)
                .map(|(_, targets, star)| (targets, star))
        });
        if let Some((targets, star)) = matched {
            for target in targets {
                let target = target.replacen('*', star, 1);
                if let Some(found) = self.js_candidates_id(&config.paths_base.join(target), buf) {
                    return Some(found);
                }
            }
        }
        config
            .base_url
            .as_ref()
            .and_then(|base| self.js_candidates_id(&base.join(spec), buf))
    }

    /// Settings of the tsconfig.json (or jsconfig.json) nearest to `dir`.
    fn js_config(&self, dir: &Path) -> Option<std::sync::Arc<JsConfig>> {
        let cached = {
            let cache = self.js_configs.read().unwrap_or_else(|e| e.into_inner());
            cache.nearest.get(dir).map(|config_file| {
                config_file
                    .as_ref()
                    .map(|f| cache.parsed.get(f).cloned().flatten())
            })
        };
        if let Some(config) = cached {
            return config.flatten();
        }
        let config_file = dir.ancestors().find_map(|d| {
            ["tsconfig.json", "jsconfig.json"]
                .iter()
                .map(|name| d.join(name))
                .find(|f| f.is_file())
        });
        let config = config_file.as_ref().and_then(|f| {
            let parsed = self
                .js_configs
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .parsed
                .get(f)
                .cloned();
            parsed.unwrap_or_else(|| load_js_config(f, 0).map(std::sync::Arc::new))
        });
        let mut cache = self.js_configs.write().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = &config_file {
            cache.parsed.insert(f.clone(), config.clone());
        }
        cache.nearest.insert(dir.to_path_buf(), config_file);
        config
    }

    /// Probe `p`, `p.<ext>`, `p` with `.js` swapped for `.ts`/`.tsx`, and
    /// `p/index.<ext>`, returning the indexed file ID directly.
    /// Short-circuits in O(1) via `files_per_dir` when neither `parent(p)`
    /// nor `p` contains any indexed files, and reuses `buf` to avoid
    /// per-extension heap allocations.
    fn js_candidates_id(&self, p: &Path, buf: &mut PathBuf) -> Option<u32> {
        let bytes = p.as_os_str().as_encoded_bytes();
        let needs_norm = bytes.ends_with(b"/")
            || bytes.starts_with(b".")
            || bytes.contains(&b'\\')
            || bytes.windows(2).any(|w| w == b"/." || w == b"//");
        let normalized;
        let clean: &Path = if needs_norm {
            normalized = normalize_lexically(p);
            &normalized
        } else {
            p
        };
        let has_parent =
            parent_fast(clean).is_some_and(|d| self.files_per_dir.contains_key(FastPath::new(d)));
        let has_dir = self.files_per_dir.contains_key(FastPath::new(clean));
        if !has_parent && !has_dir {
            return None;
        }
        if has_parent {
            if clean.extension().is_some() {
                if let Some(id) = self.indexed_clean_id(clean) {
                    return Some(id);
                }
                // TS convention: `import './foo.js'` refers to `foo.ts` on disk
                // (`.mjs` to `.mts`, `.cjs` to `.cts`).
                let s = clean.to_str().unwrap_or("");
                for (written, on_disk) in [
                    (".js", &["ts", "tsx"][..]),
                    (".jsx", &["tsx", "ts"][..]),
                    (".mjs", &["mts"][..]),
                    (".cjs", &["cts"][..]),
                ] {
                    if let Some(stem) = s.strip_suffix(written) {
                        for ext in on_disk {
                            buf.clear();
                            buf.as_mut_os_string().push(stem);
                            buf.as_mut_os_string().push(".");
                            buf.as_mut_os_string().push(ext);
                            if let Some(id) = self.indexed_clean_id(buf) {
                                return Some(id);
                            }
                        }
                    }
                }
            }
            if let Some(base) = clean.to_str() {
                for ext in Self::JS_EXTENSIONS {
                    buf.clear();
                    buf.as_mut_os_string().push(base);
                    buf.as_mut_os_string().push(".");
                    buf.as_mut_os_string().push(ext);
                    if let Some(id) = self.indexed_clean_id(buf) {
                        return Some(id);
                    }
                }
            }
        }
        if has_dir {
            for ext in Self::JS_EXTENSIONS {
                buf.clear();
                buf.push(clean);
                buf.push("index");
                buf.as_mut_os_string().push(".");
                buf.as_mut_os_string().push(ext);
                if let Some(id) = self.indexed_clean_id(buf) {
                    return Some(id);
                }
            }
        }
        None
    }

    /// Get file ID for a resolved path. Thread-safe.
    pub fn get_file_id(&self, path: &Path) -> Option<u32> {
        self.path_to_id.get(FastPath::new(path)).copied()
    }

    /// Batch insert multiple import edges. More efficient than repeated add_import calls.
    pub fn add_imports_batch(&mut self, edges: Vec<(u32, u32)>) {
        // Track only the to_file IDs touched by this batch so we update
        // import_counts in O(batch) rather than O(N_total).
        let mut touched_to_files = FxHashSet::default();
        for (from_file, to_file) in edges {
            self.imports.entry(from_file).or_default().insert(to_file);
            self.imported_by
                .entry(to_file)
                .or_default()
                .insert(from_file);
            touched_to_files.insert(to_file);
        }

        // Update cached counts only for files touched by this batch
        for to_file in touched_to_files {
            let count = self.imported_by.get(&to_file).map(|s| s.len()).unwrap_or(0);
            self.import_counts.insert(to_file, count as u32);
        }
    }

    /// Get the number of files that import the given file
    pub fn get_import_count(&self, file_id: u32) -> u32 {
        self.import_counts.get(&file_id).copied().unwrap_or(0)
    }

    /// Get all files that import the given file (dependents)
    pub fn get_dependents(&self, file_id: u32) -> Vec<u32> {
        self.imported_by
            .get(&file_id)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Get all files that the given file imports (dependencies)
    pub fn get_dependencies(&self, file_id: u32) -> Vec<u32> {
        self.imports
            .get(&file_id)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Get total number of dependency edges in the graph
    pub fn total_edges(&self) -> usize {
        self.imports.values().map(|s| s.len()).sum()
    }

    /// Get all import edges as (from_file_id, to_file_id) pairs
    pub fn get_all_edges(&self) -> Vec<(u32, u32)> {
        self.imports
            .iter()
            .flat_map(|(&from, targets)| targets.iter().map(move |&to| (from, to)))
            .collect()
    }

    /// Remove a file and all edges referencing it (for incremental updates).
    ///
    /// Drops the file from both the forward (`imports`) and reverse
    /// (`imported_by`) graphs, updates cached `import_counts` for any file whose
    /// dependent set changed, and removes it from the path lookups. Safe to call
    /// for an id that isn't present (no-op for the graph parts).
    pub fn remove_file(&mut self, file_id: u32) {
        // Forward edges out of `file_id`: remove the reverse entry on each target.
        if let Some(targets) = self.imports.remove(&file_id) {
            for to_file in targets {
                if let Some(set) = self.imported_by.get_mut(&to_file) {
                    set.remove(&file_id);
                    let count = set.len() as u32;
                    if count == 0 {
                        self.imported_by.remove(&to_file);
                        self.import_counts.remove(&to_file);
                    } else {
                        self.import_counts.insert(to_file, count);
                    }
                }
            }
        }

        // Reverse edges into `file_id`: remove the forward entry on each source.
        if let Some(sources) = self.imported_by.remove(&file_id) {
            for from_file in sources {
                if let Some(set) = self.imports.get_mut(&from_file) {
                    set.remove(&file_id);
                    if set.is_empty() {
                        self.imports.remove(&from_file);
                    }
                }
            }
        }
        self.import_counts.remove(&file_id);

        // Remove from path lookups so the id is no longer resolvable (O(1)
        // via id_to_path; also prunes the filename index so a removed path
        // can never be picked as a bare-name resolution candidate).
        self.unregister_path_lookups(file_id);
    }

    /// Remove every edge out of `file_id`, keeping the file and the edges
    /// into it. Returns the files that lost an in-edge.
    pub fn remove_out_edges(&mut self, file_id: u32) -> Vec<u32> {
        let Some(targets) = self.imports.remove(&file_id) else {
            return Vec::new();
        };
        for &to_file in &targets {
            if let Some(set) = self.imported_by.get_mut(&to_file) {
                set.remove(&file_id);
                let count = set.len() as u32;
                if count == 0 {
                    self.imported_by.remove(&to_file);
                    self.import_counts.remove(&to_file);
                } else {
                    self.import_counts.insert(to_file, count);
                }
            }
        }
        targets.into_iter().collect()
    }

    /// Clear all dependency information
    pub fn clear(&mut self) {
        self.imports.clear();
        self.imported_by.clear();
        self.import_counts.clear();
        self.path_to_id.clear();
        self.filename_to_paths.clear();
        self.id_to_path.clear();
        self.files_per_dir.clear();
        self.files_below.clear();
        self.rust_crate_names
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.rust_crate_srcs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        *self.js_configs.write().unwrap_or_else(|e| e.into_inner()) = JsConfigCache::default();
        *self.js_packages.write().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Check that both edge maps and the counts agree and that every edge
    /// joins live files. Each problem is pushed to `out` as (kind, detail).
    pub fn check_consistency(
        &self,
        is_live: impl Fn(u32) -> bool,
        out: &mut Vec<(&'static str, String)>,
    ) {
        for (&from, targets) in &self.imports {
            if targets.is_empty() {
                out.push(("graph", format!("file {from} has an empty import set")));
            }
            if !is_live(from) {
                out.push((
                    "graph",
                    format!("removed file {from} still imports {} files", targets.len()),
                ));
            }
            for &to in targets {
                if !is_live(to) {
                    out.push(("graph", format!("file {from} imports removed file {to}")));
                }
                if !self.imported_by.get(&to).is_some_and(|s| s.contains(&from)) {
                    out.push((
                        "graph",
                        format!("edge {from} -> {to} missing from the reverse map"),
                    ));
                }
            }
        }
        for (&to, sources) in &self.imported_by {
            for &from in sources {
                if !self.imports.get(&from).is_some_and(|s| s.contains(&to)) {
                    out.push((
                        "graph",
                        format!("reverse edge {from} -> {to} has no forward edge"),
                    ));
                }
            }
            if self.import_counts.get(&to).copied().unwrap_or(0) as usize != sources.len() {
                out.push((
                    "graph",
                    format!(
                        "file {to} has {} importers but a cached count of {:?}",
                        sources.len(),
                        self.import_counts.get(&to)
                    ),
                ));
            }
        }
        for (&id, &count) in &self.import_counts {
            if !self.imported_by.contains_key(&id) {
                out.push((
                    "graph",
                    format!("file {id} has a cached count of {count} and no importers"),
                ));
            }
        }
        for (&id, path) in &self.id_to_path {
            if !is_live(id) {
                out.push((
                    "graph",
                    format!("removed file {id} is still registered for import resolution"),
                ));
            }
            if self.path_to_id.get(FastPath::new(path)) != Some(&id) {
                out.push((
                    "graph",
                    format!(
                        "file {id} ({}) does not resolve back to itself",
                        path.display()
                    ),
                ));
            }
        }
        if self.path_to_id.len() != self.id_to_path.len() {
            out.push((
                "graph",
                format!(
                    "{} paths registered for {} files",
                    self.path_to_id.len(),
                    self.id_to_path.len()
                ),
            ));
        }
    }

    /// Canonical path a file id is registered under.
    pub fn path_of(&self, file_id: u32) -> Option<&Path> {
        self.id_to_path.get(&file_id).map(|p| &**p)
    }

    /// Ids of every registered file.
    pub fn file_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.id_to_path.keys().copied()
    }

    /// Is the edge `from -> to` a Rust parent module reaching one of its own
    /// child modules (`mod foo;`, `use self::foo`)? That is containment, not
    /// a dependency between peers, and it would put every parent and child
    /// in an import cycle, so graph views treat it separately.
    pub fn is_containment(&self, from: u32, to: u32) -> bool {
        let (Some(from), Some(to)) = (self.path_of(from), self.path_of(to)) else {
            return false;
        };
        let is_rs = |p: &Path| p.extension().is_some_and(|e| e == "rs");
        if !is_rs(from) || !is_rs(to) {
            return false;
        }
        // A binary's `main.rs` next to a `lib.rs` reaches those files
        // through `use my_crate::…`: they are the library's modules, not its
        // children.
        if from.file_name().is_some_and(|n| n == "main.rs")
            && from.parent().is_some_and(|d| {
                self.path_to_id
                    .contains_key(FastPath::new(d.join("lib.rs").as_path()))
            })
        {
            return false;
        }
        let Some(dir) = Self::rust_module_dir(from) else {
            return false;
        };
        let child_parent = if to.file_name().is_some_and(|n| n == "mod.rs") {
            to.parent().and_then(Path::parent)
        } else {
            to.parent()
        };
        child_parent == Some(dir.as_path())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(files: &[(&str, &str)]) -> (tempfile::TempDir, DependencyIndex) {
        let temp = tempfile::TempDir::new().unwrap();
        let mut idx = DependencyIndex::new();
        for (i, (rel, body)) in files.iter().enumerate() {
            let p = temp.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, body).unwrap();
            idx.register_file(i as u32, &p);
        }
        (temp, idx)
    }

    fn id_of(temp: &tempfile::TempDir, idx: &DependencyIndex, rel: &str) -> Option<u32> {
        idx.get_file_id(&temp.path().join(rel).canonicalize().unwrap())
    }

    /// Registering a load's files in one batch leaves the same tables as
    /// registering them one at a time.
    #[test]
    fn test_batch_registration_matches_one_at_a_time() {
        let paths: Vec<Arc<Path>> = [
            "/r/a/x.rs",
            "/r/a/y.rs",
            "/r/a/b/z.rs",
            "/r/c/x.rs",
            "/r/top.py",
            "/other/Cargo.toml",
            // A folder seen again after others (files are counted per run
            // of one folder).
            "/r/a/w.rs",
        ]
        .iter()
        .map(|p| Arc::from(Path::new(p)))
        .collect();
        let mut one = DependencyIndex::new();
        for (i, p) in paths.iter().enumerate() {
            one.register_canonical_file(i as u32, p.clone());
        }
        let mut batch = DependencyIndex::new();
        batch
            .register_canonical_files(paths.iter().enumerate().map(|(i, p)| (i as u32, p.clone())));
        let sorted = |m: &FxHashMap<FastPathBuf, u32>| {
            let mut v: Vec<_> = m.iter().map(|(k, v)| (k.0.clone(), *v)).collect();
            v.sort();
            v
        };
        assert_eq!(sorted(&batch.files_below), sorted(&one.files_below));
        assert_eq!(sorted(&batch.files_per_dir), sorted(&one.files_per_dir));
        assert_eq!(batch.files_below[FastPath::new(Path::new("/r"))], 6);
        assert_eq!(batch.files_below[FastPath::new(Path::new("/r/a"))], 4);
        assert_eq!(batch.files_per_dir[FastPath::new(Path::new("/r/a"))], 3);
        // Registering a file again under the same id and path counts nothing.
        batch.register_canonical_files([(0, paths[0].clone())]);
        assert_eq!(sorted(&batch.files_below), sorted(&one.files_below));
        for (i, p) in paths.iter().enumerate() {
            assert_eq!(batch.get_file_id(p), Some(i as u32));
        }
        assert_eq!(
            batch.filename_to_paths["x.rs"],
            one.filename_to_paths["x.rs"]
        );
        // Removing a batch-registered file undoes its counts.
        batch.unregister_path_lookups(2);
        one.unregister_path_lookups(2);
        assert_eq!(sorted(&batch.files_below), sorted(&one.files_below));
    }

    /// Roadmap 2.5: Rust `use crate::…`, `super::`, `self::` and `mod foo;`
    /// resolve against the crate root / module directory; `foo/mod.rs` is
    /// tried; external crates resolve to nothing.
    #[test]
    fn test_resolve_rust_module_paths() {
        let (temp, idx) = setup(&[
            ("Cargo.toml", "[package]\n"),
            ("src/main.rs", "mod net; mod util;\n"),
            ("src/util.rs", ""),
            ("src/net/mod.rs", "mod tcp;\n"),
            (
                "src/net/tcp.rs",
                "use super::udp; use crate::util::helper;\n",
            ),
            ("src/net/udp.rs", ""),
            ("other/util.rs", "// decoy with the same name\n"),
        ]);
        let f = |rel: &str| temp.path().join(rel);
        let r = |from: &str, imp: &str| {
            idx.resolve_import_path(&f(from), imp)
                .and_then(|p| idx.get_file_id(&p))
        };
        assert_eq!(r("src/main.rs", "util"), id_of(&temp, &idx, "src/util.rs"));
        assert_eq!(
            r("src/main.rs", "net"),
            id_of(&temp, &idx, "src/net/mod.rs")
        );
        assert_eq!(
            r("src/net/mod.rs", "tcp"),
            id_of(&temp, &idx, "src/net/tcp.rs")
        );
        assert_eq!(
            r("src/net/tcp.rs", "super::udp"),
            id_of(&temp, &idx, "src/net/udp.rs")
        );
        assert_eq!(
            r("src/net/tcp.rs", "crate::util::helper"),
            id_of(&temp, &idx, "src/util.rs"),
            "crate:: path with a trailing symbol segment"
        );
        assert_eq!(
            r("src/net/tcp.rs", "crate::net::{tcp, udp}"),
            id_of(&temp, &idx, "src/net/mod.rs")
        );
        assert_eq!(
            r("src/net/tcp.rs", "serde::Deserialize"),
            None,
            "external crate"
        );
        assert_eq!(r("src/net/tcp.rs", "std::collections::HashMap"), None);
        // The decoy `other/util.rs` must never be picked for `mod util;`.
        assert_ne!(
            r("src/main.rs", "util"),
            id_of(&temp, &idx, "other/util.rs")
        );
    }

    /// `use my_crate::…` from the crate's own `main.rs`, bins and `tests/`
    /// resolves into the library; a sibling module of the same name still
    /// wins, and a crate whose manifest is not indexed resolves nothing.
    #[test]
    fn test_resolve_rust_crate_name_imports() {
        let (temp, idx) = setup(&[
            ("Cargo.toml", "[package]\nname = \"my-crate\"\n"),
            ("src/lib.rs", "pub mod net;\n"),
            ("src/net/mod.rs", "pub mod tcp;\n"),
            ("src/net/tcp.rs", ""),
            ("src/main.rs", "use my_crate::net::tcp::Conn;\n"),
            ("src/bin/tool.rs", "use my_crate::{net, Config};\n"),
            ("tests/it.rs", "use my_crate;\n"),
        ]);
        let f = |rel: &str| temp.path().join(rel);
        let r = |from: &str, imp: &str| {
            idx.resolve_import_path(&f(from), imp)
                .and_then(|p| idx.get_file_id(&p))
        };
        assert_eq!(
            r("src/main.rs", "my_crate::net::tcp::Conn"),
            id_of(&temp, &idx, "src/net/tcp.rs")
        );
        assert_eq!(
            r("src/bin/tool.rs", "my_crate::{net, Config}"),
            id_of(&temp, &idx, "src/lib.rs")
        );
        assert_eq!(
            r("tests/it.rs", "my_crate"),
            id_of(&temp, &idx, "src/lib.rs")
        );
        assert_eq!(r("tests/it.rs", "other_crate::x"), None);
    }

    /// Roadmap 2.5: Python relative imports walk parent packages, dotted
    /// Absolute imports resolve the way Python 3 does (checked against
    /// grimp on Django by examples/graph_oracle.rs): a package directory is
    /// never a sys.path root, so a stdlib name is not a sibling module; the
    /// root where most of the dotted name exists wins; `src/` layouts work;
    /// `from . import name` of a non-module is the package itself.
    #[test]
    fn test_resolve_python_like_python() {
        let (temp, idx) = setup(&[
            ("django/__init__.py", ""),
            ("django/core/__init__.py", ""),
            ("django/core/exceptions.py", ""),
            ("django/template/__init__.py", ""),
            ("django/template/backends/__init__.py", ""),
            ("django/template/backends/django.py", ""),
            ("django/template/backends/dummy.py", ""),
            ("django/db/fields/__init__.py", ""),
            ("django/db/fields/json.py", ""),
            ("django/db/fields/composite.py", ""),
            ("src/lib/__init__.py", ""),
            ("src/lib/util.py", ""),
            ("tests/test_lib.py", ""),
        ]);
        let f = |rel: &str| temp.path().join(rel);
        let r = |from: &str, imp: &str| {
            idx.resolve_import_path(&f(from), imp)
                .and_then(|p| idx.get_file_id(&p))
        };
        let dummy = "django/template/backends/dummy.py";
        assert_eq!(
            r(dummy, "django.core.exceptions"),
            id_of(&temp, &idx, "django/core/exceptions.py")
        );
        assert_eq!(
            r(dummy, "django.template.Origin"),
            id_of(&temp, &idx, "django/template/__init__.py")
        );
        assert_eq!(r("django/db/fields/composite.py", "json"), None);
        assert_eq!(
            r("django/db/fields/composite.py", ".json"),
            id_of(&temp, &idx, "django/db/fields/json.py")
        );
        assert_eq!(
            r("django/db/fields/composite.py", ".Field"),
            id_of(&temp, &idx, "django/db/fields/__init__.py")
        );
        assert_eq!(
            r("tests/test_lib.py", "lib.util"),
            id_of(&temp, &idx, "src/lib/util.py")
        );
        // A module that does not exist is a broken import, not an import
        // of the package above it (`from .missing import x` fails).
        assert_eq!(r("django/db/fields/composite.py", ".missing.thing"), None);
        assert_eq!(r(dummy, "django.missing.sub.thing"), None);
        assert_eq!(
            r(dummy, "django.missing"),
            id_of(&temp, &idx, "django/__init__.py"),
            "`from django import missing` may name something in the package"
        );
    }

    /// An absolute import resolves however deep the importing file sits:
    /// the package root may be many package folders above it.
    #[test]
    fn test_resolve_python_deep_package() {
        let dirs = ["top", "a", "b", "c", "d", "e", "f", "g", "h", "i", "j"];
        let mut files = vec![("top/m.py".to_string(), "")];
        for n in 1..=dirs.len() {
            files.push((format!("{}/__init__.py", dirs[..n].join("/")), ""));
        }
        let deep = format!("{}/deep.py", dirs.join("/"));
        files.push((deep.clone(), ""));
        let refs: Vec<(&str, &str)> = files.iter().map(|(p, c)| (p.as_str(), *c)).collect();
        let (temp, idx) = setup(&refs);
        let r = |imp: &str| {
            idx.resolve_import_path(&temp.path().join(&deep), imp)
                .and_then(|p| idx.get_file_id(&p))
        };
        assert_eq!(r("top.m"), id_of(&temp, &idx, "top/m.py"));
        assert_eq!(r("top.a.b"), id_of(&temp, &idx, "top/a/b/__init__.py"));
        assert_eq!(r("os.path"), None);
    }

    /// Python's search skips a root with nothing under `root/<first name>`;
    /// that answer must follow files as they come and go, and re-registering
    /// a file under another path must not leave its old folder looking full.
    #[test]
    fn test_resolve_python_follows_added_and_removed_files() {
        let (temp, mut idx) = setup(&[("app/main.py", ""), ("lib/pkg/mod.py", "")]);
        let main = temp.path().join("app/main.py");
        let lib = id_of(&temp, &idx, "lib/pkg/mod.py").unwrap();
        let r = |idx: &DependencyIndex, imp: &str| {
            idx.resolve_import_path(&main, imp)
                .and_then(|p| idx.get_file_id(&p))
        };
        assert_eq!(r(&idx, "lib.pkg.mod"), Some(lib));

        idx.remove_file(lib);
        assert_eq!(r(&idx, "lib.pkg.mod"), None);
        assert!(idx.files_below.keys().all(|d| !d.ends_with("lib")));

        let moved = temp.path().join("other/pkg/mod.py");
        std::fs::create_dir_all(moved.parent().unwrap()).unwrap();
        std::fs::write(&moved, "").unwrap();
        idx.register_file(lib, &temp.path().join("lib/pkg/mod.py"));
        idx.register_file(lib, &moved);
        assert_eq!(r(&idx, "lib.pkg.mod"), None);
        assert_eq!(r(&idx, "other.pkg.mod"), Some(lib));
    }

    /// A repository whose root folder has an `__init__.py`, run with that
    /// folder on sys.path: its top-level packages still resolve, but a
    /// stdlib name inside a package is not a sibling module, and the
    /// outermost package of an indexed repository is not a root
    /// (Django's `from http import x` is not `django/http/`).
    #[test]
    fn test_resolve_python_root_with_init() {
        let (temp, idx) = setup(&[
            ("__init__.py", ""),
            ("app/__init__.py", ""),
            ("app/models.py", ""),
            ("app/fields/__init__.py", ""),
            ("app/fields/json.py", ""),
            ("app/fields/composite.py", ""),
            ("lib/util.py", ""),
            ("README.md", ""),
            ("django/__init__.py", ""),
            ("django/http/__init__.py", ""),
            ("django/views.py", ""),
        ]);
        let r = |from: &str, imp: &str| {
            idx.resolve_import_path(&temp.path().join(from), imp)
                .and_then(|p| idx.get_file_id(&p))
        };
        let composite = "app/fields/composite.py";
        assert_eq!(
            r(composite, "app.models"),
            id_of(&temp, &idx, "app/models.py")
        );
        assert_eq!(r(composite, "lib.util"), id_of(&temp, &idx, "lib/util.py"));
        assert_eq!(r(composite, "json"), None);
        assert_eq!(r(composite, "os.path"), None);
        // Without the root `__init__.py`, the outermost package `django/`
        // sits in a folder holding indexed files, so it is not a root.
        let mut idx = idx;
        idx.remove_file(id_of(&temp, &idx, "__init__.py").unwrap());
        let r = |from: &str, imp: &str| {
            idx.resolve_import_path(&temp.path().join(from), imp)
                .and_then(|p| idx.get_file_id(&p))
        };
        assert_eq!(r("django/views.py", "http.HTTPStatus"), None);
        assert_eq!(
            r("django/views.py", "django.http"),
            id_of(&temp, &idx, "django/http/__init__.py")
        );
    }

    /// imports are directories, packages resolve to `__init__.py`, and
    /// stdlib names resolve to nothing.
    #[test]
    fn test_resolve_python_imports() {
        let (temp, idx) = setup(&[
            ("pkg/__init__.py", ""),
            ("pkg/core.py", ""),
            ("pkg/sub/__init__.py", ""),
            (
                "pkg/sub/leaf.py",
                "from ..core import x; from . import sibling; import pkg.core\n",
            ),
            ("pkg/sub/sibling.py", ""),
            (
                "scripts/run.py",
                "import pkg.sub.leaf; from pkg import core\n",
            ),
        ]);
        let f = |rel: &str| temp.path().join(rel);
        let r = |from: &str, imp: &str| {
            idx.resolve_import_path(&f(from), imp)
                .and_then(|p| idx.get_file_id(&p))
        };
        assert_eq!(
            r("pkg/sub/leaf.py", "..core"),
            id_of(&temp, &idx, "pkg/core.py")
        );
        assert_eq!(
            r("pkg/sub/leaf.py", ".sibling"),
            id_of(&temp, &idx, "pkg/sub/sibling.py")
        );
        assert_eq!(
            r("pkg/sub/leaf.py", "."),
            id_of(&temp, &idx, "pkg/sub/__init__.py")
        );
        assert_eq!(
            r("pkg/sub/leaf.py", "pkg.core"),
            id_of(&temp, &idx, "pkg/core.py")
        );
        assert_eq!(
            r("scripts/run.py", "pkg.sub.leaf"),
            id_of(&temp, &idx, "pkg/sub/leaf.py")
        );
        assert_eq!(
            r("scripts/run.py", "pkg.sub"),
            id_of(&temp, &idx, "pkg/sub/__init__.py")
        );
        assert_eq!(
            r("scripts/run.py", "pkg"),
            id_of(&temp, &idx, "pkg/__init__.py")
        );
        assert_eq!(r("scripts/run.py", "os"), None, "stdlib");
        assert_eq!(r("scripts/run.py", "os.path"), None);
    }

    /// Roadmap 2.5: JS/TS relative imports probe extensions, `.js` -> `.ts`,
    /// and `index.*`; `@/` aliases resolve against the package root; bare
    /// package names never bind to a same-named local file.
    #[test]
    fn test_resolve_js_imports() {
        let (temp, idx) = setup(&[
            ("package.json", "{}"),
            ("src/app.tsx", ""),
            ("src/util/index.ts", ""),
            ("src/util/merge.ts", ""),
            ("src/lib/helpers.ts", ""),
            ("src/components/Button.tsx", ""),
            ("src/esm/index.mts", ""),
            ("src/legacy.cts", ""),
        ]);
        let f = |rel: &str| temp.path().join(rel);
        let r = |from: &str, imp: &str| {
            idx.resolve_import_path(&f(from), imp)
                .and_then(|p| idx.get_file_id(&p))
        };
        assert_eq!(
            r("src/app.tsx", "./util"),
            id_of(&temp, &idx, "src/util/index.ts")
        );
        assert_eq!(
            r("src/app.tsx", "./util/merge"),
            id_of(&temp, &idx, "src/util/merge.ts")
        );
        assert_eq!(
            r("src/app.tsx", "./lib/helpers.js"),
            id_of(&temp, &idx, "src/lib/helpers.ts")
        );
        assert_eq!(
            r("src/app.tsx", "./esm"),
            id_of(&temp, &idx, "src/esm/index.mts")
        );
        assert_eq!(
            r("src/app.tsx", "./legacy.cjs"),
            id_of(&temp, &idx, "src/legacy.cts")
        );
        assert_eq!(
            r("src/app.tsx", "./components/Button.jsx"),
            id_of(&temp, &idx, "src/components/Button.tsx")
        );
        assert_eq!(
            r("src/components/Button.tsx", "../lib/helpers"),
            id_of(&temp, &idx, "src/lib/helpers.ts")
        );
        assert_eq!(
            r("src/app.tsx", "@/components/Button"),
            id_of(&temp, &idx, "src/components/Button.tsx")
        );
        assert_eq!(r("src/app.tsx", "react"), None, "bare package");
        assert_eq!(
            r("src/app.tsx", "lodash/merge"),
            None,
            "must not bind to the local merge.ts"
        );
        assert_eq!(r("src/app.tsx", "./missing"), None);
    }

    /// Roadmap 6.5 finding: candidate probing must not touch the file
    /// system. `..` / `.` in a candidate are resolved lexically and a
    /// candidate that is not indexed is simply absent from the map.
    /// tsconfig `paths` (exact, wildcard, longest prefix, several targets)
    /// and `baseUrl`, inherited through a relative `extends` from a config
    /// written with comments and trailing commas (an Nx-style monorepo).
    #[test]
    fn test_resolve_js_tsconfig_paths() {
        let base = r##"{
            // shared settings
            "compilerOptions": {
                "baseUrl": ".",
                "paths": {
                    "@acme/shared": ["libs/shared/src/index.ts"],
                    "@acme/ui/*": ["libs/ui/src/*"],
                    "@acme/ui/icons/*": ["libs/icons/src/*"],
                    "@/*": ["apps/web/app/*"],
                    "#gen/*": ["missing/*", "libs/gen/*"], /* fallback */
                },
            },
        }"##;
        let (temp, idx) = setup(&[
            ("tsconfig.base.json", base),
            (
                "apps/web/tsconfig.json",
                r#"{ "extends": "../../tsconfig.base", "include": ["src"], }"#,
            ),
            ("apps/web/src/main.ts", ""),
            ("apps/web/src/components/Button.tsx", ""),
            ("apps/web/app/routes.ts", ""),
            ("libs/shared/src/index.ts", ""),
            ("libs/ui/src/card.tsx", ""),
            ("libs/icons/src/star.ts", ""),
            ("libs/gen/api.ts", ""),
            ("libs/ui/src/plain.ts", ""),
            (
                "libs/ui/tsconfig.json",
                r#"{"compilerOptions": {"baseUrl": "src"}}"#,
            ),
        ]);
        let from = |rel: &str| temp.path().join(rel).canonicalize().unwrap();
        let r = |file: &str, spec: &str| {
            idx.resolve_import_path(&from(file), spec)
                .and_then(|p| idx.get_file_id(&p))
        };
        let main = "apps/web/src/main.ts";
        assert_eq!(
            r(main, "@acme/shared"),
            id_of(&temp, &idx, "libs/shared/src/index.ts")
        );
        assert_eq!(
            r(main, "@acme/ui/card"),
            id_of(&temp, &idx, "libs/ui/src/card.tsx")
        );
        assert_eq!(
            r(main, "@acme/ui/icons/star"),
            id_of(&temp, &idx, "libs/icons/src/star.ts"),
            "longest prefix wins"
        );
        assert_eq!(
            r(main, "@/routes"),
            id_of(&temp, &idx, "apps/web/app/routes.ts"),
            "`paths` beats the @/ -> src/ guess"
        );
        assert_eq!(r(main, "#gen/api"), id_of(&temp, &idx, "libs/gen/api.ts"));
        assert_eq!(
            r(main, "apps/web/src/components/Button"),
            id_of(&temp, &idx, "apps/web/src/components/Button.tsx"),
            "baseUrl"
        );
        assert_eq!(r(main, "react"), None, "bare package");
        assert_eq!(r(main, "@acme/missing"), None);
        // A package's own tsconfig (no extends) applies to its files only.
        assert_eq!(
            r("libs/ui/src/card.tsx", "plain"),
            id_of(&temp, &idx, "libs/ui/src/plain.ts")
        );
        assert_eq!(r("libs/ui/src/card.tsx", "@acme/shared"), None);
    }

    /// Workspace packages imported by their package.json `name`: declared
    /// entry points (`.js` swapped to `.ts`), `src/index` fallback, subpaths.
    #[test]
    fn test_resolve_js_workspace_packages() {
        let (temp, idx) = setup(&[
            ("package.json", r#"{"name": "root", "private": true}"#),
            (
                "packages/shared/package.json",
                r#"{"name": "@acme/shared", "main": "dist/index.js"}"#,
            ),
            ("packages/shared/src/index.ts", ""),
            ("packages/shared/src/money.ts", ""),
            (
                "packages/utils/package.json",
                r#"{"name": "utils", "exports": {".": {"types": "./lib/main.ts"}}}"#,
            ),
            ("packages/utils/lib/main.ts", ""),
            ("packages/utils/lib/strings.ts", ""),
            ("apps/web/src/main.ts", ""),
        ]);
        let from = temp
            .path()
            .join("apps/web/src/main.ts")
            .canonicalize()
            .unwrap();
        let r = |spec: &str| {
            idx.resolve_import_path(&from, spec)
                .and_then(|p| idx.get_file_id(&p))
        };
        assert_eq!(
            r("@acme/shared"),
            id_of(&temp, &idx, "packages/shared/src/index.ts")
        );
        assert_eq!(
            r("@acme/shared/money"),
            id_of(&temp, &idx, "packages/shared/src/money.ts")
        );
        assert_eq!(r("utils"), id_of(&temp, &idx, "packages/utils/lib/main.ts"));
        assert_eq!(
            r("utils/lib/strings"),
            id_of(&temp, &idx, "packages/utils/lib/strings.ts")
        );
        assert_eq!(r("@acme/other"), None);
        assert_eq!(r("react"), None);
    }

    /// With no tsconfig `baseUrl`/`paths`, the repository root (the folder
    /// holding `.git`) acts as the base for non-relative imports.
    #[test]
    fn test_resolve_js_repo_root_fallback() {
        let (temp, idx) = setup(&[
            ("web/package.json", r#"{"name": "web"}"#),
            ("web/src/main.ts", ""),
            ("components/Button.tsx", ""),
            ("lib/util/index.ts", ""),
            ("src/routes.ts", ""),
        ]);
        std::fs::create_dir(temp.path().join(".git")).unwrap();
        let from = temp.path().join("web/src/main.ts").canonicalize().unwrap();
        let r = |spec: &str| {
            idx.resolve_import_path(&from, spec)
                .and_then(|p| idx.get_file_id(&p))
        };
        assert_eq!(
            r("components/Button"),
            id_of(&temp, &idx, "components/Button.tsx")
        );
        assert_eq!(r("lib/util"), id_of(&temp, &idx, "lib/util/index.ts"));
        assert_eq!(r("react"), None, "no such file under the root");
        assert_eq!(r("lodash/merge"), None);

        // A tsconfig with `baseUrl` takes over: no repo-root guessing.
        let (temp, idx) = setup(&[
            (
                "tsconfig.json",
                r#"{"compilerOptions": {"baseUrl": "src"}}"#,
            ),
            ("src/main.ts", ""),
            ("components/Button.tsx", ""),
        ]);
        std::fs::create_dir(temp.path().join(".git")).unwrap();
        let from = temp.path().join("src/main.ts").canonicalize().unwrap();
        assert_eq!(idx.resolve_import_path(&from, "components/Button"), None);
    }

    #[test]
    fn test_strip_jsonc() {
        let text = "\u{feff}{\n  // c\n  \"a\": \"http://x/*y*/\", /* b */\n  \"b\": [1, 2,],\n  \"q\": \"\\\"//\",\n}";
        let v: serde_json::Value = serde_json::from_str(&strip_jsonc(text)).unwrap();
        assert_eq!(v["a"], "http://x/*y*/");
        assert_eq!(v["b"], serde_json::json!([1, 2]));
        assert_eq!(v["q"], "\"//");
    }

    #[test]
    fn test_normalize_lexically() {
        let n = |s: &str| normalize_lexically(Path::new(s));
        assert_eq!(n("/a/b/../c/./d.rs"), PathBuf::from("/a/c/d.rs"));
        assert_eq!(n("/a/../../b"), PathBuf::from("/b"));
        assert_eq!(n("a/./b/../c"), PathBuf::from("a/c"));
        assert_eq!(n("/a/b"), PathBuf::from("/a/b"));
    }

    #[test]
    fn test_relative_candidates_resolve_without_disk_probing() {
        let (temp, idx) = setup(&[
            ("src/util.ts", ""),
            ("src/x/y.ts", ""),
            ("pkg/__init__.py", ""),
            ("pkg/sub/mod.py", ""),
        ]);
        let from = |rel: &str| temp.path().join(rel).canonicalize().unwrap();
        let id_of = |rel: &str| idx.get_file_id(&temp.path().join(rel).canonicalize().unwrap());
        assert_eq!(
            idx.resolve_import_path(&from("src/x/y.ts"), "../util")
                .and_then(|p| idx.get_file_id(&p)),
            id_of("src/util.ts")
        );
        assert_eq!(
            idx.resolve_import_path(&from("pkg/sub/mod.py"), "..")
                .and_then(|p| idx.get_file_id(&p)),
            id_of("pkg/__init__.py")
        );
        // A candidate that would exist on disk but is not indexed resolves
        // to nothing (the file system is not consulted).
        std::fs::write(temp.path().join("src/x/z.ts"), "").unwrap();
        assert_eq!(idx.resolve_import_path(&from("src/x/y.ts"), "./z"), None);
    }

    /// The importing path may reach the file through a symlink (macOS temp
    /// dirs live under /var -> /private/var; Windows canonical paths carry
    /// the verbatim prefix). Resolution must still find the canonical keys.
    #[cfg(unix)]
    #[test]
    fn test_resolves_from_non_canonical_importing_path() {
        let (temp, idx) = setup(&[("src/util.ts", ""), ("src/x/y.ts", "")]);
        let link = temp.path().with_file_name(format!(
            "{}-link",
            temp.path().file_name().unwrap().to_string_lossy()
        ));
        std::os::unix::fs::symlink(temp.path(), &link).unwrap();
        let via_link = link.join("src/x/y.ts");
        assert_ne!(via_link.canonicalize().unwrap(), via_link);
        let hit = idx.resolve_import_path(&via_link, "../util");
        let _ = std::fs::remove_file(&link);
        assert_eq!(
            hit.and_then(|p| idx.get_file_id(&p)),
            idx.get_file_id(&temp.path().join("src/util.ts").canonicalize().unwrap())
        );
    }

    /// Roadmap 1.11: re-registering an id (watcher update path) must not
    /// accumulate duplicate filename entries, and removal must prune every
    /// lookup so the path cannot resolve afterwards.
    #[test]
    fn test_reregister_and_remove_keep_lookups_bounded() {
        let temp = tempfile::TempDir::new().unwrap();
        let a = temp.path().join("util.py");
        let b = temp.path().join("main.py");
        std::fs::write(&a, "x = 1\n").unwrap();
        std::fs::write(&b, "import util\n").unwrap();

        let mut idx = DependencyIndex::new();
        idx.register_file(1, &b);
        for _ in 0..1000 {
            idx.register_file(0, &a);
        }
        assert_eq!(idx.filename_to_paths["util.py"].len(), 1);
        assert_eq!(idx.path_to_id.len(), 2);

        // Resolvable while present ...
        assert_eq!(idx.add_import_from_path(1, &b, "util"), Some(0));
        assert_eq!(idx.get_import_count(0), 1);

        // ... and fully gone after removal.
        idx.remove_file(0);
        assert!(!idx.filename_to_paths.contains_key("util.py"));
        assert_eq!(idx.path_to_id.len(), 1);
        assert_eq!(idx.get_import_count(0), 0);
        assert_eq!(idx.add_import_from_path(1, &b, "util"), None);
    }

    #[test]
    fn test_add_import() {
        let mut index = DependencyIndex::new();
        index.add_import(1, 2);
        index.add_import(3, 2);
        index.add_import(4, 2);

        assert_eq!(index.get_import_count(2), 3);
        assert_eq!(index.get_dependents(2).len(), 3);
        assert_eq!(index.get_dependencies(1), vec![2]);
    }

    #[test]
    fn test_bidirectional() {
        let mut index = DependencyIndex::new();
        index.add_import(1, 2);

        assert!(index.get_dependencies(1).contains(&2));
        assert!(index.get_dependents(2).contains(&1));
    }

    #[test]
    fn test_python_resolve_worker_cache_matches_uncached() {
        let (temp, idx) = setup(&[
            ("pkg/__init__.py", ""),
            ("pkg/mod_a.py", ""),
            ("pkg/mod_b.py", ""),
            ("pkg/sub/__init__.py", ""),
            ("pkg/sub/deep_a.py", ""),
            ("pkg/sub/deep_b.py", ""),
            ("other/helper.py", ""),
        ]);
        let hints = idx.py_resolve_batch_hints();
        let mut cache = PyResolveWorkerCache::default();

        let queries = [
            ("pkg/mod_a.py", ".mod_b"),
            ("pkg/mod_a.py", "pkg.sub.deep_a"),
            ("pkg/mod_a.py", "nonexistent.mod"),
            // Same directory -> cache hit on PythonDirContext
            ("pkg/mod_b.py", ".mod_a"),
            ("pkg/mod_b.py", "pkg.sub.deep_b"),
            ("pkg/mod_b.py", "other.helper"),
            // Nested package directory -> cache switch + subsequent hit
            ("pkg/sub/deep_a.py", "..mod_a"),
            ("pkg/sub/deep_a.py", ".deep_b"),
            ("pkg/sub/deep_b.py", "..mod_b"),
            ("pkg/sub/deep_b.py", "pkg.mod_a"),
            ("pkg/sub/deep_b.py", "os.path"),
            // Back to top-level directory
            ("pkg/mod_a.py", "pkg.sub"),
        ];
        for (from, imp) in queries {
            let from_path = temp.path().join(from);
            let expected = idx.resolve_import_to_id(&from_path, imp);
            let got =
                idx.resolve_import_to_id_cached(&from_path, imp, hints.as_ref(), Some(&mut cache));
            assert_eq!(
                got, expected,
                "cached Python resolve mismatch for {from} -> {imp}"
            );
        }
    }
}
