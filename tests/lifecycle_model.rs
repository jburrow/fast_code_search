//! Model-based test of the index lifecycle.
//!
//! proptest generates sequences of operations: file writes, appends,
//! truncations, deletes, renames, directory renames and deletes, ignore-file
//! edits, files turning binary or too large, changes whose events are lost
//! (followed by the rescan the watcher does when events are lost), saves,
//! restarts and crashes; and, in a branch layout (`[indexer.branches]`),
//! branch folders added, removed and renamed, files written into and
//! deleted from them, and the base root replaced wholesale. Each runs
//! against a real directory and the real
//! engine: changes go through the watcher's own `apply_burst` (planning,
//! parsing, installing), restarts through the background indexer's load and
//! reconcile. Alongside, a deliberately naive model (a map from path to
//! bytes, a hand-written ignore matcher, a line-by-line substring search)
//! says what the index should hold.
//!
//! After every operation:
//! - the indexed file set equals the model's;
//! - every word's hits, read through `SearchEngine::run` page by page,
//!   equal the model's, with no hit repeated and each file's hits together
//!   (rank order: files by best hit, a file's hits side by side);
//! - for every branch folder, `branch:NAME`, `changed:NAME` and
//!   `-changed:NAME` (and the glob `feat-*`) return the model's hits for
//!   the files the branches guide says each view covers;
//! - `check_invariants` is clean and every file's content check is current.
//!
//! A failure is shrunk to the shortest sequence that still fails. Replay a
//! run with `PROPTEST_CASES` / the seed proptest prints; run more cases
//! with `PROPTEST_CASES=2000 cargo test --release --test lifecycle_model`.

use fast_code_search::config::{BranchesConfig, IndexerConfig};
use fast_code_search::search::request::{SearchMode, SearchRequest};
use fast_code_search::search::{
    create_progress_broadcaster, run_background_indexer, watch_loop, BackgroundIndexerConfig,
    FileChange, FileCheck, IndexingProgress, SearchEngine, SearchSettings,
};
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};

/// The words files are made of; each is searched for after every step.
const WORDS: [&str; 8] = [
    "amber", "basalt", "cobalt", "dune", "ember", "fjord", "garnet", "harbor",
];
/// Folders operations pick from ("" is the root).
const DIRS: [&str; 4] = ["", "pkg", "pkg/sub", "web"];
/// File names operations pick from.
const NAMES: [&str; 6] = ["a.py", "b.py", "c.py", "notes.txt", "d.ts", "bin.py"];
/// Ignore files and the patterns they may hold.
const IGNORE_FILES: [&str; 3] = [".gitignore", ".ignore", ".rgignore"];
const PATTERNS: [&str; 4] = ["*.txt", "b*.py", "sub/", "c.py"];
/// The size cap the tests index with, so "too large" is cheap to reach.
const MAX_FILE_SIZE: u64 = 4096;
/// Branch folder names operations pick from.
const BRANCHES: [&str; 3] = ["feat-1", "feat-2", "rel-1"];
/// Words searched with branch filters after every step (a subset of
/// [`WORDS`], to keep the step cheap).
const BRANCH_WORDS: [&str; 3] = ["amber", "dune", "harbor"];

/// Path `i` a branch can hold: the base paths, before any folder rename
/// (a branch holds whole files at the base's paths, or new ones).
fn branch_path(i: usize) -> String {
    join(DIRS[i / NAMES.len()], NAMES[i % NAMES.len()])
}

