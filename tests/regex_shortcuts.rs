//! The regex and text shortcuts give the answer a plain regex engine gives.
//!
//! fcs does not hand every pattern to the regex engine: a literal, or a
//! chain of literals and character classes (`fn\s+\w+\(`, `[a-z]+\(`), runs
//! through hand-written scanners, partly in AVX2. This test makes up
//! patterns of those shapes and text full of near misses, and compares the
//! engine's lines, and the chain matcher's verdict on each line, with the
//! `regex` crate asked about every line on its own. It is SQLite's
//! "disabled optimization" test: the shortcut may be faster, never
//! different.
//!
//! No `rg` and no process per query, so it gets through thousands of
//! patterns in seconds; `tests/search_properties.rs` and the backtest hold
//! the same searches against ripgrep itself.
//!
//! A shortcut nobody takes is a test of nothing (2% of the patterns in
//! `search_properties` reach the chain matcher), so each kind must be a set
//! share of the patterns.
//!
//! `FCS_SHORTCUT_ROUNDS` sets how many trees to try (40 patterns each) and
//! `FCS_SEED` the first seed; a failure prints the round's own seed.

use fast_code_search::search::regex_search::{FastRegexPath, RegexAnalysis};
use fast_code_search::search::request::{SearchMode, SearchRequest};
use fast_code_search::search::{SearchEngine, SearchSettings};
use rand::rngs::StdRng;
use rand::seq::IndexedRandom;
use rand::{RngExt, SeedableRng};
use std::collections::BTreeSet;
use std::path::Path;

const PATTERNS: usize = 40;

const LITERALS: &[&str] = &[
    "fn", "ab", "aa", "aba", "(", "_", "::", "x", "let ", "->", "a", "Ab", "=", "abc_", "\"", ".",
];
/// Literals the index can look up (3 bytes and more), some with an `s` or
/// `k`, which `ſ` and the Kelvin sign fold to.
const HELD: &[&str] = &["aba", "abc_", "foo_bar", "let ", "sk_", "=fn(", "aaaa"];
const CLASSES: &[&str] = &[
    r"\w",
    r"\s",
    r"\d",
    r"\S",
    r"\W",
    "[a-z]",
    "[A-Z]",
    "[a-z_]",
    "[0-9a-f]",
    "[^)]",
    "[^a]",
    "[a-zA-Z0-9_]",
    "[ab]",
    ".",
];
const REPEATS: &[&str] = &["+", "+", "*", "{2}", "{1,3}", "{2,}", "?", ""];
/// What text is made of: the literals above, characters just outside the
/// classes, non-ASCII ones that some classes accept or that fold to ASCII
/// (`ſ` to `s`, the Kelvin sign to `k`), and runs longer than a vector
/// register, so the scanners' block loops run. A `\r` that ends no line is
/// an ordinary character.
const PIECES: &[&str] = &[
    "fn",
    "ab",
    "aa",
    "aba",
    "(",
    ")",
    "_",
    "::",
    "x",
    "let ",
    "->",
    "a",
    "b",
    "Ab",
    "AB",
    "=",
    "abc_",
    "\"",
    ".",
    " ",
    "  ",
    "\t",
    "\r",
    "0",
    "19",
    "f0",
    "Z",
    "foo_bar",
    "sk_",
    "SK_",
    "=fn(",
    "é",
    "ſ",
    "\u{212A}",
    "\u{a0}",
    "٣",
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
];

fn pick<'a>(rng: &mut StdRng, from: &[&'a str]) -> &'a str {
    from.choose(rng).unwrap()
}

/// Literals and repeated classes in turn, starting with either.
fn chain(rng: &mut StdRng) -> String {
    let mut p = String::new();
    let literal_first = rng.random_bool(0.5);
    for i in 0..rng.random_range(2..6) {
        if (i % 2 == 0) == literal_first {
            p.push_str(&regex_syntax::escape(pick(rng, LITERALS)));
        } else {
            p.push_str(pick(rng, CLASSES));
            p.push_str(pick(rng, REPEATS));
        }
    }
    if rng.random_bool(0.25) {
        p.insert_str(0, "(?i)");
    }
    p
}

