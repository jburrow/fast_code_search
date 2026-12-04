//! Plain-text renderings of the REST API's graph, file and status answers,
//! laid out for a model (or a person) to read.
//!
//! The MCP tools and the `fcs` subcommands that mirror them (`fcs read`,
//! `fcs graph …`, `fcs status PATH…`) both fetch the REST JSON and render it
//! here, so an agent gets the same text whichever way it asks. The only
//! difference is how a follow-up is spelled ([`Vocab`]): `start_line=` for
//! an MCP tool, `--start` on the command line.

use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// What every graph answer says about coverage, so an empty answer for a
/// Go file is not read as "nothing uses it".
pub const GRAPH_COVERAGE: &str = "Imports are resolved for Rust, Python and JavaScript/TypeScript \
     files only; other languages have no edges.";

/// How a follow-up call is spelled for the reader.
#[derive(Debug, Clone, Copy)]
pub struct Vocab {
    /// The argument that raises a graph list's length.
    pub limit: &'static str,
    /// Prefix for "continue reading at line N".
    pub start_line: &'static str,
    /// The way to read a file.
    pub read_file: &'static str,
    /// How to ask for the next page of a list, before its offset.
    pub offset: &'static str,
}

/// Spelling for MCP tool results.
pub const MCP: Vocab = Vocab {
    limit: "limit",
    start_line: "start_line=",
    read_file: "read_file",
    offset: "call again with offset=",
};

/// Spelling for `fcs` output.
pub const CLI: Vocab = Vocab {
    limit: "--limit",
    start_line: "--start ",
    read_file: "fcs read",
    offset: "run again with --offset",
};

// ------------------------------------------------------------------ read

/// `GET /api/file`, as far as reading needs it.
#[derive(Debug, Deserialize)]
pub struct FileJson {
    pub file: String,
    pub content: String,
}

/// Lines `start..=end` of a file with line numbers, and how to read on.
/// `default_lines` is read when `end` is not given; at most `max_lines`.
pub fn read_file(
    file: &FileJson,
    start: Option<usize>,
    end: Option<usize>,
    default_lines: usize,
    max_lines: usize,
    v: Vocab,
) -> Result<String, String> {
    let lines: Vec<&str> = file.content.lines().collect();
    let total = lines.len();
    let start = start.unwrap_or(1).max(1);
    if total == 0 {
        return Ok(format!("{} is empty.\n", file.file));
    }
    if start > total {
        return Err(format!(
            "{} has {total} lines; start line {start} is past the end.",
            file.file
        ));
    }
    let wanted_end = end
        .unwrap_or_else(|| start.saturating_add(default_lines.max(1) - 1))
        .max(start);
    let end = wanted_end
        .min(total)
        .min(start.saturating_add(max_lines.max(1) - 1));
    let mut out = format!("{} (lines {start}-{end} of {total})\n", file.file);
    for (i, line) in lines[start - 1..end].iter().enumerate() {
        let _ = writeln!(out, "{:>6}  {line}", start + i);
    }
    if end < total {
        let _ = writeln!(
            out,
            "… {} more lines; continue with {}{}",
            total - end,
            v.start_line,
            end + 1
        );
    }
    Ok(out)
}

// ------------------------------------------------------- file dependencies

#[derive(Debug, Deserialize)]
pub struct NodeJson {
    pub path: String,
    pub depth: i32,
    pub imports: usize,
    pub imported_by: usize,
    pub test: bool,
}

#[derive(Debug, Deserialize)]
pub struct HiddenJson {
    pub depth: i32,
    pub count: usize,
    pub folder: Option<String>,
    pub folders: usize,
}

/// `GET /api/graph/neighborhood`.
#[derive(Debug, Deserialize)]
pub struct NeighborhoodJson {
    pub file: String,
    pub nodes: Vec<NodeJson>,
    pub hidden: Vec<HiddenJson>,
}

#[derive(Debug, Deserialize)]
pub struct ImportLineJson {
    pub line: usize,
    pub spec: String,
    pub target: Option<String>,
    pub containment: bool,
}

