//! The branch layout: a folder whose child folders are branches of a base
//! tree. Each branch folder holds only the whole files the branch changed
//! or added, at the same paths as in the base; a file a branch deletes
//! cannot be represented (the branch view shows the base's copy).
//!
//! ```text
//! /data/main/                 the base (an ordinary indexed root)
//!   src/tax.py
//! /data/branches/             the branch root
//!   feature-1234/src/tax.py   feature-1234's version of src/tax.py
//! ```
//!
//! Filters (see [`crate::search::query_syntax`]). A search without any
//! leaves the branch folders out (the base only) and says so:
//!
//! - `branch:NAME`: the repository as NAME sees it: NAME's files plus the
//!   base's files at every path NAME does not hold. Other branches' files
//!   are left out.
//! - `changed:NAME`: only NAME's own files; `-changed:NAME` leaves them out.
//!
//! NAME is a folder name or a glob over folder names (`release-*`); one
//! that names no branch is an error, never an empty result. Several
//! `branch:` filters, or a glob, give the union of those branches' views:
//! a base file is left out only when every one of them holds its path.
//! `branch:*` is every branch's view; a branch folder with no files is a
//! branch whose view is the base.
//!
//! Matching inside the files is unchanged: `changed:X foo` finds what
//! `rg -F foo ROOT/X` finds.

use super::SearchEngine;
use crate::search::query_syntax::{BranchFilter, BranchView};
use roaring::RoaringBitmap;
use std::path::Path;
use std::sync::Arc;

/// Where the branches are, and what they branch from.
#[derive(Debug, Clone)]
pub struct BranchLayout {
    /// The branch root: every folder directly in it is a branch. Canonical.
    pub root: Arc<Path>,
    /// The root the branches change (main). Canonical. `None`: `branch:`
    /// views hold only the branch's own files.
    pub base: Option<Arc<Path>>,
    /// Extract symbols from branch files (default: text only).
    pub symbols: bool,
}

impl BranchLayout {
    /// For a path inside a branch: the branch's name and the path inside
    /// the branch. `None` for paths outside the branch root, and for files
    /// directly in it (they belong to no branch).
    pub fn split<'a>(&self, path: &'a Path) -> Option<(&'a str, &'a Path)> {
        let rest = path.strip_prefix(&*self.root).ok()?;
        let mut parts = rest.components();
        let name = parts.next()?.as_os_str().to_str()?;
        let inner = parts.as_path();
        if inner.as_os_str().is_empty() {
            return None;
        }
        Some((name, inner))
    }

    /// Whether a file at `path` is indexed as text only (no symbols,
    /// references or imports, and not an import target).
    pub fn text_only(&self, path: &Path) -> bool {
        !self.symbols && path.starts_with(&*self.root)
    }
}

/// One branch: its folder and the ids of its indexed files.
#[derive(Debug)]
pub struct Branch {
    pub name: String,
    pub dir: Arc<Path>,
    pub files: RoaringBitmap,
}

/// Every branch of the index, sorted by name, for one index generation.
#[derive(Debug, Default)]
pub struct BranchTable {
    generation: u64,
    pub branches: Vec<Branch>,
    /// Every file in a branch.
    pub all: RoaringBitmap,
    /// Files directly in the branch root: in no branch, so in no branch's
    /// view either.
    pub loose: RoaringBitmap,
}

impl BranchTable {
    /// The branch named exactly `name`.
    pub fn get(&self, name: &str) -> Option<&Branch> {
        self.branches
            .binary_search_by(|b| b.name.as_str().cmp(name))
            .ok()
            .map(|i| &self.branches[i])
    }

    /// The branches `pattern` names: an exact name, or a glob (`*`, `?`,
    /// `[...]`) over names.
    pub fn matching(&self, pattern: &str) -> Result<Vec<&Branch>, String> {
        if !pattern.contains(['*', '?', '[']) {
            return Ok(self.get(pattern).into_iter().collect());
        }
        let glob = globset::GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .map_err(|e| format!("invalid branch pattern `{pattern}`: {e}"))?
            .compile_matcher();
        Ok(self
            .branches
            .iter()
            .filter(|b| glob.is_match(&b.name))
            .collect())
    }
}

/// The files a set of branch filters keeps.
#[derive(Debug, Default)]
pub struct BranchSelection {
    /// Only these files (from `changed:`), or `None` for no such limit.
    pub include: Option<RoaringBitmap>,
    /// Never these files (other branches, base files a branch replaces,
    /// `-changed:`).
    pub exclude: RoaringBitmap,
    /// The filters as typed, with the number of branches a glob matched.
    pub shown: Vec<String>,
    /// Set when a search without branch filters left the branch folders
    /// out (the default): says so, and how to search them.
    pub note: Option<String>,
}

impl SearchEngine {
    /// The branch table for the index as it is now, or `None` without a
    /// branch layout. Built once per index generation.
    pub fn branch_table(&self) -> Option<Arc<BranchTable>> {
        let layout = self.branches.as_ref()?;
        let mut cache = self
            .branch_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(t) = cache.as_ref().filter(|t| t.generation == self.generation) {
            return Some(t.clone());
        }
        let mut table = BranchTable {
            generation: self.generation,
            ..BranchTable::default()
        };
        // Folders with indexed files, and the folders last seen on disk
        // (a branch with no files yet is a branch that looks like the base).
        let on_disk = self
            .branch_dirs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut dirs = self.file_store.subdirs(&layout.root);
        dirs.extend(on_disk.iter().cloned());
        dirs.sort_unstable();
        dirs.dedup();
        for dir in dirs {
            let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let files: RoaringBitmap = self.file_store.ids_under(&dir).into_iter().collect();
            table.all |= &files;
            table.branches.push(Branch {
                name: name.to_string(),
                dir,
                files,
            });
        }
        table.loose = self
            .file_store
            .ids_in_dir(&layout.root)
            .into_iter()
            .collect();
        table.branches.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        let table = Arc::new(table);
        *cache = Some(table.clone());
        Some(table)
    }