/// A literal long enough for the index among classes, with word boundaries,
/// line anchors and alternations: patterns the hand-written scanners leave
/// to the regex engine, which then runs only on lines that hold the literal.
fn around_a_literal(rng: &mut StdRng) -> String {
    let mut p = String::new();
    let edge = |rng: &mut StdRng, p: &mut String| match rng.random_range(0..6) {
        0..3 => p.push_str(r"\b"),
        3 => p.push_str(r"\B"),
        _ => {}
    };
    if rng.random_bool(0.15) {
        p.push('^');
    }
    edge(rng, &mut p);
    for _ in 0..rng.random_range(0..3) {
        p.push_str(pick(rng, CLASSES));
        p.push_str(pick(rng, REPEATS));
    }
    p.push_str(&regex_syntax::escape(pick(rng, HELD)));
    edge(rng, &mut p);
    if rng.random_bool(0.5) {
        p.push_str(pick(rng, CLASSES));
        p.push_str(pick(rng, REPEATS));
    }
    if rng.random_bool(0.2) {
        p.push_str("(ab|x|let )");
    }
    edge(rng, &mut p);
    if rng.random_bool(0.15) {
        p.push('$');
    }
    if rng.random_bool(0.25) {
        p.insert_str(0, "(?i)");
    }
    p
}

fn text(rng: &mut StdRng) -> String {
    let ascii = rng.random_bool(0.5);
    let end = if rng.random_bool(0.25) { "\r\n" } else { "\n" };
    let mut s = String::new();
    for _ in 0..rng.random_range(1..60) {
        for _ in 0..rng.random_range(0..14) {
            let piece = pick(rng, PIECES);
            if !ascii || piece.is_ascii() {
                s.push_str(piece);
            }
        }
        s.push_str(end);
    }
    if rng.random_bool(0.3) {
        s.truncate(s.len() - end.len());
    }
    s
}

type Lines = BTreeSet<(usize, usize)>;

struct Tree {
    _temp: tempfile::TempDir,
    engine: SearchEngine,
    /// Each file's lines, without their line ends.
    files: Vec<Vec<String>>,
}

impl Tree {
    fn new(rng: &mut StdRng) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let mut engine = SearchEngine::new();
        let mut files = Vec::new();
        for f in 0..12 {
            let text = text(rng);
            let path = dir.join(format!("{f}.txt"));
            std::fs::write(&path, &text).unwrap();
            engine.index_file(&path).unwrap();
            // A `\r` that ends the file ends its last line, as in fcs (see
            // the book's matching page); `lines` leaves it on.
            let text = text.strip_suffix('\r').unwrap_or(&text);
            files.push(text.lines().map(str::to_string).collect());
        }
        engine.finalize();
        Self {
            _temp: temp,
            engine,
            files,
        }
    }

    /// The (file, line) pairs the regex crate matches, line by line.
    fn plain(&self, re: &regex::Regex) -> Lines {
        let mut out = Lines::new();
        for (f, lines) in self.files.iter().enumerate() {
            for (i, line) in lines.iter().enumerate() {
                if re.is_match(line) {
                    out.insert((f, i + 1));
                }
            }
        }
        out
    }

    /// The (file, line) pairs fcs finds, all pages.
    fn fcs(&self, query: &str, mode: SearchMode, case_sensitive: bool) -> Lines {
        let settings = SearchSettings::default();
        let mut out = Lines::new();
        let mut offset = 0;
        loop {
            let req = SearchRequest {
                query: query.to_string(),
                mode,
                case_sensitive: Some(case_sensitive),
                whole_word: Some(false),
                max_results: 500,
                offset,
                ..Default::default()
            };
            let limits = req.limits(&settings, None).unwrap();
            let page = self
                .engine
                .run(&req, limits)
                .unwrap_or_else(|e| panic!("{query:?}: {e}"));
            assert!(page.info.limits_hit.is_empty(), "{query:?} hit a limit");
            for m in page.matches.iter().filter(|m| m.line_number > 0) {
                let file = Path::new(&m.file_path).file_stem().unwrap();
                out.insert((file.to_string_lossy().parse().unwrap(), m.line_number));
            }
            offset += page.matches.len();
            if page.matches.is_empty() || !page.has_more(offset - page.matches.len()) {
                return out;
            }
        }
    }

    /// Fails with the first line the two disagree on.
    fn compare(&self, seed: u64, what: &str, fcs: &Lines, plain: &Lines) {
        if let Some(&(f, l)) = fcs.symmetric_difference(plain).next() {
            let side = if plain.contains(&(f, l)) {
                "missed"
            } else {
                "wrongly found"
            };
            panic!(
                "seed {seed}: {what} {side} line {l} of {f}.txt: {:?} ({} lines differ)",
                self.files[f][l - 1],
                fcs.symmetric_difference(plain).count()
            );
        }
    }
}

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn seeds() -> impl Iterator<Item = u64> {
    let first = env("FCS_SEED", 1);
    let rounds = env("FCS_SHORTCUT_ROUNDS", 12);
    // Consecutive run ids must not share rounds.
    (0..rounds).map(move |r| first.wrapping_mul(1_000_003).wrapping_add(r))
}

