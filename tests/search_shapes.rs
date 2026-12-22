//! Property tests of the fast search paths against ripgrep, on text long
//! enough to reach them.
//!
//! `search_properties.rs` makes lines of up to 14 characters, which is
//! right for Unicode folding and regex grammar but shorter than one SIMD
//! register: the 32- to 128-byte scanners, the compiled literal/class
//! chains and the raw-bytes readers (which skip decoding until a line
//! matches) hardly ran on it. Here:
//!
//! - files are hundreds of bytes to tens of kilobytes, lines run past 128
//!   bytes, and hits land anywhere, first and last byte included;
//! - lines end in `\n`, `\r\n` or a mix, and a lone `\r` may sit inside one;
//! - a file is stored as UTF-8, UTF-8 with a byte order mark, UTF-16 or
//!   windows-1252;
//! - regexes have the shapes the fast paths take: a literal, a literal
//!   then classes (`fn\s+\w+\(`), classes then a literal (`[a-z]+_[a-z]+\(`);
//! - every query runs three times: on the index as built, on one whose files
//!   all held another file's text first and were re-indexed in place, and on
//!   that one saved and loaded again, which knows nothing about a file it
//!   has not read yet.
//!
//! The oracle is `rg` over a UTF-8 copy of the same text with `\r\n` as
//! `\n`. A lone `\r` is an ordinary character there, as it is in fcs,
//! except for `.`, `^` and `$` (docs/book/src/reference/matching.md), so
//! patterns with those are not compared on a text that has one.
//!
//! Needs `rg` on PATH, like `search_properties.rs` (`FCS_REQUIRE_RG=1`
//! makes it an error to be missing).

use fast_code_search::config::IndexerConfig;
use fast_code_search::search::{SearchEngine, SearchMode, SearchRequest, SearchSettings};
use proptest::prelude::*;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

type Hits = BTreeSet<(String, usize)>;

/// Pieces lines are made of. Few and short, so that queries made of the
/// same pieces often match, and often nearly match.
const PIECES: &[&str] = &[
    "a", "b", "ab", "aa", "aba", "fn", "Fn", "FN", "foo", "Foo", "x_y", "_", "__", "(", ")", "(x",
    " ", "  ", "\t", "0", "12", "0x1f", "s", "K", "skip", "task", "café", "É", "ü", ".", ",", "->",
];

/// Pieces for text that is not stored in windows-1252.
const WIDE: &[&str] = &["ſ", "\u{212A}", "日本", "σ", "🦀", "\u{2028}", "\u{a0}"];

#[derive(Debug, Clone, Copy, PartialEq)]
enum Encoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
    Windows1252,
}

#[derive(Debug, Clone)]
struct File {
    text: String,
    encoding: Encoding,
}

impl File {
    fn bytes(&self) -> Vec<u8> {
        match self.encoding {
            Encoding::Utf8 => self.text.clone().into_bytes(),
            Encoding::Utf8Bom => [b"\xEF\xBB\xBF", self.text.as_bytes()].concat(),
            Encoding::Utf16Le => std::iter::once(0xFEFF)
                .chain(self.text.encode_utf16())
                .flat_map(u16::to_le_bytes)
                .collect(),
            Encoding::Utf16Be => std::iter::once(0xFEFF)
                .chain(self.text.encode_utf16())
                .flat_map(u16::to_be_bytes)
                .collect(),
            Encoding::Windows1252 => self
                .text
                .chars()
                .map(|c| u8::try_from(u32::from(c)).expect("a Latin-1 character"))
                .collect(),
        }
    }

    /// Does fcs read the stored bytes as `text`? Guessing an 8-bit encoding
    /// from a few characters can go wrong, which is not what is tested here.
    fn decodes(&self) -> bool {
        match fast_code_search::utils::transcode_to_utf8(&self.bytes()) {
            Ok(Some(t)) => t.content.trim_start_matches('\u{feff}') == self.text,
            Ok(None) => self.encoding != Encoding::Windows1252 || self.text.is_ascii(),
            Err(_) => false,
        }
    }
}

fn line(wide: bool) -> impl Strategy<Value = String> {
    let piece = if wide {
        prop_oneof![
            12 => prop::sample::select(PIECES),
            1 => prop::sample::select(WIDE),
        ]
        .boxed()
    } else {
        prop::sample::select(PIECES).boxed()
    };
    let ascii = prop::sample::select(&PIECES[..26]);
    prop_oneof![
        // Plain ASCII, short and long.
        4 => prop::collection::vec(ascii.clone(), 0..12).prop_map(|v| v.concat()),
        2 => prop::collection::vec(ascii.clone(), 20..120).prop_map(|v| v.concat()),
        2 => prop::collection::vec(piece, 0..20).prop_map(|v| v.concat()),
        // Filler no query matches, so hits are far apart.
        3 => (0..200usize).prop_map(|n| "z".repeat(n)),
        // A carriage return that ends no line.
        1 => (ascii.clone(), ascii).prop_map(|(a, b)| format!("{a}\r{b}")),
    ]
}