/// `GET /api/graph/imports`.
#[derive(Debug, Deserialize)]
pub struct ImportsJson {
    pub imports: Vec<ImportLineJson>,
}

/// Unresolved imports listed per file.
const UNRESOLVED_SHOWN: usize = 20;

fn hidden_note(h: &HiddenJson) -> String {
    match &h.folder {
        Some(f) => format!(
            "… {} more (in {}/)",
            h.count,
            if f.is_empty() { "." } else { f }
        ),
        None => format!("… {} more (in {} folders)", h.count, h.folders),
    }
}

/// Which sides of a file's neighbourhood to list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sides {
    Imports,
    ImportedBy,
    Both,
}

impl Sides {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "out" => Ok(Sides::Imports),
            "in" => Ok(Sides::ImportedBy),
            "both" => Ok(Sides::Both),
            other => Err(format!("Unknown direction {other:?}: use in, out or both")),
        }
    }
    pub fn imports(self) -> bool {
        self != Sides::ImportedBy
    }
    pub fn imported_by(self) -> bool {
        self != Sides::Imports
    }
}

/// A file's imports and importers up to `depth` hops, with the line of each
/// direct import (from `imports`, when fetched) and its unresolved imports.
pub fn file_dependencies(
    set: &NeighborhoodJson,
    imports: Option<&ImportsJson>,
    depth: usize,
    sides: Sides,
) -> String {
    let mut import_lines: BTreeMap<&str, usize> = BTreeMap::new();
    let mut unresolved: Vec<(usize, &str)> = Vec::new();
    if let Some(imports) = imports.filter(|_| sides.imports()) {
        for i in imports.imports.iter().filter(|i| !i.containment) {
            match &i.target {
                Some(t) => {
                    import_lines.entry(t).or_insert(i.line);
                }
                None => unresolved.push((i.line, &i.spec)),
            }
        }
    }

    let me = set.nodes.iter().find(|n| n.depth == 0);
    let mut out = format!(
        "{}: imports {} files, imported by {} (direct, excluding Rust `mod` declarations).\n",
        set.file,
        me.map_or(0, |n| n.imports),
        me.map_or(0, |n| n.imported_by),
    );
    let mut section = |title: &str, sign: i32| {
        let _ = writeln!(out, "\n{title}:");
        let mut any = false;
        for d in 1..=depth as i32 {
            let level = d * sign;
            for n in set.nodes.iter().filter(|n| n.depth == level) {
                any = true;
                let mut extra = String::new();
                if level == -1 {
                    if let Some(line) = import_lines.get(n.path.as_str()) {
                        let _ = write!(extra, "  (imported at {}:{line})", set.file);
                    }
                }
                if n.test {
                    extra.push_str("  [test]");
                }
                let _ = writeln!(out, "  {d}  {}{extra}", n.path);
            }
            if let Some(h) = set.hidden.iter().find(|h| h.depth == level) {
                any = true;
                let _ = writeln!(out, "  {d}  {}", hidden_note(h));
            }
        }
        if !any {
            let _ = writeln!(out, "  (none)");
        }
    };
    if sides.imports() {
        section("Imports (hops away, path)", -1);
    }
    if sides.imported_by() {
        section("Imported by (hops away, path)", 1);
    }
    if !unresolved.is_empty() {
        let local = unresolved
            .iter()
            .filter(|(_, s)| super::graph::is_local_spec(s))
            .count();
        let _ = writeln!(
            out,
            "\nImports that resolve to no indexed file (external packages, the standard library, or forms fcs does not resolve{}):",
            if local > 0 {
                format!("; {local} written as paths into the project, which usually means a broken import or an unsupported form")
            } else {
                String::new()
            }
        );
        for (line, spec) in unresolved.iter().take(UNRESOLVED_SHOWN) {
            let _ = writeln!(out, "  {}:{line}  {spec}", set.file);
        }
        if unresolved.len() > UNRESOLVED_SHOWN {
            let _ = writeln!(out, "  … {} more", unresolved.len() - UNRESOLVED_SHOWN);
        }
    }
    if !has_import_graph(&set.file) {
        let _ = writeln!(out, "\nNote: {GRAPH_COVERAGE}");
    }
    out
}