#[test]
fn chain_shortcuts_match_a_plain_regex_engine() {
    let (mut patterns, mut prefix, mut suffix, mut hits) = (0usize, 0usize, 0usize, 0usize);
    for seed in seeds() {
        let mut rng = StdRng::seed_from_u64(seed);
        let tree = Tree::new(&mut rng);
        for _ in 0..PATTERNS {
            let pattern = chain(&mut rng);
            // `.` stops at a `\r`, as in fcs; classes such as `\s` take it.
            let re = regex::RegexBuilder::new(&pattern)
                .crlf(true)
                .build()
                .unwrap();
            let plain = tree.plain(&re);
            patterns += 1;
            hits += plain.len();
            let analysis = RegexAnalysis::analyze(&pattern).unwrap();
            if let Some(path) = &analysis.fast_path {
                match path {
                    FastRegexPath::PrefixChain(_) => prefix += 1,
                    FastRegexPath::SuffixChain(_) => suffix += 1,
                    _ => {}
                }
                // The matcher used on one string (symbol names, single
                // lines), apart from the whole-file scanners below.
                let mut by_line = Lines::new();
                for (f, lines) in tree.files.iter().enumerate() {
                    for (i, line) in lines.iter().enumerate() {
                        // The matcher takes a last `\r` for a line end. It
                        // is asked about names only, which have none.
                        let hit = if line.ends_with('\r') {
                            plain.contains(&(f, i + 1))
                        } else {
                            path.is_match_str(line, &re)
                        };
                        if hit {
                            by_line.insert((f, i + 1));
                        }
                    }
                }
                tree.compare(seed, &format!("matcher for {pattern:?}"), &by_line, &plain);
            }
            let fcs = tree.fcs(&pattern, SearchMode::Regex, true);
            tree.compare(seed, &format!("regex {pattern:?}"), &fcs, &plain);
        }
    }
    println!("{patterns} patterns, {prefix} prefix and {suffix} suffix chains, {hits} hits");
    // Measured over 75,000 patterns: 20% and 5%.
    assert!(
        prefix * 10 > patterns,
        "{prefix} prefix chains of {patterns}"
    );
    assert!(
        suffix * 50 > patterns,
        "{suffix} suffix chains of {patterns}"
    );
    assert!(hits > patterns, "{hits} hits for {patterns} patterns");
}

#[test]
fn searching_by_the_required_literal_matches_a_plain_regex_engine() {
    let (mut patterns, mut by_literal, mut hits) = (0usize, 0usize, 0usize);
    for seed in seeds() {
        let mut rng = StdRng::seed_from_u64(seed);
        let tree = Tree::new(&mut rng);
        for _ in 0..PATTERNS {
            let pattern = around_a_literal(&mut rng);
            let re = regex::RegexBuilder::new(&pattern)
                .crlf(true)
                // As in fcs, `^` and `$` also match beside a stray `\r`
                // (see the book's matching page).
                .multi_line(true)
                .build()
                .unwrap();
            let plain = tree.plain(&re);
            patterns += 1;
            hits += plain.len();
            let analysis = RegexAnalysis::analyze(&pattern).unwrap();
            by_literal += usize::from(
                analysis.fast_path.is_none()
                    && analysis.constraints.iter().any(|group| {
                        matches!(group.as_slice(), [l] if analysis.lines_must_hold(l)
                            && !analysis.starts_with_literal(l))
                    }),
            );
            let fcs = tree.fcs(&pattern, SearchMode::Regex, true);
            tree.compare(seed, &format!("regex {pattern:?}"), &fcs, &plain);
        }
    }
    println!("{patterns} patterns, {by_literal} by literal, {hits} hits");
    assert!(
        by_literal * 4 > patterns,
        "{by_literal} searched by literal of {patterns}"
    );
    assert!(hits > patterns, "{hits} hits for {patterns} patterns");
}

#[test]
fn text_shortcuts_match_a_plain_regex_engine() {
    for seed in seeds() {
        let mut rng = StdRng::seed_from_u64(seed);
        let tree = Tree::new(&mut rng);
        for _ in 0..PATTERNS {
            let query: String = (0..rng.random_range(1..5))
                .map(|_| pick(&mut rng, PIECES))
                .collect();
            let query = query.trim();
            if query.is_empty() {
                continue;
            }
            let case_sensitive = rng.random_bool(0.5);
            let flags = if case_sensitive { "" } else { "(?i)" };
            let re = regex::Regex::new(&format!("{flags}{}", regex_syntax::escape(query))).unwrap();
            let fcs = tree.fcs(query, SearchMode::Text, case_sensitive);
            let what = format!("text {query:?} (case sensitive: {case_sensitive})");
            tree.compare(seed, &what, &fcs, &tree.plain(&re));
        }
    }
}