fn file() -> impl Strategy<Value = File> {
    let encoding = prop_oneof![
        5 => Just(Encoding::Utf8),
        1 => Just(Encoding::Utf8Bom),
        1 => Just(Encoding::Utf16Le),
        1 => Just(Encoding::Utf16Be),
        2 => Just(Encoding::Windows1252),
    ];
    (encoding, 0..3u8, any::<bool>()).prop_flat_map(|(encoding, ends, last)| {
        let wide = encoding != Encoding::Windows1252;
        prop::collection::vec((line(wide), any::<bool>()), 1..60).prop_map(move |lines| {
            let mut text = String::new();
            let n = lines.len();
            for (i, (line, crlf)) in lines.into_iter().enumerate() {
                text.push_str(&line);
                if i + 1 < n || last {
                    let crlf = ends == 1 || (ends == 2 && crlf);
                    text.push_str(if crlf { "\r\n" } else { "\n" });
                }
            }
            File { text, encoding }
        })
    })
}

#[derive(Debug, Clone)]
struct Query {
    pattern: String,
    regex: bool,
    case_sensitive: bool,
    whole_word: bool,
}

fn literal() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(PIECES), 1..4).prop_map(|v| v.concat())
}

/// A class with a count, as people write them.
fn class() -> impl Strategy<Value = String> {
    (
        prop::sample::select(
            &[
                r"\w",
                r"\s",
                r"\d",
                "[a-z]",
                "[A-Za-z_]",
                "[0-9a-f]",
                "[^(]",
                "[^a ]",
                r"\S",
                "[ab]",
                "a",
                ".",
                "[ -~]",
                r"[\t ]",
                r"\W",
            ][..],
        ),
        prop::sample::select(&["", "+", "+", "+", "{2}", "{1,3}", "{2,}", "*", "?", "+?"][..]),
    )
        .prop_map(|(c, n)| format!("{c}{n}"))
}

fn regex() -> impl Strategy<Value = String> {
    let lit = || literal().prop_map(|l| regex_syntax::escape(&l));
    let part = || prop_oneof![class().boxed(), lit().boxed()];
    let shape = prop_oneof![
        1 => lit().boxed(),
        4 => (lit(), prop::collection::vec(part(), 1..4))
            .prop_map(|(l, v)| l + &v.concat()).boxed(),
        4 => (prop::collection::vec(part(), 1..4), lit())
            .prop_map(|(v, l)| v.concat() + &l).boxed(),
        1 => prop::collection::vec(class(), 1..3).prop_map(|v| v.concat()).boxed(),
    ];
    (shape, 0..12u8).prop_map(|(s, wrap)| match wrap {
        0 => format!("(?i){s}"),
        1 => format!(r"\b{s}"),
        2 => format!("^{s}"),
        3 => format!("{s}$"),
        _ => s,
    })
}

fn query() -> impl Strategy<Value = Query> {
    let text =
        (literal(), any::<bool>(), prop::bool::weighted(0.3)).prop_map(|(q, cs, ww)| Query {
            pattern: q.trim().to_string(),
            regex: false,
            case_sensitive: cs,
            whole_word: ww,
        });
    let regex = (regex(), prop::bool::weighted(0.8)).prop_map(|(pattern, cs)| Query {
        pattern,
        regex: true,
        case_sensitive: cs,
        whole_word: false,
    });
    prop_oneof![1 => text, 2 => regex]
}

fn index(dir: &Path, files: usize) -> SearchEngine {
    let mut engine = SearchEngine::new();
    for i in 0..files {
        engine.index_file(dir.join(format!("f{i}.txt"))).unwrap();
    }
    engine.finalize();
    engine
}

/// Every (file name, line) fcs reports, read page by page.
fn fcs(engine: &SearchEngine, q: &Query) -> Result<Hits, String> {
    let settings = SearchSettings::default();
    let mut hits = Hits::new();
    let mut offset = 0;
    loop {
        let req = SearchRequest {
            query: q.pattern.clone(),
            mode: if q.regex {
                SearchMode::Regex
            } else {
                SearchMode::Text
            },
            case_sensitive: Some(q.case_sensitive),
            whole_word: (!q.regex).then_some(q.whole_word),
            offset,
            max_results: 1000,
            ..Default::default()
        };
        let limits = req.limits(&settings, None)?;
        let out = engine.run(&req, limits)?;
        if !out.info.limits_hit.is_empty() {
            return Err(format!("limits hit: {:?}", out.info.limits_hit));
        }
        for m in out.matches.iter().filter(|m| m.line_number > 0) {
            let name = Path::new(&m.file_path).file_name().unwrap();
            let new = hits.insert((name.to_string_lossy().to_string(), m.line_number));
            if !new {
                return Err(format!("{}:{} reported twice", m.file_path, m.line_number));
            }
        }
        let n = out.matches.len();
        if n == 0 || !out.has_more(offset) {
            return Ok(hits);
        }
        offset += n;
    }
}