/// Whether fcs resolves imports for this file's language.
pub fn has_import_graph(path: &str) -> bool {
    let ext = path
        .rsplit_once('.')
        .map_or("", |(_, e)| e)
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "rs" | "py" | "pyi" | "pyw" | "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts"
    )
}

// ----------------------------------------------------------- change impact

/// Every file that imports the changed files, tests and other code apart.
pub fn change_impact(r: &super::graph::ChangeImpactResponse, v: Vocab) -> String {
    let what = if r.files.len() == 1 {
        r.files[0].clone()
    } else {
        format!("these {} files", r.files.len())
    };
    if r.affected == 0 {
        return format!(
            "Nothing imports {what}, so a change there affects no other indexed file. {GRAPH_COVERAGE}\n"
        );
    }
    let mut out = format!(
        "Changing {what} can affect {} other files ({} tests, {} other code), up to {} imports away.\n",
        r.affected, r.tests_total, r.code_total, r.max_hops
    );
    for (title, list, total) in [
        ("Tests", &r.tests, r.tests_total),
        ("Code", &r.code, r.code_total),
    ] {
        if total == 0 {
            continue;
        }
        let _ = writeln!(out, "\n{title} (hops away, path):");
        for f in list {
            let _ = writeln!(out, "  {}  {}", f.hops, f.path);
        }
        if total > list.len() {
            let _ = writeln!(
                out,
                "  … {} more (raise {} to see them)",
                total - list.len(),
                v.limit
            );
        }
    }
    out
}

// ------------------------------------------------------------- import path

/// `GET /api/graph/path`.
#[derive(Debug, Deserialize)]
pub struct PathJson {
    pub from: String,
    pub to: String,
    pub found: bool,
    pub reversed: bool,
    pub files: Vec<String>,
}

/// The shortest chain of imports between two files.
pub fn import_path(p: &PathJson) -> String {
    if !p.found || p.files.is_empty() {
        return format!(
            "No chain of imports connects {} and {} in either direction (Rust `mod` declarations \
             not counted). {GRAPH_COVERAGE}\n",
            p.from, p.to
        );
    }
    let mut out = String::new();
    if p.reversed {
        let _ = writeln!(
            out,
            "{} does not reach {} through imports, but the reverse holds:",
            p.from, p.to
        );
    }
    let steps = p.files.len() - 1;
    let _ = writeln!(
        out,
        "{steps} import{} from {} to {} (each file imports the next):",
        if steps == 1 { "" } else { "s" },
        p.files[0],
        p.files[p.files.len() - 1]
    );
    for (i, f) in p.files.iter().enumerate() {
        let _ = writeln!(out, "  {}{f}", if i == 0 { "" } else { "→ " });
    }
    out
}

// ------------------------------------------------------ dependency overview

#[derive(Debug, Deserialize)]
pub struct FolderJson {
    pub folder: String,
    pub files: usize,
    pub imports: usize,
    pub imported_by: usize,
    pub cycle: bool,
}

#[derive(Debug, Deserialize)]
pub struct FolderEdgeJson {
    pub from: String,
    pub to: String,
    pub count: usize,
}

/// `GET /api/graph/modules`.
#[derive(Debug, Deserialize)]
pub struct ModulesJson {
    pub folders: Vec<FolderJson>,
    pub edges: Vec<FolderEdgeJson>,
    pub unresolved_imports: usize,
    pub unresolved_local: usize,
}

#[derive(Debug, Deserialize)]
pub struct GraphFileJson {
    pub path: String,
    pub imports: usize,
    pub imported_by: usize,
}

/// `GET /api/graph/files`.
#[derive(Debug, Deserialize)]
pub struct GraphFilesJson {
    pub total: usize,
    pub files: Vec<GraphFileJson>,
}

/// Hub files listed by the overview (at most).
pub const OVERVIEW_HUB_FILES: usize = 15;

/// The folder argument as the overview matches it.
pub fn overview_dir(directory: &str) -> String {
    directory.trim().trim_matches('/').to_string()
}

