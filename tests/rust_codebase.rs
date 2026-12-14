//! Generated Rust crates checked against their answer keys.
//!
//! The Rust import graph had no oracle: Python is checked against grimp and
//! TypeScript against its compiler, but Rust edges were only covered by
//! hand-written unit tests. This test writes a seeded crate (a library
//! with modules nested up to four deep, file modules `a.rs` beside `a/` and
//! `a/mod.rs` modules mixed, and a binary `src/main.rs`) whose modules
//! import each other in every form the book's graph-support page lists as
//! supported for Rust:
//!
//! - `mod foo;` (the parent's edge to its child);
//! - `use crate::a::b::f;`, `use crate::a::{f, S};`, `use crate::a::*;`,
//!   `use crate::a as x;`;
//! - `use super::super::a::f;`, `use super::f;` (an item of an ancestor,
//!   the crate root included) and `use self::child::f;`;
//! - `use child::f;` (a module in scope, 2018 uniform paths);
//! - `crate::a::f()` written inline, without a `use`;
//! - `use gen_crate::a::f;` from the binary (the crate's own name, from a
//!   `[package] name` with a dash).
//!
//! The generator writes every line, so it knows each file's edges: the file
//! of the module each path names. rustc checks the key: the crate must
//! compile (`--emit=metadata`), so every path in it resolves the way the
//! key says. Then fcs's graph must hold exactly those edges, after a build,
//! after a save and reload, and when the watcher indexed the tree file by
//! file.
//!
//! Seeds: `FCS_RSGEN_SEEDS=1,2,3` (default 1 to 6), plus the seeds in
//! [`FIXED_SEEDS`], which always run.

use fast_code_search::check::{Corpus, History};
use fast_code_search::config::IndexerConfig;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

/// SplitMix64: small, seedable, and the same on every platform.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed ^ 0x9E37_79B9_7F4A_7C15)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
    fn chance(&mut self, p: f64) -> bool {
        ((self.next_u64() >> 11) as f64 / (1u64 << 53) as f64) < p
    }
}

struct Module {
    /// Module path from the crate root (`["m1", "m4"]`); empty for the root.
    path: Vec<String>,
    /// File, relative to the crate folder (`src/m1/m4.rs`).
    file: String,
    /// Folder its child modules' files go in (`src/m1/m4/`).
    dir: String,
    children: Vec<usize>,
}

const FORMS: &[&str] = &[
    "crate", "group", "glob", "alias", "relative", "inline", "child",
];

struct Crate {
    files: BTreeMap<String, String>,
    /// (from file, to file), relative to the crate folder.
    edges: BTreeSet<(String, String)>,
    /// Edges by form, for the failure message.
    forms: BTreeMap<(String, String), BTreeSet<&'static str>>,
}