    /// Read the folders in the branch root from disk, so branch folders
    /// with no indexed file (empty so far) are branches too. A no-op
    /// without a branch layout. Costs one listing of the branch root.
    pub fn refresh_branch_dirs(&self) {
        let Some(layout) = self.branches.as_ref() else {
            return;
        };
        let mut dirs: Vec<Arc<Path>> = std::fs::read_dir(&*layout.root)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .map(|e| Arc::from(layout.root.join(e.file_name())))
                    .collect()
            })
            .unwrap_or_default();
        dirs.sort_unstable();
        *self
            .branch_dirs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = dirs.into();
        *self
            .branch_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// For file `id`: the branch it is in, and its path inside the branch.
    pub fn branch_of(&self, id: u32) -> Option<(&str, &Path)> {
        let layout = self.branches.as_ref()?;
        layout.split(self.file_store.get_path(id)?)
    }

    /// Whether a file at `path` is registered for import resolution: every
    /// file but a text-only branch file (a base file's import must never
    /// resolve to a branch's copy of its target).
    pub fn in_import_graph(&self, path: &Path) -> bool {
        !self.branches.as_ref().is_some_and(|b| b.text_only(path))
    }

    /// Whether `path` is indexed with symbols, references and imports.
    pub fn symbols_for(&self, path: &Path) -> bool {
        self.enable_symbols && !self.branches.as_ref().is_some_and(|b| b.text_only(path))
    }

    /// The files `filters` keep. A filter that names no branch is an error,
    /// as is a branch filter without a branch layout. Without filters, a
    /// branch layout's searches leave every branch folder out (the base
    /// only), and the selection's note says so.
    pub fn branch_selection(&self, filters: &[BranchFilter]) -> Result<BranchSelection, String> {
        let mut out = BranchSelection::default();
        if filters.is_empty() {
            if let Some(table) = self.branch_table() {
                if !table.all.is_empty() || !table.loose.is_empty() {
                    let n = table.branches.len();
                    out.exclude = &table.all | &table.loose;
                    out.note = Some(format!(
                        "branch folders not searched ({n} branch{}): add branch:* for every branch, or branch:NAME for one",
                        if n == 1 { "" } else { "es" }
                    ));
                }
            }
            return Ok(out);
        }
        let (Some(layout), Some(table)) = (self.branches.as_ref(), self.branch_table()) else {
            return Err(format!(
                "{} needs a branch layout: set [indexer.branches] root in the config",
                filters[0].display()
            ));
        };
        let mut views: Vec<&Branch> = Vec::new();
        for f in filters {
            let matched = table.matching(&f.pattern)?;
            if matched.is_empty() {
                return Err(format!(
                    "no branch matches `{}` (branches are the folders in {})",
                    f.pattern,
                    layout.root.display()
                ));
            }
            let mut shown = f.display();
            if f.pattern.contains(['*', '?', '[']) {
                let n = matched.len();
                shown.push_str(&format!(" ({n} branch{})", if n == 1 { "" } else { "es" }));
            }
            out.shown.push(shown);
            match (f.view, f.negate) {
                (BranchView::Overlay, _) => views.extend(matched),
                (BranchView::Changed, false) => {
                    let include = out.include.get_or_insert_with(RoaringBitmap::new);
                    for b in matched {
                        *include |= &b.files;
                    }
                }
                (BranchView::Changed, true) => {
                    for b in matched {
                        out.exclude |= &b.files;
                    }
                }
            }
        }
        if !views.is_empty() {
            views.sort_unstable_by(|a, b| a.name.cmp(&b.name));
            views.dedup_by(|a, b| a.name == b.name);
            let mut kept = RoaringBitmap::new();
            for b in &views {
                kept |= &b.files;
            }
            out.exclude |= &table.all - &kept;
            out.exclude |= &table.loose;
            if let Some(base) = &layout.base {
                out.exclude |= self.base_files_replaced_by_all(base, &views);
            }
        }
        Ok(out)
    }

    /// The base's files whose path every branch in `views` holds: the union
    /// of those branches' views leaves them out.
    fn base_files_replaced_by_all(&self, base: &Path, views: &[&Branch]) -> RoaringBitmap {
        let mut out = RoaringBitmap::new();
        let Some(smallest) = views.iter().min_by_key(|b| b.files.len()) else {
            return out;
        };
        for id in &smallest.files {
            let Some(inner) = self
                .file_store
                .get_path(id)
                .and_then(|p| p.strip_prefix(&*smallest.dir).ok())
            else {
                continue;
            };
            let in_all = views.iter().all(|b| {
                b.dir == smallest.dir
                    || self
                        .file_store
                        .find_by_exact_path(&b.dir.join(inner))
                        .is_some()
            });
            if in_all {
                if let Some(base_id) = self.file_store.find_by_exact_path(&base.join(inner)) {
                    out.insert(base_id);
                }
            }
        }
        out
    }
}
