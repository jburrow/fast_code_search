//! Reference oracle: does fcs record the references a language's own
//! analyser finds?
//!
//! Extracts references from every file the oracle analysed and compares
//! them with the oracle's list, written by a script in `src/check/oracle/`:
//!
//! - `py_refs.py`: Jedi, which resolves each name in a Python file to its
//!   definition; a use counts when it resolves to a function or class
//!   defined in the tree (import lines excluded).
//! - `ts_refs.mjs`: the TypeScript compiler's type checker, which resolves
//!   each identifier in a TypeScript file; a use counts when it resolves
//!   to a function, class, method or function-valued variable defined in
//!   the tree (import and export clauses excluded).
//! - `go_refs/`: the Go type checker (`golang.org/x/tools/go/packages`),
//!   which resolves each identifier in a module's packages and tests; a
//!   use counts when it resolves to a function, method or named type
//!   defined in the module.
//!
//! ```sh
//! pip install jedi==0.20.1
//! python3 src/check/oracle/py_refs.py TREE > py-refs.json
//! cargo run --release --example ref_oracle -- --oracle py-refs.json
//! (cd scripts/graph-oracle && npm ci && node ../../src/check/oracle/ts_refs.mjs ../../TREE) > ts-refs.json
//! cargo run --release --example ref_oracle -- --oracle ts-refs.json --root TREE \
//!     --known benches/refs/TREE.toml
//! (cd src/check/oracle/go_refs && go run . TREE) > go-refs.json
//! cargo run --release --example ref_oracle -- --oracle go-refs.json --root TREE \
//!     --known benches/refs/TREE.toml
//! ```
//!
//! A reference the oracle lists and fcs does not is a **miss**. A
//! reference fcs records, under the name of a function or class the oracle
//! saw, at a position the oracle does not list, is an **extra**: either a
//! use of something else with the same name (references are names, not
//! symbols) or a position that is no use at all. A reference at a use the
//! oracle could not resolve (an untyped receiver) counts as neither. Misses and extras are
//! grouped by the syntax around the name, which says which form of
//! `docs/book/src/reference/reference-support.md` each one is.
//! `--max-missing` and `--max-extra` fail the run above a count, so a
//! baseline can only go down. `--known FILE` is stricter: it lists every
//! accepted miss and extra by position (`path:line:column` under `--root`,
//! both 1-based), so a change that fixes one gap and opens another fails
//! too; an entry that no longer differs must be removed. `--write-known`
//! writes that file from the current run.

use anyhow::{bail, Context, Result};
use clap::Parser;
use fast_code_search::symbols::extractor::RefKind;
use fast_code_search::symbols::SymbolExtractor;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

#[derive(Parser, Debug)]
struct Args {
    /// The oracle's reference list (JSON from src/check/oracle/).
    #[arg(long)]
    oracle: PathBuf,
    /// Fail when more references than this are missing.
    #[arg(long)]
    max_missing: Option<usize>,
    /// Fail when more references than this are extra.
    #[arg(long)]
    max_extra: Option<usize>,
    /// Example lines shown per group.
    #[arg(long, default_value_t = 3)]
    samples: usize,
    /// Groups shown for misses and for extras.
    #[arg(long, default_value_t = 12)]
    groups: usize,
    /// Leave out fcs references of these kinds (`call`, `type`, `value`,
    /// `attribute`), as `-kind:` would; the oracle's list is unchanged.
    #[arg(long, value_delimiter = ',')]
    drop_kind: Vec<String>,
    /// Write the markdown report here as well as to stderr.
    #[arg(long)]
    markdown: Option<PathBuf>,
    /// The tree the oracle ran on: positions in `--known` are relative to
    /// it.
    #[arg(long)]
    root: Option<PathBuf>,
    /// Every accepted miss and extra, by position (see the module docs).
    #[arg(long)]
    known: Option<PathBuf>,
    /// Write the misses and extras of this run as a `--known` file.
    #[arg(long)]
    write_known: Option<PathBuf>,
}

/// Accepted differences, by position.
#[derive(Deserialize, Default)]
struct Known {
    #[serde(default)]
    missing: Vec<String>,
    #[serde(default)]
    extra: Vec<String>,
}