fn generate(seed: u64, modules: usize) -> Crate {
    let mut rng = Rng::new(seed);
    let mut ms = vec![Module {
        path: vec![],
        file: "src/lib.rs".into(),
        dir: "src/".into(),
        children: vec![],
    }];
    for id in 1..modules {
        // A parent no deeper than three, so modules nest up to four deep.
        let parent = loop {
            let p = rng.below(ms.len());
            if ms[p].path.len() < 4 {
                break p;
            }
        };
        let name = format!("m{id}");
        let mod_rs = rng.chance(0.35);
        let base = format!("{}{name}", ms[parent].dir);
        let (file, dir) = if mod_rs {
            (format!("{base}/mod.rs"), format!("{base}/"))
        } else {
            (format!("{base}.rs"), format!("{base}/"))
        };
        let mut path = ms[parent].path.clone();
        path.push(name);
        ms[parent].children.push(id);
        ms.push(Module {
            path,
            file,
            dir,
            children: vec![],
        });
    }

    let mut edges = BTreeSet::new();
    let mut forms: BTreeMap<(String, String), BTreeSet<&'static str>> = BTreeMap::new();
    let mut add = |from: &str, to: &str, form: &'static str| {
        let key = (from.to_string(), to.to_string());
        edges.insert(key.clone());
        forms.entry(key).or_default().insert(form);
    };
    let mut files = BTreeMap::new();
    files.insert(
        "Cargo.toml".to_string(),
        "[package]\nname = \"gen-crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n".to_string(),
    );

    let depth = |m: usize| ms[m].path.len();
    for m in 0..ms.len() {
        let mut text = String::new();
        if m == 0 {
            text.push_str("#![allow(unused)]\n");
        }
        for &c in &ms[m].children {
            text.push_str(&format!("pub mod {};\n", ms[c].path.last().unwrap()));
            add(&ms[m].file, &ms[c].file, "mod");
        }
        let mut body = Vec::new();
        // Each module is imported at most once per file: importing a name
        // twice is an error in Rust.
        let mut used = BTreeSet::new();
        let picks = 1 + rng.below(4);
        for _ in 0..picks {
            let t = rng.below(ms.len());
            if t == m || !used.insert(t) {
                continue;
            }
            let tp = ms[t].path.join("::");
            // The crate root is reached with `super` only: `use crate::f`
            // reduces to `crate::`, a documented gap.
            let form = if t == 0 {
                "relative"
            } else {
                FORMS[rng.below(FORMS.len())]
            };
            match form {
                "crate" => text.push_str(&format!("use crate::{tp}::f{t};\n")),
                "group" => text.push_str(&format!("use crate::{tp}::{{f{t}, S{t}}};\n")),
                "glob" => text.push_str(&format!("use crate::{tp}::*;\n")),
                "alias" => {
                    text.push_str(&format!("use crate::{tp} as alias{t};\n"));
                    body.push(format!("alias{t}::f{t}();"));
                }
                "inline" => body.push(format!("crate::{tp}::f{t}();")),
                "relative" => {
                    // Up to the common ancestor with `super`, then down; or
                    // `self::` when the target is below this module.
                    let (a, b) = (&ms[m].path, &ms[t].path);
                    let common = a.iter().zip(b).take_while(|(x, y)| x == y).count();
                    let ups = depth(m) - common;
                    let down = b[common..].join("::");
                    let head = if ups == 0 {
                        "self".to_string()
                    } else {
                        vec!["super"; ups].join("::")
                    };
                    if down.is_empty() {
                        // The target is an ancestor: `use super::f`.
                        text.push_str(&format!("use {head}::f{t};\n"));
                    } else {
                        text.push_str(&format!("use {head}::{down}::f{t};\n"));
                    }
                }
                "child" => {
                    // A child module is in scope: `use child::f`.
                    let Some(&c) = ms[m].children.get(rng.below(ms[m].children.len().max(1)))
                    else {
                        continue;
                    };
                    if c != t && !used.insert(c) {
                        continue;
                    }
                    let name = ms[c].path.last().unwrap();
                    text.push_str(&format!("use {name}::f{c};\n"));
                    add(&ms[m].file, &ms[c].file, "child");
                    continue;
                }
                _ => unreachable!(),
            }
            add(&ms[m].file, &ms[t].file, form);
        }
        if m > 0 {
            text.push_str(&format!("pub struct S{m};\n"));
        }
        text.push_str(&format!("pub fn f{m}() {{\n"));
        for line in body {
            text.push_str(&format!("    {line}\n"));
        }
        text.push_str("}\n");
        files.insert(ms[m].file.clone(), text);
    }

    // The binary uses the library by the crate's own name.
    let mut main = String::from("#![allow(unused)]\n");
    let mut used = BTreeSet::new();
    for _ in 0..3 {
        let t = 1 + rng.below(ms.len() - 1);
        if !used.insert(t) {
            continue;
        }
        main.push_str(&format!(
            "use gen_crate::{}::f{t};\n",
            ms[t].path.join("::")
        ));
        add("src/main.rs", &ms[t].file, "own crate name");
    }
    main.push_str("fn main() {}\n");
    files.insert("src/main.rs".into(), main);
    Crate {
        files,
        edges,
        forms,
    }
}