/// Every (file name, line) rg reports; `None` when it rejects the pattern.
fn rg(dir: &Path, q: &Query) -> Option<Hits> {
    let out = Command::new("rg")
        .args(["--no-config", "--json", "--encoding", "none", "-a"])
        .arg(if q.case_sensitive { "-s" } else { "-i" })
        .args((!q.regex).then_some("-F"))
        .args(q.whole_word.then_some("-w"))
        .arg("-e")
        .arg(&q.pattern)
        .arg(dir)
        .output()
        .expect("running rg");
    if !matches!(out.status.code(), Some(0) | Some(1)) {
        return None;
    }
    Some(
        String::from_utf8(out.stdout)
            .expect("rg --json is UTF-8")
            .lines()
            .filter_map(|l| {
                let v: serde_json::Value = serde_json::from_str(l).expect("rg --json line");
                if v["type"] != "match" {
                    return None;
                }
                let path = PathBuf::from(v["data"]["path"]["text"].as_str().unwrap());
                let name = path.file_name().unwrap().to_string_lossy().to_string();
                Some((name, v["data"]["line_number"].as_u64().unwrap() as usize))
            })
            .collect(),
    )
}

fn have_rg() -> bool {
    let found = Command::new("rg").arg("--version").output().is_ok();
    assert!(
        found || std::env::var_os("FCS_REQUIRE_RG").is_none(),
        "FCS_REQUIRE_RG is set but rg is not on PATH"
    );
    if !found {
        eprintln!("rg is not on PATH; skipping the ripgrep property tests");
    }
    found
}

/// Write a file dated an hour ago: one changed just before the index is
/// saved is read again at a load, and here the load must not read any.
fn write_old(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap();
    let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(hour_ago).unwrap();
}

/// Compare every query on the index as built, re-indexed and loaded.
fn check(files: &[File], queries: &[Query]) -> Result<(), String> {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let (stored, plain) = (root.join("stored"), root.join("plain"));
    std::fs::create_dir_all(&stored).unwrap();
    std::fs::create_dir_all(&plain).unwrap();
    for (i, f) in files.iter().enumerate() {
        write_old(&stored.join(format!("f{i}.txt")), &f.bytes());
        std::fs::write(
            plain.join(format!("f{i}.txt")),
            f.text.replace("\r\n", "\n"),
        )
        .unwrap();
    }
    let built = index(&stored, files.len());
    // The same folder, indexed while each file held its neighbour's bytes.
    let paths: Vec<PathBuf> = (0..files.len())
        .map(|i| stored.join(format!("f{i}.txt")))
        .collect();
    let bytes: Vec<Vec<u8>> = files.iter().map(File::bytes).collect();
    for (i, path) in paths.iter().enumerate() {
        std::fs::write(path, &bytes[(i + 1) % bytes.len()]).unwrap();
    }
    let mut edited = index(&stored, files.len());
    for (path, bytes) in paths.iter().zip(&bytes) {
        write_old(path, bytes);
    }
    edited.update_files(&paths);
    let index_file = root.join("index");
    edited
        .save_index(&index_file, &IndexerConfig::default())
        .unwrap();
    let lone_cr = files
        .iter()
        .any(|f| f.text.replace("\r\n", "\n").contains('\r'));
    for q in queries {
        let anchored = q.regex && q.pattern.contains(['.', '^', '$']);
        if q.pattern.is_empty() || (lone_cr && anchored) {
            continue;
        }
        let Some(want) = rg(&plain, q) else { continue };
        let mut loaded = SearchEngine::new();
        let stale = loaded.load_index(&index_file).unwrap();
        assert!(stale.is_empty(), "not loaded: {stale:?}");
        for (which, engine) in [("built", &built), ("edited", &edited), ("loaded", &loaded)] {
            let got = fcs(engine, q).map_err(|e| format!("{q:?}: {e}"))?;
            if got != want {
                return Err(format!(
                    "{q:?} on the {which} index:\nfcs only: {:?}\nrg only: {:?}",
                    got.difference(&want).collect::<Vec<_>>(),
                    want.difference(&got).collect::<Vec<_>>()
                ));
            }
        }
    }
    Ok(())
}

fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(64)
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: cases(),
        max_shrink_iters: 3_000,
        failure_persistence: None,
        .. ProptestConfig::default()
    })]

    /// Text and regex queries find the lines `rg` finds, whatever the
    /// length, line endings and encoding of the files.
    #[test]
    fn fast_paths_match_ripgrep(
        files in prop::collection::vec(file(), 1..5),
        queries in prop::collection::vec(query(), 8),
    ) {
        if !have_rg() {
            return Ok(());
        }
        prop_assume!(files.iter().all(File::decodes));
        check(&files, &queries).map_err(TestCaseError::fail)?;
    }
}