/// The tree-sitter grammar for a file, for grouping by syntax.
fn language(file: &str) -> tree_sitter::Language {
    match file.rsplit('.').next().unwrap_or("") {
        "ts" | "mts" | "cts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
        "js" | "jsx" | "mjs" | "cjs" => tree_sitter_javascript::LANGUAGE.into(),
        "go" => tree_sitter_go::LANGUAGE.into(),
        "rs" => tree_sitter_rust::LANGUAGE.into(),
        _ => tree_sitter_python::LANGUAGE.into(),
    }
}

#[derive(Deserialize)]
struct Oracle {
    files: Vec<String>,
    refs: Vec<OracleRef>,
    /// Uses the oracle could not resolve: not counted either way.
    #[serde(default)]
    unresolved: Vec<(String, u32, u32)>,
}

#[derive(Deserialize)]
struct OracleRef {
    file: String,
    line: u32,
    column: u32,
    name: String,
}

#[derive(Default)]
struct Group {
    count: usize,
    samples: Vec<String>,
}

/// The syntax around a name: its node's kind and its parent's and
/// grandparent's, e.g. `identifier < argument_list < call`.
fn shape(tree: &tree_sitter::Tree, line: u32, column: u32) -> String {
    let point = tree_sitter::Point::new(line as usize, column as usize);
    let Some(node) = tree.root_node().descendant_for_point_range(point, point) else {
        return "?".to_string();
    };
    let mut kinds = vec![node.kind().to_string()];
    let mut cur = node.parent();
    while let (Some(n), true) = (cur, kinds.len() < 3) {
        kinds.push(n.kind().to_string());
        cur = n.parent();
    }
    kinds.join(" < ")
}

fn add(groups: &mut BTreeMap<String, Group>, key: String, sample: String, max: usize) {
    let g = groups.entry(key).or_default();
    g.count += 1;
    if g.samples.len() < max {
        g.samples.push(sample);
    }
}