/// Most connected folders, the heaviest folder imports, cycles and hub
/// files, limited to folders whose path contains `dir` when given.
pub fn dependency_overview(
    modules: &ModulesJson,
    hubs: &GraphFilesJson,
    dir: &str,
    n: usize,
) -> String {
    let in_scope = |f: &str| dir.is_empty() || f == dir || f.contains(dir);
    let mut folders: Vec<&FolderJson> = modules
        .folders
        .iter()
        .filter(|f| in_scope(&f.folder))
        .collect();
    if folders.is_empty() {
        return if dir.is_empty() {
            format!("The import graph is empty. {GRAPH_COVERAGE}\n")
        } else {
            format!("No indexed folder matches {dir:?}.\n")
        };
    }
    let files_total: usize = folders.iter().map(|f| f.files).sum();
    folders.sort_by(|x, y| {
        (y.imports + y.imported_by)
            .cmp(&(x.imports + x.imported_by))
            .then_with(|| x.folder.cmp(&y.folder))
    });
    let shown = |f: &str| {
        if f.is_empty() {
            "./".to_string()
        } else {
            format!("{f}/")
        }
    };

    let mut out = format!(
        "{files_total} files in the import graph, in {} folders{}. {GRAPH_COVERAGE}\n\nMost connected folders (files, imported by ←, imports →):\n",
        folders.len(),
        if dir.is_empty() { String::new() } else { format!(" matching {dir:?}") }
    );
    for f in folders.iter().take(n) {
        let _ = writeln!(
            out,
            "  {}  {} files  ←{} →{}{}",
            shown(&f.folder),
            f.files,
            f.imported_by,
            f.imports,
            if f.cycle {
                "  [in an import cycle]"
            } else {
                ""
            }
        );
    }
    if folders.len() > n {
        let _ = writeln!(out, "  … {} more folders", folders.len() - n);
    }

    let mut edges: Vec<&FolderEdgeJson> = modules
        .edges
        .iter()
        .filter(|e| in_scope(&e.from) || in_scope(&e.to))
        .collect();
    edges.sort_by(|x, y| y.count.cmp(&x.count).then_with(|| x.from.cmp(&y.from)));
    if !edges.is_empty() {
        let _ = writeln!(
            out,
            "\nHeaviest folder imports (folder → folder it imports: file-level imports):"
        );
        for e in edges.iter().take(n) {
            let _ = writeln!(out, "  {} → {}: {}", shown(&e.from), shown(&e.to), e.count);
        }
        if edges.len() > n {
            let _ = writeln!(out, "  … {} more", edges.len() - n);
        }
    }
    let cyclic: Vec<String> = folders
        .iter()
        .filter(|f| f.cycle)
        .map(|f| shown(&f.folder))
        .collect();
    if !cyclic.is_empty() {
        let _ = writeln!(out, "\nFolders in import cycles: {}", cyclic.join(", "));
    }
    if modules.unresolved_imports > 0 {
        let _ = writeln!(
            out,
            "\n{} imports resolve to no indexed file (external packages, the standard library, files outside the index); {} of them are written as paths into the project, which usually means a broken import or a form fcs does not resolve.",
            modules.unresolved_imports, modules.unresolved_local
        );
    }
    if !hubs.files.is_empty() {
        let _ = writeln!(out, "\nHub files (imported by, imports):");
        for f in &hubs.files {
            let _ = writeln!(out, "  {}  ←{} →{}", f.path, f.imported_by, f.imports);
        }
        if hubs.total > hubs.files.len() {
            let _ = writeln!(out, "  (top {} of {})", hubs.files.len(), hubs.total);
        }
    }
    out
}

// ------------------------------------------------------------ index status

