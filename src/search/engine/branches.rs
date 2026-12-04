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
//! Filters (see [`crate::search::query_syntax`]):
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
        for dir in self.file_store.subdirs(&layout.root) {
            let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let files: RoaringBitmap = self.file_store.ids_under(&dir).into_iter().collect();
            if files.is_empty() {
                continue;
            }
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
    /// as is a branch filter without a branch layout.
    pub fn branch_selection(&self, filters: &[BranchFilter]) -> Result<BranchSelection, String> {
        let mut out = BranchSelection::default();
        if filters.is_empty() {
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