fn report(out: &mut String, title: &str, groups: &BTreeMap<String, Group>, args: &Args) {
    let mut v: Vec<_> = groups.iter().collect();
    v.sort_by(|a, b| b.1.count.cmp(&a.1.count).then(a.0.cmp(b.0)));
    out.push_str(&format!(
        "\n### {title}\n\n| Count | Shape | Examples |\n|---|---|---|\n"
    ));
    for (k, g) in v.into_iter().take(args.groups) {
        let ex = g.samples.join("<br>").replace('|', "\\|");
        out.push_str(&format!("| {} | `{}` | {} |\n", g.count, k, ex));
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let oracle: Oracle = serde_json::from_slice(
        &std::fs::read(&args.oracle).with_context(|| format!("reading {:?}", args.oracle))?,
    )?;
    let mut dropped = Vec::new();
    for k in &args.drop_kind {
        dropped.push(RefKind::parse(k).with_context(|| format!("unknown kind {k:?}"))?);
    }
    let names: HashSet<&str> = oracle.refs.iter().map(|r| r.name.as_str()).collect();
    let mut want: HashMap<&str, HashSet<(u32, u32)>> = HashMap::new();
    for r in &oracle.refs {
        want.entry(r.file.as_str())
            .or_default()
            .insert((r.line, r.column));
    }

    let mut unknown: HashMap<&str, HashSet<(u32, u32)>> = HashMap::new();
    for (file, line, column) in &oracle.unresolved {
        unknown
            .entry(file.as_str())
            .or_default()
            .insert((*line, *column));
    }

    let (mut found, mut missing, mut extra, mut unsure) = (0usize, 0usize, 0usize, 0usize);
    let mut stored = 0usize;
    let mut missing_groups = BTreeMap::new();
    let mut extra_groups = BTreeMap::new();
    let mut parser = tree_sitter::Parser::new();
    let root = args
        .root
        .as_ref()
        .map(|r| r.canonicalize())
        .transpose()?
        .map(|r| r.to_string_lossy().into_owned());
    let at = |file: &str, line: u32, column: u32| {
        let rel = root
            .as_deref()
            .and_then(|r| file.strip_prefix(r))
            .map(|f| f.trim_start_matches('/'))
            .unwrap_or(file);
        format!("{rel}:{}:{}", line + 1, column + 1)
    };
    let mut seen = Known::default();
    for file in &oracle.files {
        parser.set_language(&language(file))?;
        let Ok(source) = std::fs::read_to_string(file) else {
            continue;
        };
        let (_, _, mut refs) =
            SymbolExtractor::new(std::path::Path::new(file)).extract_all_with_refs(&source)?;
        refs.retain(|r| !dropped.contains(&r.kind));
        stored += refs.len();
        let have: HashSet<(u32, u32)> = refs.iter().map(|r| (r.line, r.column)).collect();
        let lines: Vec<&str> = source.lines().collect();
        let Some(tree) = parser.parse(&source, None) else {
            continue;
        };
        let sample = |line: u32| {
            let short = file.rsplit('/').take(2).collect::<Vec<_>>();
            format!(
                "{}/{}:{} `{}`",
                short.get(1).unwrap_or(&""),
                short[0],
                line + 1,
                lines.get(line as usize).unwrap_or(&"").trim()
            )
        };
        let want_here = want.get(file.as_str());
        for &(line, column) in want_here.into_iter().flatten() {
            if have.contains(&(line, column)) {
                found += 1;
            } else {
                missing += 1;
                seen.missing.push(at(file, line, column));
                add(
                    &mut missing_groups,
                    shape(&tree, line, column),
                    sample(line),
                    args.samples,
                );
            }
        }
        for r in &refs {
            if !names.contains(r.name.as_str()) {
                continue;
            }
            if want_here.is_some_and(|w| w.contains(&(r.line, r.column))) {
                continue;
            }
            if unknown
                .get(file.as_str())
                .is_some_and(|u| u.contains(&(r.line, r.column)))
            {
                unsure += 1;
                continue;
            }
            extra += 1;
            seen.extra.push(at(file, r.line, r.column));
            add(
                &mut extra_groups,
                shape(&tree, r.line, r.column),
                sample(r.line),
                args.samples,
            );
        }
    }

    let total = found + missing;
    let pct = |n: usize, d: usize| {
        if d == 0 {
            100.0
        } else {
            100.0 * n as f64 / d as f64
        }
    };
    let mut out = format!(
        "## Reference oracle: {}\n\n{} files. The oracle lists {} references; fcs records {} of them ({:.1}%), misses {}, and records {} extra under the same names (precision {:.1}%). {} more fcs references are uses the oracle could not resolve. fcs stores {} references in these files.\n",
        args.oracle.display(),
        oracle.files.len(),
        total,
        found,
        pct(found, total),
        missing,
        extra,
        pct(found, found + extra),
        unsure,
        stored,
    );
    report(&mut out, "Missing", &missing_groups, &args);
    report(&mut out, "Extra", &extra_groups, &args);
    eprintln!("{out}");
    if let Some(p) = &args.markdown {
        std::fs::write(p, &out)?;
    }
    seen.missing.sort();
    seen.extra.sort();
    if let Some(p) = &args.write_known {
        // One position per line, so a change shows as a readable diff.
        let mut out = String::new();
        for (what, list) in [("missing", &seen.missing), ("extra", &seen.extra)] {
            out.push_str(&format!("{what} = [\n"));
            for e in list {
                out.push_str(&format!("  {},\n", toml::Value::String(e.clone())));
            }
            out.push_str("]\n");
        }
        std::fs::write(p, out)?;
    }
    if let Some(p) = &args.known {
        let known: Known =
            toml::from_str(&std::fs::read_to_string(p).with_context(|| format!("reading {p:?}"))?)?;
        let mut problems = Vec::new();
        for (what, now, accepted) in [
            ("missing", &seen.missing, &known.missing),
            ("extra", &seen.extra, &known.extra),
        ] {
            let now: std::collections::BTreeSet<&String> = now.iter().collect();
            let accepted: std::collections::BTreeSet<&String> = accepted.iter().collect();
            for n in now.difference(&accepted) {
                problems.push(format!("new {what}: {n}"));
            }
            for g in accepted.difference(&now) {
                problems.push(format!("no longer {what} (remove it from {p:?}): {g}"));
            }
        }
        if !problems.is_empty() {
            bail!(
                "{} differences from {p:?}:\n{}",
                problems.len(),
                problems.join("\n")
            );
        }
    }
    if args.max_missing.is_some_and(|m| missing > m) {
        bail!(
            "{missing} references missing, more than the baseline {}",
            args.max_missing.unwrap()
        );
    }
    if args.max_extra.is_some_and(|m| extra > m) {
        bail!(
            "{extra} extra references, more than the baseline {}",
            args.max_extra.unwrap()
        );
    }
    Ok(())
}