/// How current the index is, and the state of each asked-about path.
pub fn index_status(st: &super::api::StatusResponse, now_ms: u64, v: Vocab) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{} files indexed.", st.num_files);
    if st.is_indexing {
        let _ = writeln!(
            out,
            "Indexing in progress ({}, {}%): results may be incomplete.",
            st.status, st.progress_percent
        );
    }
    match &st.index {
        Some(f) => {
            let summary = f.summary(now_ms);
            let mut chars = summary.chars();
            if let Some(first) = chars.next() {
                let _ = writeln!(out, "{}{}.", first.to_uppercase(), chars.as_str());
            }
            if !f.watching {
                let _ = writeln!(
                    out,
                    "Files written after the last sync are not searchable until the server \
                     rescans (on restart) or runs with file watching on; {} always \
                     reads the disk.",
                    v.read_file
                );
            }
        }
        None => {
            let _ = writeln!(
                out,
                "The index is busy; freshness is unknown, try again shortly."
            );
        }
    }
    for p in &st.paths {
        let _ = writeln!(out, "{}: {}", p.path, p.state.describe());
    }
    out
}

/// The branches of a branch layout (MCP list_branches, `fcs branches`).
pub fn branches(r: &super::api::BranchesResponse, query: &str, v: Vocab) -> String {
    let mut out = String::new();
    let Some(layout) = &r.layout else {
        let _ = writeln!(
            out,
            "No branch layout is configured ([indexer.branches] in the server's config)."
        );
        return out;
    };
    let _ = writeln!(
        out,
        "{} branches in {} ({} files{}){}.",
        r.branch_count,
        layout.root,
        r.branch_files,
        if layout.symbols { "" } else { ", text only" },
        layout
            .base
            .as_ref()
            .map(|b| format!(", branching from {b}"))
            .unwrap_or_default()
    );
    if !query.trim().is_empty() {
        let _ = writeln!(out, "{} match {:?}.", r.total, query.trim());
    }
    for b in &r.branches {
        let _ = writeln!(
            out,
            "{}  ({} file{})",
            b.name,
            b.files,
            if b.files == 1 { "" } else { "s" }
        );
    }
    if r.has_more {
        let next = r.offset + r.branches.len();
        let _ = writeln!(
            out,
            "Showing {}-{} of {}; more exist: {}{next}.",
            r.offset + 1,
            next,
            r.total,
            v.offset
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(n: usize) -> FileJson {
        FileJson {
            file: "r/a.rs".into(),
            content: (1..=n).map(|i| format!("line {i}\n")).collect(),
        }
    }

    #[test]
    fn read_file_pages_and_says_how_to_go_on() {
        let out = read_file(&file(10), Some(3), None, 4, 100, CLI).unwrap();
        assert!(out.starts_with("r/a.rs (lines 3-6 of 10)\n"));
        assert!(out.contains("     3  line 3\n"));
        assert!(out.ends_with("… 4 more lines; continue with --start 7\n"));
        let out = read_file(&file(10), Some(3), Some(50), 4, 100, MCP).unwrap();
        assert!(out.starts_with("r/a.rs (lines 3-10 of 10)\n"));
        assert!(!out.contains("more lines"));
        // The maximum wins over a wider range.
        let out = read_file(&file(10), None, Some(10), 4, 2, MCP).unwrap();
        assert!(out.ends_with("continue with start_line=3\n"));
        assert!(read_file(&file(2), Some(5), None, 4, 100, MCP).is_err());
    }

    #[test]
    fn change_impact_names_what_the_limit_left_out() {
        use super::super::graph::{ChangeImpactResponse, HopFile};
        let r = ChangeImpactResponse {
            files: vec!["r/a.rs".into()],
            affected: 3,
            max_hops: 2,
            tests_total: 1,
            code_total: 2,
            tests: vec![HopFile {
                path: "r/tests/t.rs".into(),
                hops: 1,
            }],
            code: vec![HopFile {
                path: "r/b.rs".into(),
                hops: 1,
            }],
            limit: 1,
        };
        let out = change_impact(&r, CLI);
        assert!(out.starts_with("Changing r/a.rs can affect 3 other files (1 tests, 2 other code), up to 2 imports away.\n"));
        assert!(out.contains("  1  r/tests/t.rs\n"));
        assert!(out.contains("  … 1 more (raise --limit to see them)\n"));
    }

    #[test]
    fn graph_coverage_by_extension() {
        assert!(has_import_graph("r/src/a.rs"));
        assert!(has_import_graph("r/web/App.TSX"));
        assert!(!has_import_graph("r/main.go"));
        assert!(!has_import_graph("r/Makefile"));
    }
}