#[derive(Debug, Clone)]
enum Op {
    /// Write a file: one line per entry, each a few words.
    Write {
        file: usize,
        lines: Vec<Vec<usize>>,
    },
    Append {
        file: usize,
        word: usize,
    },
    Truncate {
        file: usize,
    },
    Delete {
        file: usize,
    },
    Rename {
        from: usize,
        to: usize,
    },
    /// Rename a folder (not the root) to `<name>_moved`, or back.
    RenameDir {
        dir: usize,
    },
    DeleteDir {
        dir: usize,
    },
    /// Write an ignore file with one pattern, or delete it (`None`).
    Ignore {
        dir: usize,
        kind: usize,
        pattern: Option<usize>,
    },
    /// Overwrite a file with NUL bytes.
    Binary {
        file: usize,
    },
    /// Grow a file past the size cap.
    Oversize {
        file: usize,
    },
    /// Do `op` without telling the index, then rescan the root, as the
    /// watcher does when the OS reports lost events.
    Lost(Box<Op>),
    Save,
    /// Save as the watcher does while it runs: every file keeps its id, and
    /// the engine reads its posting lists from the new file afterwards.
    Checkpoint,
    /// Save, then start again from the saved index.
    Restart,
    /// Start again from the last save (or from scratch), losing whatever
    /// happened since.
    Crash,
    /// Create a branch folder holding these files (or add them to it).
    BranchAdd {
        branch: usize,
        files: Vec<(usize, Vec<Vec<usize>>)>,
    },
    /// Write one file in a branch folder (creating the folder).
    BranchWrite {
        branch: usize,
        file: usize,
        lines: Vec<Vec<usize>>,
    },
    /// Delete one file from a branch folder (the folder stays, maybe empty).
    BranchDeleteFile {
        branch: usize,
        file: usize,
    },
    /// Delete a whole branch folder.
    BranchRemove {
        branch: usize,
    },
    /// Rename a branch folder to another name, if that one is free.
    BranchRename {
        from: usize,
        to: usize,
    },
    /// Replace the base root: move it away, write a new one holding the
    /// same files each with one more line (`word`), delete the old one.
    ReplaceRoot {
        word: usize,
    },
}

fn file_op() -> impl Strategy<Value = Op> {
    let file = 0..DIRS.len() * NAMES.len();
    let line = prop::collection::vec(0..WORDS.len(), 1..4);
    prop_oneof![
        6 => (file.clone(), prop::collection::vec(line, 1..5))
            .prop_map(|(file, lines)| Op::Write { file, lines }),
        2 => (file.clone(), 0..WORDS.len()).prop_map(|(file, word)| Op::Append { file, word }),
        1 => file.clone().prop_map(|file| Op::Truncate { file }),
        2 => file.clone().prop_map(|file| Op::Delete { file }),
        2 => (file.clone(), file.clone()).prop_map(|(from, to)| Op::Rename { from, to }),
        1 => (1..DIRS.len()).prop_map(|dir| Op::RenameDir { dir }),
        1 => (1..DIRS.len()).prop_map(|dir| Op::DeleteDir { dir }),
        2 => (0..DIRS.len(), 0..IGNORE_FILES.len(), prop::option::of(0..PATTERNS.len()))
            .prop_map(|(dir, kind, pattern)| Op::Ignore { dir, kind, pattern }),
        1 => file.clone().prop_map(|file| Op::Binary { file }),
        1 => file.prop_map(|file| Op::Oversize { file }),
    ]
}

fn lines() -> impl Strategy<Value = Vec<Vec<usize>>> {
    prop::collection::vec(prop::collection::vec(0..WORDS.len(), 1..4), 1..4)
}

fn branch_op() -> impl Strategy<Value = Op> {
    let branch = 0..BRANCHES.len();
    let file = 0..DIRS.len() * NAMES.len();
    prop_oneof![
        3 => (branch.clone(), prop::collection::vec((file.clone(), lines()), 0..4))
            .prop_map(|(branch, files)| Op::BranchAdd { branch, files }),
        4 => (branch.clone(), file.clone(), lines())
            .prop_map(|(branch, file, lines)| Op::BranchWrite { branch, file, lines }),
        2 => (branch.clone(), file).prop_map(|(branch, file)| Op::BranchDeleteFile { branch, file }),
        2 => branch.clone().prop_map(|branch| Op::BranchRemove { branch }),
        2 => (branch.clone(), branch).prop_map(|(from, to)| Op::BranchRename { from, to }),
        1 => (0..WORDS.len()).prop_map(|word| Op::ReplaceRoot { word }),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        20 => file_op(),
        6 => branch_op(),
        3 => file_op().prop_map(|o| Op::Lost(Box::new(o))),
        1 => Just(Op::Save),
        2 => Just(Op::Checkpoint),
        1 => Just(Op::Restart),
        1 => Just(Op::Crash),
    ]
}

/// The naive model: what is on disk, and what the index should make of it.
#[derive(Default, Debug)]
struct Model {
    /// Relative path -> content.
    files: BTreeMap<String, Vec<u8>>,
    /// Folders (from [`DIRS`]) renamed to `<name>_moved`.
    moved: BTreeSet<&'static str>,
    /// Branch folder -> path inside it -> content. A folder can be empty.
    branches: BTreeMap<String, BTreeMap<String, Vec<u8>>>,
}