/// rustc must accept the crate: every path the key relies on resolves.
fn rustc_accepts(root: &Path) {
    let out = root.join("target-check");
    std::fs::create_dir_all(&out).unwrap();
    let run = |args: &[&str]| {
        let o = Command::new("rustc")
            .current_dir(root)
            .args(args)
            .output()
            .expect("running rustc");
        assert!(
            o.status.success(),
            "rustc rejected the generated crate ({}):\n{}",
            args.join(" "),
            String::from_utf8_lossy(&o.stderr)
        );
    };
    let rmeta = out.join("libgen_crate.rmeta");
    run(&[
        "--edition=2021",
        "--crate-type=lib",
        "--crate-name=gen_crate",
        "--emit=metadata",
        "-o",
        rmeta.to_str().unwrap(),
        "src/lib.rs",
    ]);
    let extern_arg = format!("gen_crate={}", rmeta.display());
    run(&[
        "--edition=2021",
        "--crate-type=bin",
        "--emit=metadata",
        "--extern",
        &extern_arg,
        "-o",
        out.join("main.rmeta").to_str().unwrap(),
        "src/main.rs",
    ]);
    std::fs::remove_dir_all(&out).unwrap();
}

/// fcs's edges between the crate's files, relative to the crate folder.
fn fcs_edges(corpus: &Corpus, root: &Path) -> BTreeSet<(String, String)> {
    let index = &corpus.engine.dependency_index;
    let rel = |id: u32| -> Option<String> {
        let p = index.path_of(id)?;
        Some(
            p.strip_prefix(root)
                .ok()?
                .to_string_lossy()
                .replace('\\', "/"),
        )
    };
    index
        .get_all_edges()
        .into_iter()
        .filter(|(a, b)| a != b)
        .filter_map(|(a, b)| Some((rel(a)?, rel(b)?)))
        .collect()
}

/// Seeds that once failed on `main`, run on every pull request and push.
/// - 531197 (#299): `use super::super::super::super::f0;` in a file the
///   watcher indexed before `lib.rs` never got its edge, because the path
///   names neither `lib` nor its folder.
const FIXED_SEEDS: &[u64] = &[531197];

#[test]
fn rust_import_graph_matches_the_generated_key() {
    let mut seeds: Vec<u64> = std::env::var("FCS_RSGEN_SEEDS")
        .ok()
        .map(|v| v.split(',').filter_map(|s| s.trim().parse().ok()).collect())
        .unwrap_or_else(|| (1..=6).collect());
    seeds.extend(
        FIXED_SEEDS
            .iter()
            .filter(|s| !seeds.contains(s))
            .collect::<Vec<_>>(),
    );
    let has_rustc = Command::new("rustc").arg("--version").output().is_ok();
    let mut failures = Vec::new();
    for seed in seeds {
        let krate = generate(seed, 28);
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join("gen-crate");
        for (rel, text) in &krate.files {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        if has_rustc {
            rustc_accepts(&root);
        }
        let config = IndexerConfig {
            paths: vec![root.to_string_lossy().into_owned()],
            ..Default::default()
        };
        for history in [History::Build, History::Reload, History::Watch] {
            let corpus = Corpus::build_with(&config, history, seed).unwrap();
            let got = fcs_edges(&corpus, &root);
            let missing: Vec<String> = krate
                .edges
                .difference(&got)
                .map(|e| format!("{} -> {} ({:?})", e.0, e.1, krate.forms[e]))
                .collect();
            let extra: Vec<String> = got
                .difference(&krate.edges)
                .map(|e| format!("{} -> {}", e.0, e.1))
                .collect();
            if !missing.is_empty() || !extra.is_empty() {
                failures.push(format!(
                    "seed {seed}, {history:?}: {} edges expected, {} found\n  missing: {missing:#?}\n  extra: {extra:#?}",
                    krate.edges.len(),
                    got.len()
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
