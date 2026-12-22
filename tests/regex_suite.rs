//! The regex project's own test data, run through fcs and `rg`.
//!
//! The patterns and texts in the backtest and the property tests were
//! written or made up here, so they share our blind spots. The `regex`
//! crate ships the suite its engines are tested with (`testdata/*.toml` in
//! its package: a thousand cases collected since 2014, with the classic
//! Fowler tests). Every pattern in it is searched for in every text in it,
//! and fcs must find the lines ripgrep finds.
//!
//! The data is read from the package cargo already downloaded for the
//! build, so it follows the version in `Cargo.lock` and none of it is
//! copied here. Needs `rg` on the PATH; without it the test is skipped,
//! unless `FCS_REQUIRE_RG` is set (CI sets it).

use fast_code_search::search::regex_search::needs_multiline;
use fast_code_search::search::request::{SearchMode, SearchRequest};
use fast_code_search::search::{SearchEngine, SearchSettings};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

type Lines = BTreeSet<(String, usize)>;

/// `testdata/` of the `regex` package this build uses.
fn testdata() -> PathBuf {
    // Only this platform's packages: the others may not be downloaded.
    let rustc = Command::new("rustc").arg("-vV").output().unwrap();
    let rustc = String::from_utf8(rustc.stdout).unwrap();
    let host = rustc
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .unwrap();
    let out = Command::new(env!("CARGO"))
        .args(["metadata", "--format-version", "1", "--locked", "--offline"])
        .args(["--filter-platform", host])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("running cargo metadata");
    assert!(
        out.status.success(),
        "cargo metadata: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let meta: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let manifest = meta["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "regex")
        .expect("the regex package")["manifest_path"]
        .as_str()
        .unwrap()
        .to_string();
    Path::new(&manifest).with_file_name("testdata")
}

fn toml_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| {
        panic!(
            "{}: {e}; did the regex package stop shipping it?",
            dir.display()
        )
    });
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            toml_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "toml") {
            out.push(path);
        }
    }
}

/// Every pattern, and every text, of the suite that a line search over
/// UTF-8 files can be asked about.
fn suite() -> (BTreeSet<String>, BTreeSet<String>) {
    let mut files = Vec::new();
    toml_files(&testdata(), &mut files);
    let (mut patterns, mut texts) = (BTreeSet::new(), BTreeSet::new());
    for file in files {
        let data: toml::Table = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        for test in data
            .get("test")
            .and_then(|t| t.as_array())
            .into_iter()
            .flatten()
        {
            let is = |key: &str, default: bool| {
                test.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
            };
            // Raw bytes, and byte-oriented matching, are not text search.
            if is("unescape", false) || !is("utf8", true) || !is("unicode", true) {
                continue;
            }
            let regexes = match &test["regex"] {
                toml::Value::Array(many) => many.clone(),
                one => vec![one.clone()],
            };
            for regex in regexes {
                let flags = if is("case-insensitive", false) {
                    "(?i)"
                } else {
                    ""
                };
                patterns.insert(format!("{flags}{}", regex.as_str().unwrap()));
            }
            // A NUL makes a file binary. A `\r` inside a line is compared
            // with rg elsewhere: `rg --crlf`, which this test needs for
            // CRLF line ends, treats it as part of a line end.
            let text = test["haystack"].as_str().unwrap().to_string();
            let stray_cr = text.replace("\r\n", "\n").contains('\r');
            if !text.contains('\0') && !stray_cr {
                texts.insert(text);
            }
        }
    }
    (patterns, texts)
}

fn fcs(engine: &SearchEngine, pattern: &str) -> Result<Lines, String> {
    let settings = SearchSettings::default();
    let mut out = Lines::new();
    let mut offset = 0;
    loop {
        let req = SearchRequest {
            query: pattern.to_string(),
            mode: SearchMode::Regex,
            case_sensitive: Some(true),
            max_results: 500,
            offset,
            ..Default::default()
        };
        let page = engine.run(&req, req.limits(&settings, None)?)?;
        assert!(page.info.limits_hit.is_empty(), "{pattern:?} hit a limit");
        for m in page.matches.iter().filter(|m| m.line_number > 0) {
            let name = Path::new(&m.file_path).file_name().unwrap();
            out.insert((name.to_string_lossy().into_owned(), m.line_number));
        }
        if page.matches.is_empty() || !page.has_more(offset) {
            return Ok(out);
        }
        offset += page.matches.len();
    }
}

/// `None` when rg rejects the pattern.
fn rg(dir: &Path, pattern: &str) -> Option<Lines> {
    let out = Command::new("rg")
        .args(["--no-config", "-uu", "--crlf", "--line-number", "--null"])
        .args(["--with-filename", "--no-heading", "-e", pattern])
        .arg(dir)
        .output()
        .expect("running rg");
    if !matches!(out.status.code(), Some(0 | 1)) {
        return None;
    }
    let stdout = String::from_utf8(out.stdout).expect("rg printed UTF-8");
    let line = |l: &str| {
        let (path, rest) = l.split_once('\0').expect("rg --null output");
        let name = Path::new(path).file_name().unwrap().to_string_lossy();
        let number = rest.split(':').next().unwrap().parse().unwrap();
        (name.into_owned(), number)
    };
    Some(
        stdout
            .split('\n')
            .filter(|l| !l.is_empty())
            .map(line)
            .collect(),
    )
}

#[test]
fn regex_crate_suite_matches_ripgrep() {
    if Command::new("rg").arg("--version").output().is_err() {
        assert!(
            std::env::var_os("FCS_REQUIRE_RG").is_none(),
            "FCS_REQUIRE_RG is set but rg is not on PATH"
        );
        eprintln!("rg is not on PATH; skipping the regex suite");
        return;
    }
    let (patterns, texts) = suite();
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    let mut engine = SearchEngine::new();
    for (i, text) in texts.iter().enumerate() {
        let path = dir.join(format!("{i}.txt"));
        std::fs::write(&path, text).unwrap();
        engine.index_file(&path).unwrap();
    }
    engine.finalize();

    let (mut compared, mut multiline, mut rejected) = (0, 0, 0);
    let mut wrong = Vec::new();
    for pattern in &patterns {
        // fcs reports such a match on the line where it starts and rg on
        // every line it covers (matching.md); the backtest compares them.
        if needs_multiline(pattern) {
            multiline += 1;
            continue;
        }
        let Some(rg) = rg(&dir, pattern) else {
            rejected += 1;
            continue;
        };
        compared += 1;
        match fcs(&engine, pattern) {
            Err(e) => wrong.push(format!("{pattern:?}: fcs refuses it: {e}")),
            Ok(fcs) if fcs != rg => wrong.push(format!(
                "{pattern:?}: missed {:?}, extra {:?}",
                rg.difference(&fcs).take(5).collect::<Vec<_>>(),
                fcs.difference(&rg).take(5).collect::<Vec<_>>()
            )),
            Ok(_) => {}
        }
    }
    println!(
        "{compared} patterns over {} texts; left out: {multiline} multi-line, {rejected} rg rejects",
        texts.len()
    );
    assert!(
        wrong.is_empty(),
        "{} of {compared} patterns differ from rg:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    // 544 patterns and 342 texts with regex 1.13.2: a new layout of the
    // data must not leave this test with nothing to do.
    assert!(compared >= 450, "only {compared} patterns compared");
    assert!(texts.len() >= 250, "only {} texts", texts.len());
}