impl Model {
    /// Where folder `i` of [`DIRS`] is now, after its own renames and its
    /// parents'.
    fn dir(&self, i: usize) -> String {
        let d = DIRS[i];
        if d.is_empty() {
            return String::new();
        }
        let (parent, leaf) = split(d);
        let parent = DIRS
            .iter()
            .position(|p| *p == parent)
            .map(|p| self.dir(p))
            .unwrap_or_default();
        if self.moved.contains(d) {
            join(&parent, &format!("{leaf}_moved"))
        } else {
            join(&parent, leaf)
        }
    }

    fn file(&self, i: usize) -> String {
        join(&self.dir(i / NAMES.len()), NAMES[i % NAMES.len()])
    }

    /// Is `path` ignored by an ignore file in a folder above it? Only the
    /// patterns in [`PATTERNS`] occur: a basename glob, or a folder name.
    fn ignored(&self, path: &str) -> bool {
        self.files.iter().any(|(ignore, content)| {
            let (dir, name) = split(ignore);
            if !IGNORE_FILES.contains(&name) {
                return false;
            }
            let Some(rest) = strip_dir(path, dir) else {
                return false;
            };
            let parts: Vec<&str> = rest.split('/').collect();
            let (folders, base) = parts.split_at(parts.len() - 1);
            String::from_utf8_lossy(content)
                .lines()
                .any(|p| match p.trim() {
                    "*.txt" => base[0].ends_with(".txt"),
                    "b*.py" => base[0].starts_with('b') && base[0].ends_with(".py"),
                    "c.py" => base[0] == "c.py",
                    "sub/" => folders.contains(&"sub"),
                    _ => false,
                })
        })
    }

    /// The files the index should hold.
    fn indexed(&self) -> BTreeSet<String> {
        self.files
            .iter()
            .filter(|(path, content)| {
                content.len() as u64 <= MAX_FILE_SIZE
                    && !content.contains(&0)
                    && !self.ignored(path)
            })
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// Every (file, line) holding `word`, in indexed files.
    fn hits(&self, word: &str) -> BTreeSet<(String, usize)> {
        let mut out = BTreeSet::new();
        for path in &self.indexed() {
            add_hits(&mut out, path, &self.files[path], word);
        }
        out
    }

    /// The branches a name or a `prefix*` glob matches.
    fn matching(&self, pattern: &str) -> Vec<&str> {
        self.branches
            .keys()
            .map(String::as_str)
            .filter(|b| match pattern.strip_suffix('*') {
                Some(prefix) => b.starts_with(prefix),
                None => *b == pattern,
            })
            .collect()
    }

    /// The hits a branch view should return, as displayed (`tree/...` for
    /// base files, `branches/NAME/...` for branch files), following the
    /// branches guide: `branch:X` is X's files plus the base's files at
    /// every path X does not hold; `changed:X` is X's files; `-changed:X`
    /// is the base and every other branch's files. `None` when the name
    /// matches no branch (the search is an error).
    fn view_hits(&self, word: &str, filter: &str, name: &str) -> Option<BTreeSet<(String, usize)>> {
        let matched = self.matching(name);
        if matched.is_empty() {
            return None;
        }
        let base = self.indexed();
        let mut out = BTreeSet::new();
        let add_base = |out: &mut BTreeSet<(String, usize)>,
                        skip: Option<&BTreeMap<String, Vec<u8>>>| {
            for path in &base {
                if skip.is_some_and(|s| s.contains_key(path)) {
                    continue;
                }
                add_hits(out, &format!("tree/{path}"), &self.files[path], word);
            }
        };
        let add_branch = |out: &mut BTreeSet<(String, usize)>, b: &str| {
            for (path, content) in &self.branches[b] {
                add_hits(out, &format!("branches/{b}/{path}"), content, word);
            }
        };
        match filter {
            "branch" => {
                for b in &matched {
                    add_branch(&mut out, b);
                    add_base(&mut out, Some(&self.branches[*b]));
                }
            }
            "changed" => matched.iter().for_each(|b| add_branch(&mut out, b)),
            "-changed" => {
                add_base(&mut out, None);
                for b in self.branches.keys() {
                    if !matched.contains(&b.as_str()) {
                        add_branch(&mut out, b);
                    }
                }
            }
            _ => unreachable!(),
        }
        Some(out)
    }
}

/// Add each (`shown`, line) of `content` that holds `word`.
fn add_hits(out: &mut BTreeSet<(String, usize)>, shown: &str, content: &[u8], word: &str) {
    let text = String::from_utf8_lossy(content);
    for (i, line) in text.split('\n').enumerate() {
        if line.contains(word) {
            out.insert((shown.to_string(), i + 1));
        }
    }
}

/// The lines of a written file.
fn text_of(lines: &[Vec<usize>]) -> Vec<u8> {
    lines
        .iter()
        .map(|l| l.iter().map(|&w| WORDS[w]).collect::<Vec<_>>().join(" ") + "\n")
        .collect::<String>()
        .into_bytes()
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// `path` relative to folder `dir` ("" is the root), if it is under it.
fn strip_dir<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    if dir.is_empty() {
        Some(path)
    } else {
        path.strip_prefix(dir)?.strip_prefix('/')
    }
}

struct World {
    _temp: tempfile::TempDir,
    root: PathBuf,
    /// The branch root, a sibling of `root` (which is the base).
    branch_root: PathBuf,
    index_path: PathBuf,
    saved: bool,
    config: IndexerConfig,
    engine: Arc<RwLock<SearchEngine>>,
    model: Model,
}

impl World {
    fn new() -> Self {
        // Folder stamps are trusted at once, so restarts read only the
        // folders that changed (the path a real restart takes); `start`
        // waits out the file system's clock tick instead.
        fast_code_search::search::TEST_WALK_DELAY_NS
            .store(10_000_000_000, std::sync::atomic::Ordering::Relaxed);
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("tree");
        let branch_root = base.join("branches");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&branch_root).unwrap();
        let index_path = base.join("index.fcsidx");
        // Two roots, so paths are shown with the root's name (`tree/...`,
        // `branches/...`); `show_root_name = false` applies to one root.
        let mut config = IndexerConfig {
            paths: vec![root.to_string_lossy().to_string()],
            max_file_size: MAX_FILE_SIZE,
            show_root_name: false,
            watch: false,
            branches: Some(BranchesConfig {
                root: branch_root.to_string_lossy().into_owned(),
                base: Some(root.to_string_lossy().into_owned()),
                symbols: false,
                rescan_secs: 0,
            }),
            ..Default::default()
        };
        config.include_branch_roots();
        let mut world = Self {
            _temp: temp,
            root,
            branch_root,
            index_path,
            saved: false,
            config,
            engine: Arc::new(RwLock::new(SearchEngine::new())),
            model: Model::default(),
        };
        world.start(false);
        world
    }

    /// Build the index, from the saved one when `load` (load + reconcile).
    fn start(&mut self, load: bool) {
        let mut config = self.config.clone();
        if load {
            config.index_path = Some(self.index_path.to_string_lossy().to_string());
            config.save_after_build = false;
        }
        self.engine = Arc::new(RwLock::new(SearchEngine::new()));
        run_background_indexer(BackgroundIndexerConfig {
            indexer_config: config,
            engine: self.engine.clone(),
            progress: Arc::new(RwLock::new(IndexingProgress::default())),
            progress_tx: create_progress_broadcaster(),
            shutdown: Arc::new(AtomicBool::new(false)),
        });
        // A folder changed in the same clock tick as the walk would keep
        // its time (see `TEST_WALK_DELAY_NS` above).
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    fn abs(&self, rel: &str) -> PathBuf {
        if rel.is_empty() {
            self.root.clone()
        } else {
            self.root.join(rel)
        }
    }

    fn write(&mut self, rel: &str, content: Vec<u8>) {
        let path = self.abs(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &content).unwrap();
        self.model.files.insert(rel.to_string(), content);
    }

    /// Apply `op` to the disk and the model; the events a watcher would
    /// report.
    fn perform(&mut self, op: &Op) -> Vec<FileChange> {
        match op {
            Op::Write { file, lines } => {
                let rel = self.model.file(*file);
                self.write(&rel, text_of(lines));
                vec![FileChange::Modified(self.abs(&rel))]
            }
            Op::Append { file, word } => {
                let rel = self.model.file(*file);
                let mut content = self.model.files.get(&rel).cloned().unwrap_or_default();
                content.extend_from_slice(format!("{}\n", WORDS[*word]).as_bytes());
                self.write(&rel, content);
                vec![FileChange::Modified(self.abs(&rel))]
            }
            Op::Truncate { file } => {
                let rel = self.model.file(*file);
                if !self.model.files.contains_key(&rel) {
                    return Vec::new();
                }
                self.write(&rel, Vec::new());
                vec![FileChange::Modified(self.abs(&rel))]
            }
            Op::Binary { file } => {
                let rel = self.model.file(*file);
                self.write(&rel, vec![0u8, 1, 2, 0, b'a', b'm', b'b', b'e', b'r']);
                vec![FileChange::Modified(self.abs(&rel))]
            }
            Op::Oversize { file } => {
                let rel = self.model.file(*file);
                let line = "amber basalt cobalt\n";
                let text = line.repeat(MAX_FILE_SIZE as usize / line.len() + 2);
                self.write(&rel, text.into_bytes());
                vec![FileChange::Modified(self.abs(&rel))]
            }
            Op::Delete { file } => {
                let rel = self.model.file(*file);
                if self.model.files.remove(&rel).is_none() {
                    return Vec::new();
                }
                std::fs::remove_file(self.abs(&rel)).unwrap();
                vec![FileChange::Deleted(self.abs(&rel))]
            }
            Op::Rename { from, to } => {
                let (from, to) = (self.model.file(*from), self.model.file(*to));
                if from == to || !self.model.files.contains_key(&from) {
                    return Vec::new();
                }
                let content = self.model.files.remove(&from).unwrap();
                std::fs::create_dir_all(self.abs(&to).parent().unwrap()).unwrap();
                std::fs::rename(self.abs(&from), self.abs(&to)).unwrap();
                self.model.files.insert(to.clone(), content);
                vec![FileChange::Renamed {
                    from: self.abs(&from),
                    to: self.abs(&to),
                }]
            }
            Op::RenameDir { dir } => {
                let name = DIRS[*dir];
                let current = self.model.dir(*dir);
                let renamed_back = self.model.moved.contains(name);
                if renamed_back {
                    self.model.moved.remove(name);
                } else {
                    self.model.moved.insert(name);
                }
                let target = self.model.dir(*dir);
                if !self.abs(&current).is_dir() || self.abs(&target).exists() {
                    // Nothing to move (undo the bookkeeping).
                    if renamed_back {
                        self.model.moved.insert(name);
                    } else {
                        self.model.moved.remove(name);
                    }
                    return Vec::new();
                }
                std::fs::rename(self.abs(&current), self.abs(&target)).unwrap();
                let moved: Vec<(String, Vec<u8>)> = self
                    .model
                    .files
                    .iter()
                    .filter_map(|(p, c)| {
                        strip_dir(p, &current).map(|rest| (join(&target, rest), c.clone()))
                    })
                    .collect();
                self.model
                    .files
                    .retain(|p, _| strip_dir(p, &current).is_none());
                self.model.files.extend(moved);
                vec![FileChange::Renamed {
                    from: self.abs(&current),
                    to: self.abs(&target),
                }]
            }
            Op::DeleteDir { dir } => {
                let current = self.model.dir(*dir);
                let path = self.abs(&current);
                if !path.exists() {
                    return Vec::new();
                }
                std::fs::remove_dir_all(&path).unwrap();
                self.model
                    .files
                    .retain(|p, _| strip_dir(p, &current).is_none());
                vec![FileChange::Deleted(path)]
            }
            Op::Ignore { dir, kind, pattern } => {
                let rel = join(&self.model.dir(*dir), IGNORE_FILES[*kind]);
                match pattern {
                    Some(p) => {
                        self.write(&rel, format!("{}\n", PATTERNS[*p]).into_bytes());
                        vec![FileChange::Modified(self.abs(&rel))]
                    }
                    None => {
                        if self.model.files.remove(&rel).is_none() {
                            return Vec::new();
                        }
                        std::fs::remove_file(self.abs(&rel)).unwrap();
                        vec![FileChange::Deleted(self.abs(&rel))]
                    }
                }
            }
            Op::Lost(inner) => {
                self.perform(inner);
                vec![FileChange::Modified(self.root.clone())]
            }
            Op::Save => {
                let engine = self.engine.read().unwrap();
                engine
                    .save_index(&self.index_path, &self.config)
                    .expect("save");
                self.saved = true;
                Vec::new()
            }
            Op::Checkpoint => {
                let engine = self.engine.read().unwrap();
                engine
                    .checkpoint_index(&self.index_path, &self.config)
                    .expect("checkpoint");
                self.saved = true;
                Vec::new()
            }
            Op::Restart => {
                self.perform(&Op::Save);
                self.start(true);
                Vec::new()
            }
            Op::Crash => {
                let saved = self.saved;
                self.start(saved);
                Vec::new()
            }
            Op::BranchAdd { branch, files } => {
                let b = BRANCHES[*branch];
                std::fs::create_dir_all(self.branch_root.join(b)).unwrap();
                self.model.branches.entry(b.to_string()).or_default();
                for (file, lines) in files {
                    self.branch_write(b, *file, lines);
                }
                vec![FileChange::Modified(self.branch_root.clone())]
            }
            Op::BranchWrite {
                branch,
                file,
                lines,
            } => {
                let b = BRANCHES[*branch];
                self.model.branches.entry(b.to_string()).or_default();
                self.branch_write(b, *file, lines);
                vec![FileChange::Modified(self.branch_root.clone())]
            }
            Op::BranchDeleteFile { branch, file } => {
                let b = BRANCHES[*branch];
                let rel = branch_path(*file);
                let Some(files) = self.model.branches.get_mut(b) else {
                    return Vec::new();
                };
                if files.remove(&rel).is_none() {
                    return Vec::new();
                }
                std::fs::remove_file(self.branch_root.join(b).join(&rel)).unwrap();
                vec![FileChange::Modified(self.branch_root.clone())]
            }
            Op::BranchRemove { branch } => {
                let b = BRANCHES[*branch];
                if self.model.branches.remove(b).is_none() {
                    return Vec::new();
                }
                std::fs::remove_dir_all(self.branch_root.join(b)).unwrap();
                vec![FileChange::Modified(self.branch_root.clone())]
            }
            Op::BranchRename { from, to } => {
                let (from, to) = (BRANCHES[*from], BRANCHES[*to]);
                if from == to
                    || !self.model.branches.contains_key(from)
                    || self.model.branches.contains_key(to)
                {
                    return Vec::new();
                }
                std::fs::rename(self.branch_root.join(from), self.branch_root.join(to)).unwrap();
                let files = self.model.branches.remove(from).unwrap();
                self.model.branches.insert(to.to_string(), files);
                vec![FileChange::Modified(self.branch_root.clone())]
            }
            Op::ReplaceRoot { word } => {
                let old = self.root.with_extension("old");
                std::fs::rename(&self.root, &old).unwrap();
                std::fs::create_dir_all(&self.root).unwrap();
                let files = std::mem::take(&mut self.model.files);
                for (rel, mut content) in files {
                    content.extend_from_slice(format!("{}\n", WORDS[*word]).as_bytes());
                    self.write(&rel, content);
                }
                // Empty folders are not carried over (ops on a missing
                // folder do nothing).
                std::fs::remove_dir_all(&old).unwrap();
                vec![FileChange::Modified(self.root.clone())]
            }
        }
    }

    /// Write branch `b`'s copy of branch path `file` (disk and model).
    fn branch_write(&mut self, b: &str, file: usize, lines: &[Vec<usize>]) {
        let rel = branch_path(file);
        let path = self.branch_root.join(b).join(&rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let content = text_of(lines);
        std::fs::write(&path, &content).unwrap();
        self.model.branches.get_mut(b).unwrap().insert(rel, content);
    }

    fn step(&mut self, op: &Op) {
        let changes = self.perform(op);
        if !changes.is_empty() {
            watch_loop::apply_burst(&self.engine, &changes, &self.config)
                .expect("applying the changes panicked");
        }
        // The branch root is not watched: the timed rescan reconciles it
        // (the change above) and then re-reads its folder list, as the
        // watch loop does.
        if changes
            .iter()
            .any(|c| matches!(c, FileChange::Modified(p) if *p == self.branch_root))
        {
            self.engine.read().unwrap().refresh_branch_dirs();
        }
    }

    /// The index's files, relative to the root.
    fn indexed(&self) -> BTreeSet<String> {
        let engine = self.engine.read().unwrap();
        engine
            .file_ids_under(&self.root)
            .into_iter()
            .filter_map(|id| engine.get_file_path(id))
            .map(|p| base_rel(&p))
            .collect()
    }

    /// Every hit for `word` through the front ends' search path, page by
    /// page, checking the pages as it goes.
    fn hits(&self, word: &str) -> Result<BTreeSet<(String, usize)>, String> {
        Ok(self
            .search(word)?
            .into_iter()
            .map(|(p, l)| (base_rel(&p), l))
            .collect())
    }

    /// Every hit for `query`, paths as displayed.
    fn search(&self, query: &str) -> Result<BTreeSet<(String, usize)>, String> {
        let engine = self.engine.read().unwrap();
        let settings = SearchSettings::default();
        let mut all: Vec<(String, usize)> = Vec::new();
        let mut offset = 0;
        loop {
            let req = SearchRequest {
                query: query.to_string(),
                mode: SearchMode::Text,
                max_results: 7,
                offset,
                ..Default::default()
            };
            let limits = req.limits(&settings, None)?;
            let out = engine.run(&req, limits)?;
            if !out.info.limits_hit.is_empty() {
                return Err(format!(
                    "limits hit on a tiny tree: {:?}",
                    out.info.limits_hit
                ));
            }
            let n = out.matches.len();
            all.extend(
                out.matches
                    .iter()
                    .filter(|m| m.line_number > 0)
                    .map(|m| (m.file_path.replace('\\', "/"), m.line_number)),
            );
            if !out.has_more(offset) || n == 0 {
                if let Some(total) = out.info.total_matches {
                    if total != offset + n {
                        return Err(format!("total {total} but pages held {}", offset + n));
                    }
                }
                break;
            }
            offset += n;
        }
        // Each file's hits side by side, and no hit twice.
        let mut seen_files: Vec<&str> = Vec::new();
        for (file, _) in &all {
            if seen_files.last() != Some(&file.as_str()) {
                if seen_files.contains(&file.as_str()) {
                    return Err(format!("hits of {file} are not together: {all:?}"));
                }
                seen_files.push(file);
            }
        }
        let set: BTreeSet<_> = all.iter().cloned().collect();
        if set.len() != all.len() {
            return Err(format!("a hit came twice: {all:?}"));
        }
        Ok(set)
    }

    fn check(&self) -> Result<(), String> {
        let want = self.model.indexed();
        let got = self.indexed();
        if want != got {
            return Err(format!(
                "indexed files differ\n  missing: {:?}\n  extra: {:?}",
                want.difference(&got).collect::<Vec<_>>(),
                got.difference(&want).collect::<Vec<_>>()
            ));
        }
        for word in WORDS {
            let want = self.model.hits(word);
            let got = self.hits(word)?;
            if want != got {
                return Err(format!(
                    "hits for {word:?} differ\n  missing: {:?}\n  extra: {:?}",
                    want.difference(&got).collect::<Vec<_>>(),
                    got.difference(&want).collect::<Vec<_>>()
                ));
            }
        }
        self.check_branch_views()?;
        let engine = self.engine.read().unwrap();
        let report = engine.check_invariants();
        if !report.is_clean() {
            return Err(report.to_string());
        }
        for id in engine.live_file_ids() {
            let check = engine.check_file(id);
            if check != Some(FileCheck::Current) {
                return Err(format!("{:?}: {check:?}", engine.get_file_path(id)));
            }
        }
        Ok(())
    }
}

impl World {
    /// Every branch view of [`BRANCH_WORDS`], for each branch folder and
    /// the glob `feat-*`, against the model.
    fn check_branch_views(&self) -> Result<(), String> {
        let mut names: Vec<&str> = self.model.branches.keys().map(String::as_str).collect();
        names.push("feat-*");
        for word in BRANCH_WORDS {
            for name in &names {
                for filter in ["branch", "changed", "-changed"] {
                    let query = format!("{word} {filter}:{name}");
                    let want = self.model.view_hits(word, filter, name);
                    match (want, self.search(&query)) {
                        (None, Err(_)) => {}
                        (None, Ok(got)) => {
                            return Err(format!(
                                "{query:?} names no branch and must be an error, got {got:?}"
                            ))
                        }
                        (Some(_), Err(e)) => return Err(format!("{query:?}: {e}")),
                        (Some(want), Ok(got)) if want != got => {
                            return Err(format!(
                                "{query:?} differs\n  missing: {:?}\n  extra: {:?}",
                                want.difference(&got).collect::<Vec<_>>(),
                                got.difference(&want).collect::<Vec<_>>()
                            ))
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    }
}

/// A displayed base path (`tree/...`) relative to the base root.
fn base_rel(shown: &str) -> String {
    shown.strip_prefix("tree/").unwrap_or(shown).to_string()
}

/// Apply `ops` one by one, checking the index against the model after
/// each.
fn replay(ops: &[Op]) -> Result<(), String> {
    let mut world = World::new();
    for (i, op) in ops.iter().enumerate() {
        world.step(op);
        world
            .check()
            .map_err(|e| format!("after step {} ({:?}):\n{}", i + 1, op, e))?;
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: std::env::var("PROPTEST_CASES").ok().and_then(|c| c.parse().ok()).unwrap_or(48),
        max_shrink_iters: 2_000,
        // Failures are kept as the named tests below, not in a seed file.
        failure_persistence: None,
        .. ProptestConfig::default()
    })]

    #[test]
    fn index_follows_the_disk(ops in prop::collection::vec(op(), 1..40)) {
        if let Err(e) = replay(&ops) {
            prop_assert!(false, "{}", e);
        }
    }
}

/// The same, with the sizes at which the code changes its way of working
/// (`faults::Limit`) drawn at random from zero to a few files. A tree of
/// twenty files never reaches the shipped values, so the test above runs
/// one side of each; the answer must be the same on both. Lucene and Zoekt
/// randomise their settings for the same reason.
#[cfg(feature = "failpoints")]
mod small_limits {
    use super::*;
    use fast_code_search::faults::{set_limit, Limit};

    fn limits() -> impl Strategy<Value = Vec<Option<usize>>> {
        prop::collection::vec(prop::option::weighted(0.75, 0..6usize), Limit::ALL.len())
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: std::env::var("PROPTEST_CASES").ok().and_then(|c| c.parse().ok()).unwrap_or(48),
            max_shrink_iters: 2_000,
            failure_persistence: None,
            .. ProptestConfig::default()
        })]

        #[test]
        fn index_follows_the_disk_with_small_limits(
            values in limits(),
            ops in prop::collection::vec(op(), 1..40),
        ) {
            for (limit, value) in Limit::ALL.into_iter().zip(&values) {
                set_limit(limit, *value);
            }
            let result = replay(&ops);
            for limit in Limit::ALL {
                set_limit(limit, None);
            }
            if let Err(e) = result {
                let set: Vec<_> = Limit::ALL.into_iter().zip(&values).collect();
                prop_assert!(false, "limits {:?}\n{}", set, e);
            }
        }
    }
}

// Sequences this test found, kept as they were shrunk.

/// `sub/` in the root `.gitignore`, then a `.gitignore` written inside
/// `pkg/sub`: the watcher reconciled the folder and indexed it (the walk
/// never checked whether the folder it starts from is ignored).
#[test]
fn folder_ignored_by_its_parent_stays_out_when_an_ignore_file_is_written_in_it() {
    replay(&[
        Op::Ignore {
            dir: 0,
            kind: 0,
            pattern: Some(2),
        },
        Op::Ignore {
            dir: 2,
            kind: 0,
            pattern: Some(0),
        },
    ])
    .unwrap();
}

/// A file saved in the index, then ignored and rewritten before a restart:
/// the restart re-indexed it as a changed file without checking the
/// ignore rules.
#[test]
fn changed_file_that_is_now_ignored_stays_out_after_a_restart() {
    replay(&[
        Op::Write {
            file: 14,
            lines: vec![vec![0]],
        },
        Op::Save,
        Op::Ignore {
            dir: 0,
            kind: 0,
            pattern: Some(2),
        },
        Op::Write {
            file: 14,
            lines: vec![vec![0]],
        },
        Op::Crash,
    ])
    .unwrap();
}

/// A file skipped for being too large is not in the load's stat pass, and
/// cutting it down does not change its folder's time: the restart walk must
/// still read the folder (it once skipped it, so the file never came back).
#[test]
fn file_cut_down_from_too_large_is_indexed_after_a_restart() {
    replay(&[
        Op::Lost(Box::new(Op::Oversize { file: 19 })),
        Op::Restart,
        Op::Save,
        Op::Write {
            file: 19,
            lines: vec![vec![0]],
        },
        Op::Crash,
    ])
    .unwrap();
}

/// The base root replaced (moved aside, written anew, the old one
/// deleted): a search read its two candidate files in parallel, one thread
/// re-checked the root's directory handle, and the other, finding the file
/// missing through the stale handle, dropped it from the results. Racy, so
/// run a few times.
#[test]
fn every_file_is_found_right_after_the_root_is_replaced() {
    let ops = [
        Op::Write {
            file: 7,
            lines: vec![vec![6, 4, 3], vec![5, 0, 4], vec![3]],
        },
        Op::Write {
            file: 9,
            lines: vec![vec![5, 4, 7], vec![5, 7, 0], vec![3, 4, 7]],
        },
        Op::RenameDir { dir: 1 },
        Op::ReplaceRoot { word: 2 },
    ];
    for _ in 0..60 {
        replay(&ops).unwrap();
    }
}
