//! ripgrep backtest: does fcs find exactly what ripgrep finds?
//!
//! Indexes the given trees in-process, then runs every query in a query
//! set (`benches/rg_backtest.toml`) through the engine with no result
//! limits and through `rg` with the equivalent flags, and compares the
//! hits line by line. ripgrep is the oracle: a line it reports that fcs
//! does not is a **miss**, a line fcs reports that it does not is an
//! **extra**. Any difference fails the run unless the query is marked
//! `known` with the reason; a `known` query that no longer differs fails
//! too, since that is also a change in what fcs finds.
//!
//! With `--generate N`, N more queries are made up from the corpus itself
//! (identifiers, substrings, whole lines, punctuation and non-ASCII text,
//! in random case, some with MATCH CASE and whole word set), seeded by
//! `--seed` so a run can be repeated. Each is compared with `rg -F` the
//! same way; a query that differs is shrunk (characters dropped from either
//! end while it still differs) and the report gives the smallest form as a
//! `[[query]]` block to add to the query set. `--generate-regex N` makes up
//! N regexes from the corpus the same way (word boundaries, `\d+`, a prefix
//! and `\w+`, anchors, two names with `.*?` between, alternations, `(?i)`,
//! escaped punctuation) and compares each with `rg -e`.
//!
//!     cargo run --release --example rg_backtest -- bench-corpus/tokio bench-corpus/django \
//!         tests/fixtures/backtest [--set benches/rg_backtest.toml] [--markdown FILE] \
//!         [--json FILE] [--only SUBSTRING] [--samples 5]
//!
//! How each query is translated:
//!
//! - `mode = "regex"`: `rg -e PATTERN` (plus `-U` when the pattern asks for
//!   whole-file matching, see `regex_search::needs_multiline`). fcs reports
//!   one hit per line where a match *starts*; rg's JSON gives each
//!   submatch's start, so both sides are compared on start lines.
//! - `mode = "text"` (default): the query is parsed with fcs's own parser,
//!   and its text (everything but the `file:`, `lang:`, `case:` and `word:`
//!   operators, spaces, quotes and dashes included) becomes
//!   `rg -F -e TEXT`, with `-i` unless `case:yes` and `-w` for `word:yes`.
//!   The line sets must be equal.
//! - `file:` / `lang:` operators are fcs syntax with no rg equivalent;
//!   such a query must say what it means in rg terms with `globs`
//!   (rg `-g` globs, relative to each tree, `!` to exclude), which keeps
//!   the oracle independent of the code under test.
//! - `deps:` / `rdeps:` (in `q`, or the `deps` / `rdeps` fields for a
//!   regex) limit the search to files the import graph reaches; rg has no
//!   graph, so rg's hits are kept only in the scope's files, which is rg
//!   run over those files. This checks matching inside the scope; the
//!   graph itself is checked against the language resolvers (`fcs check`).
//!
//! rg runs with `-uu --crlf` per tree, and only files fcs indexed are
//! compared, so discovery differences (gitignore, binary files, size caps)
//! never show up as search differences. Filename hits (line 0, a file whose
//! name matches) have no rg counterpart and are left out.
//!
//! The first page (50 results) of every query is run three times and must
//! be identical: a search that stops at its match budget must still be
//! repeatable. With `--check-paging`, each query with at most 1000 hits
//! is also loaded the way the web UI's LOAD MORE does (the whole list again,
//! 50 longer each time, while `has_more` as `/api/search` computes it), and
//! every hit must end up shown exactly once.
//!
//! With `--check-defaults`, each query is also walked the way a web UI user
//! sees it with the server's default settings, once with auto ranking and
//! once with fast ranking: the first page, SEARCH ALL FILES when fast
//! ranking skipped files, then LOAD MORE until `has_more` is false (the
//! whole list again up to 1000, offset pages past that). The walk must end
//! with every hit exactly once, and an exact total on a search that opened
//! every candidate file must be the real count. Everything else in the
//! backtest runs without limits, which is how the defaults' own gaps (a
//! file cap, an offset ceiling) went unnoticed.
//!
//! With `--history reload` the index is built by the server's indexer,
//! saved, and loaded again as a restart does (reconciling with the disk);
//! with `--history watch` the watcher fills an empty index, every file
//! reported created in a random order and in bursts of random size. A bug
//! in saving, loading or incremental updates answers less without an
//! error, so CI runs the whole backtest on each history.

use anyhow::{bail, Context, Result};
use clap::Parser;
use fast_code_search::check::search::{
    count, flatten, generate, generate_regex, line_text, rg_hits, shrink, Hits, RgFlags, TextQuery,
};
use fast_code_search::check::{Corpus, History};
use fast_code_search::search::engine::{
    RankMode, SearchLimits, SearchMatch, SearchRankingInfo, SearchSettings,
};
use fast_code_search::search::regex_search::needs_multiline;
use fast_code_search::search::{
    parse_query, regex_pattern_with_case, GraphDirection, GraphFilter, GraphScope, ParsedQuery,
    SearchEngine,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::PathBuf;

#[derive(Parser, Debug)]
struct Args {
    /// Trees to index and search (each is also searched by rg).
    #[arg(required = true)]
    paths: Vec<PathBuf>,
    /// The query set.
    #[arg(long, default_value = "benches/rg_backtest.toml")]
    set: PathBuf,
    /// Write the markdown report here as well as to stderr.
    #[arg(long)]
    markdown: Option<PathBuf>,
    /// Write per-query results as JSON.
    #[arg(long)]
    json: Option<PathBuf>,
    /// Run only queries whose text contains this.
    #[arg(long)]
    only: Option<String>,
    /// Example lines shown per difference.
    #[arg(long, default_value_t = 5)]
    samples: usize,
    /// Also load each query the way LOAD MORE does (the list again, 50
    /// longer each time) and fail when a hit is repeated or skipped.
    #[arg(long)]
    check_paging: bool,
    /// Also walk each query as the web UI does under the server's default
    /// settings (auto and fast ranking): SEARCH ALL FILES, then LOAD MORE to
    /// the end. Fails when a hit is repeated, skipped or out of reach, or an
    /// exact total is wrong.
    #[arg(long)]
    check_defaults: bool,
    /// `--check-defaults` walks only queries with at most this many hits
    /// (deep offset pages each re-run the search).
    #[arg(long, default_value_t = 20_000)]
    defaults_max_hits: usize,
    /// The ripgrep binary.
    #[arg(long, default_value = "rg")]
    rg: String,
    /// Also make up this many text queries from the corpus and check them
    /// against `rg -F` (no paging checks).
    #[arg(long, default_value_t = 0)]
    generate: usize,
    /// Also make up this many regexes from the corpus and check them
    /// against `rg -e`.
    #[arg(long, default_value_t = 0)]
    generate_regex: usize,
    /// Seed for `--generate`, `--generate-regex` (and the watcher's order with `--history
    /// watch`).
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// How the index under test is made: in one go (`build`), by the
    /// server's indexer then saved and loaded again as a restart does
    /// (`reload`), or by the watcher, file by file in random bursts
    /// (`watch`). Each must answer the same.
    #[arg(long, value_enum, default_value = "build")]
    history: History,
}

#[derive(Deserialize, Debug)]
struct QuerySet {
    #[serde(default)]
    description: String,
    query: Vec<Query>,
}

#[derive(Deserialize, Debug, Clone)]
struct Query {
    /// What a user would type.
    q: String,
    /// text (default) or regex.
    #[serde(default = "default_mode")]
    mode: String,
    /// rg `-g` globs equivalent to the query's `file:` / `lang:` operators.
    #[serde(default)]
    globs: Vec<String>,
    /// A difference that is understood and accepted, and why. The query is
    /// still run and its difference reported, but does not fail the run.
    #[serde(default)]
    known: Option<String>,
    /// What the query exercises (kept in the report).
    #[serde(default)]
    why: String,
    /// Graph filters, as the API's `deps` / `rdeps` parameters (the only
    /// way to scope a regex).
    #[serde(default)]
    deps: Vec<String>,
    #[serde(default)]
    rdeps: Vec<String>,
    /// Match case, as the API's `case` parameter sets it (overrides
    /// `case:` in `q`; for a regex, `false` adds `(?i)` as the API does).
    #[serde(default)]
    case: Option<bool>,
    /// Whole word, as the API's `word` parameter sets it. A text query only.
    #[serde(default)]
    word: Option<bool>,
    /// What rg searches for, written by hand: required when `q` has
    /// operators (`file:`, `case:`, `deps:` ...), so that what fcs's
    /// parser strips is not also what the oracle is told to look for.
    #[serde(default)]
    rg_text: Option<String>,
    /// rg matches case (no `-i`): what `case:yes` in `q` should mean.
    #[serde(default)]
    rg_case: bool,
    /// rg `-w`: what `word:yes` in `q` should mean.
    #[serde(default)]
    rg_word: bool,
    /// Made up by `--generate`.
    #[serde(skip)]
    generated: bool,
}

/// Whether a text query has an operator token. Written apart from fcs's
/// parser on purpose (see `rg_text`).
fn has_operator(q: &str) -> bool {
    const OPS: &[&str] = &[
        "file:", "lang:", "case:", "word:", "deps:", "rdeps:", "branch:", "changed:", "kind:",
    ];
    q.split_whitespace().any(|t| {
        OPS.iter()
            .any(|op| t.trim_start_matches('-').starts_with(op))
    })
}

impl Query {
    /// The query as the engine sees it: parsed, with `case` / `word` on top
    /// (as `SearchRequest` applies the API's parameters).
    fn parsed(&self) -> ParsedQuery {
        let mut p = parse_query(&self.q);
        if let Some(c) = self.case {
            p.options.case_sensitive = c;
        }
        if let Some(w) = self.word {
            p.options.whole_word = w;
        }
        p
    }

    /// The graph scope this query searches, if any.
    fn scope(&self, engine: &SearchEngine) -> Result<Option<GraphScope>> {
        let mut filters = if self.mode == "text" {
            self.parsed().graph
        } else {
            Vec::new()
        };
        for (args, direction) in [
            (&self.deps, GraphDirection::Deps),
            (&self.rdeps, GraphDirection::Rdeps),
        ] {
            for a in args {
                filters.push(GraphFilter {
                    direction,
                    negate: a.starts_with('-'),
                    arg: a.trim_start_matches('-').to_string(),
                });
            }
        }
        engine.graph_scope(&filters).map_err(anyhow::Error::msg)
    }

    /// `case` / `word` for the report.
    fn flags(&self) -> String {
        let mut f = Vec::new();
        if self.case == Some(true) {
            f.push("case");
        }
        if self.word == Some(true) {
            f.push("word");
        }
        f.join(", ")
    }
}

fn default_mode() -> String {
    "text".to_string()
}

#[derive(Serialize)]
struct Row {
    q: String,
    mode: String,
    status: &'static str,
    fcs_lines: usize,
    rg_lines: usize,
    missing: Vec<String>,
    extra: Vec<String>,
    missing_count: usize,
    extra_count: usize,
    filename_hits: usize,
    known: Option<String>,
    note: String,
}

/// fcs hits for `q`, every one of them; filename hits counted apart.
fn fcs_hits(engine: &SearchEngine, q: &Query) -> Result<(Hits, usize)> {
    let (matches, _) = run(engine, q, SearchLimits::exhaustive())?;
    let mut hits = Hits::new();
    let mut filename = 0;
    for m in matches {
        if m.line_number == 0 {
            filename += 1;
        } else {
            hits.entry(m.file_path).or_default().insert(m.line_number);
        }
    }
    Ok((hits, filename))
}

/// The web UI's page size, for the repeat and LOAD MORE checks.
const PAGE: usize = 50;
/// LOAD MORE is checked only for queries with at most this many hits: the
/// web API's `max` cap, past which the UI falls back to offset pages.
const PAGING_MAX_HITS: usize = 1000;

fn run(
    engine: &SearchEngine,
    q: &Query,
    limits: SearchLimits,
) -> Result<(Vec<SearchMatch>, Option<usize>)> {
    let (m, info) = run_ranked(engine, q, limits, RankMode::Full)?;
    Ok((m, info.total_matches))
}

fn run_ranked(
    engine: &SearchEngine,
    q: &Query,
    limits: SearchLimits,
    rank: RankMode,
) -> Result<(Vec<SearchMatch>, SearchRankingInfo)> {
    let limits = limits.with_scope(q.scope(engine)?.map(std::sync::Arc::new));
    Ok(match q.mode.as_str() {
        "text" => engine.search_parsed(&q.parsed(), "", "", limits, rank)?,
        "regex" => engine.search_regex_with_limits(
            &regex_pattern_with_case(&q.q, q.case),
            "",
            "",
            limits,
            rank,
        )?,
        other => bail!("unknown mode {other:?}"),
    })
}

/// `None` when the first page is identical over three runs. A search that
/// stops at its match budget must still be repeatable.
fn repeat_problem(engine: &SearchEngine, q: &Query) -> Result<Option<String>> {
    let page = || -> Result<Vec<(String, usize)>> {
        Ok(run(engine, q, SearchLimits::new(PAGE))?
            .0
            .iter()
            .map(|m| (m.file_path.clone(), m.line_number))
            .collect())
    };
    let first = page()?;
    for _ in 0..2 {
        if page()? != first {
            return Ok(Some(
                "repeat: the first page changed between identical runs".into(),
            ));
        }
    }
    Ok(None)
}

/// `None` when every hit on the first page carries its file's true hit
/// count and each file's hits are together. The web UI's "N of M hits"
/// badge comes from `file_hits`, not from the hits on the page; the full
/// result (which the line check holds to rg's) gives the true counts.
fn file_hits_problem(engine: &SearchEngine, q: &Query) -> Result<Option<String>> {
    let (all, _) = run(engine, q, SearchLimits::exhaustive())?;
    let mut want: HashMap<String, u32> = HashMap::new();
    for m in &all {
        *want.entry(m.file_path.clone()).or_default() += 1;
    }
    let (page, _) = run(engine, q, SearchLimits::new(PAGE))?;
    let mut runs: Vec<&str> = page.iter().map(|m| m.file_path.as_str()).collect();
    runs.dedup();
    let distinct: BTreeSet<&str> = runs.iter().copied().collect();
    if runs.len() != distinct.len() {
        return Ok(Some(
            "order: a file's hits are split by another file's".into(),
        ));
    }
    for m in &page {
        let w = want.get(&m.file_path).copied().unwrap_or(0);
        let ok = if m.file_hits_capped {
            m.file_hits <= w
        } else {
            m.file_hits == w
        };
        if !ok {
            return Ok(Some(format!(
                "file hits: {} says {}{}, it has {w}",
                m.file_path,
                m.file_hits,
                if m.file_hits_capped { "+" } else { "" }
            )));
        }
    }
    Ok(None)
}

/// `None` when LOAD MORE ends with every hit exactly once, else what went
/// wrong. Emulates the web UI (`loadMoreRequest` in keyword-helpers.js):
/// each click fetches the whole list again, `PAGE` longer, from offset 0 and
/// replaces what is shown, while the response says more exist (`has_more`
/// as `/api/search` computes it). Every list along the way must be free of
/// repeats and hold only real hits, and the last one must hold them all.
fn paging_problem(engine: &SearchEngine, q: &Query) -> Result<Option<String>> {
    let key = |m: &SearchMatch| (m.file_path.clone(), m.line_number);
    let (all, _) = run(engine, q, SearchLimits::exhaustive())?;
    if all.len() > PAGING_MAX_HITS {
        return Ok(None);
    }
    let want: BTreeSet<(String, usize)> = all.iter().map(key).collect();
    let mut shown: Vec<(String, usize)> = Vec::new();
    let mut max = PAGE;
    let (mut dups, mut invented) = (0, 0);
    loop {
        let (list, total) = run(engine, q, SearchLimits::new(max))?;
        let grew = list.len() > shown.len();
        shown = list.iter().map(key).collect();
        let distinct: BTreeSet<_> = shown.iter().collect();
        dups = dups.max(shown.len() - distinct.len());
        invented = invented.max(distinct.iter().filter(|k| !want.contains(**k)).count());
        let has_more = match total {
            Some(t) => shown.len() < t,
            None => true,
        };
        if !has_more || !grew || max >= PAGING_MAX_HITS {
            break;
        }
        max = (shown.len() + PAGE).min(PAGING_MAX_HITS);
    }
    let shown: BTreeSet<_> = shown.into_iter().collect();
    let lost: Vec<_> = want.iter().filter(|k| !shown.contains(*k)).collect();
    if dups == 0 && lost.is_empty() && invented == 0 {
        return Ok(None);
    }
    Ok(Some(format!(
        "paging: {} lost, {dups} repeated, {invented} not in the full result{}",
        lost.len(),
        lost.first()
            .map(|(f, l)| format!(" (first lost: {f}:{l})"))
            .unwrap_or_default()
    )))
}

/// `None` when a web UI user with the server's default settings can reach
/// every hit exactly once, else what went wrong. Emulates keyword.js: the
/// first page; SEARCH ALL FILES (`moreFilesRequest`) when fast ranking
/// skipped candidate files; then LOAD MORE (`loadMoreRequest`) while
/// `has_more`: below 1000 shown, the whole list again `PAGE` longer from
/// offset 0, past it the next `PAGE` at `offset`. Also checks that an exact
/// total from a search that opened every candidate is the real count.
fn defaults_problem(
    engine: &SearchEngine,
    q: &Query,
    rank: RankMode,
    max_hits: usize,
) -> Result<Option<String>> {
    let key = |m: &SearchMatch| (m.file_path.clone(), m.line_number);
    let settings = SearchSettings::default();
    let (all, _) = run(engine, q, SearchLimits::exhaustive())?;
    if all.len() > max_hits {
        return Ok(None);
    }
    let want: BTreeSet<(String, usize)> = all.iter().map(key).collect();
    let page = |offset: usize, max: usize, files: Option<usize>| {
        let limits = settings.apply(SearchLimits::new(max).with_offset(offset), files);
        run_ranked(engine, q, limits, rank)
    };
    let label = format!("{rank:?}").to_lowercase();
    let mut problems = Vec::new();
    let honest_total = |info: &SearchRankingInfo, problems: &mut Vec<String>| {
        if let Some(t) = info.total_matches {
            if info.candidates_searched >= info.total_candidates && t != want.len() {
                problems.push(format!("total says {t}, there are {}", want.len()));
            }
        }
    };

    let (_, first) = page(0, PAGE, None)?;
    honest_total(&first, &mut problems);
    let files =
        (first.candidates_searched < first.total_candidates).then_some(first.total_candidates);

    let mut shown: Vec<(String, usize)> = Vec::new();
    let mut stuck = None;
    for _ in 0..=(want.len() / PAGE + 2) {
        let (offset, max) = if shown.len() < PAGING_MAX_HITS {
            (0, (shown.len() + PAGE).min(PAGING_MAX_HITS))
        } else {
            (shown.len(), PAGE)
        };
        if settings.check_offset(offset).is_err() {
            stuck = Some(format!("offset {offset} is past server.max_page_offset"));
            break;
        }
        let (list, info) = page(offset, max, files)?;
        if offset == 0 && shown.is_empty() {
            honest_total(&info, &mut problems);
        }
        let before = shown.len();
        if offset == 0 {
            shown = list.iter().map(key).collect();
        } else {
            shown.extend(list.iter().map(key));
        }
        let has_more = match info.total_matches {
            Some(t) => offset + list.len() < t,
            None => true,
        };
        if !has_more {
            break;
        }
        if shown.len() <= before {
            stuck = Some(format!("LOAD MORE stopped growing at {}", shown.len()));
            break;
        }
    }
    let distinct: BTreeSet<_> = shown.iter().cloned().collect();
    let dups = shown.len() - distinct.len();
    let invented = distinct.iter().filter(|k| !want.contains(*k)).count();
    let lost: Vec<_> = want.iter().filter(|k| !distinct.contains(*k)).collect();
    if dups > 0 || invented > 0 || !lost.is_empty() {
        problems.push(format!(
            "{} lost, {dups} repeated, {invented} not in the full result{}",
            lost.len(),
            lost.first()
                .map(|(f, l)| format!(" (first lost: {f}:{l})"))
                .unwrap_or_default()
        ));
    }
    problems.extend(stuck);
    if problems.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!("defaults ({label}): {}", problems.join(", "))))
}

/// Files where every non-ASCII line differs from rg for a reason
/// matching.md documents: a Latin-1 file, which fcs converts to UTF-8 and
/// rg matches as raw bytes (`naïveprobe` and its `known` row in
/// rg_backtest.toml). Generated queries leave their lines out; seed
/// 49038612274 made `na\w+`, which fcs finds there and rg does not.
fn known_divergent_file(path: &str) -> bool {
    path.replace('\\', "/")
        .ends_with("backtest/encodings/latin1.txt")
}

struct Outcome {
    expected: Hits,
    missing: BTreeSet<(String, usize)>,
    extra: BTreeSet<(String, usize)>,
    note: String,
}

fn compare_regex(
    c: &Corpus,
    graph: &SearchEngine,
    rg: &str,
    q: &Query,
    fcs: &Hits,
) -> Result<Outcome> {
    let flags = RgFlags {
        multiline: needs_multiline(&q.q),
        ignore_case: q.case == Some(false),
        ..Default::default()
    };
    let expected = in_scope(graph, q, rg_hits(c, rg, &q.q, flags, &q.globs)?)?;
    let (e, f) = (flatten(&expected), flatten(fcs));
    Ok(Outcome {
        missing: e.difference(&f).cloned().collect(),
        extra: f.difference(&e).cloned().collect(),
        expected,
        note: if flags.multiline {
            "rg -U".into()
        } else {
            String::new()
        },
    })
}

fn compare_text(
    c: &Corpus,
    graph: &SearchEngine,
    rg: &str,
    q: &Query,
    fcs: &Hits,
) -> Result<Outcome> {
    let parsed = q.parsed();
    if (!parsed.include_globs.is_empty()
        || !parsed.lang_globs.is_empty()
        || !parsed.exclude_globs.is_empty())
        && q.globs.is_empty()
    {
        bail!("query {:?} uses file:/lang: but gives no rg `globs`", q.q);
    }
    // With operators in the query, rg's text and flags come from the query
    // set, not from fcs's parser: a parser that kept or dropped the wrong
    // token would otherwise tell the oracle the same thing.
    let (text, flags) = match &q.rg_text {
        Some(text) => (
            text.clone(),
            RgFlags {
                fixed: true,
                ignore_case: !q.case.unwrap_or(q.rg_case),
                word: q.word.unwrap_or(q.rg_word),
                multiline: false,
            },
        ),
        None if has_operator(&q.q) && !q.generated => {
            bail!("query {:?} has operators but gives no `rg_text`", q.q)
        }
        None => (
            parsed.text.clone(),
            RgFlags {
                fixed: true,
                ignore_case: !parsed.options.case_sensitive,
                word: parsed.options.whole_word,
                multiline: false,
            },
        ),
    };
    if text.trim().is_empty() {
        let f = flatten(fcs);
        return Ok(Outcome {
            expected: Hits::new(),
            missing: BTreeSet::new(),
            extra: f,
            note: "no text: fcs should return nothing".into(),
        });
    }
    let expected = in_scope(graph, q, rg_hits(c, rg, &text, flags, &q.globs)?)?;
    let (e, f) = (flatten(&expected), flatten(fcs));
    Ok(Outcome {
        missing: e.difference(&f).cloned().collect(),
        extra: f.difference(&e).cloned().collect(),
        expected,
        note: String::new(),
    })
}

/// rg's hits limited to the query's graph scope (all of them when it has
/// none): the same as running rg over the scope's files. The scope comes
/// from `graph`, an index built in one go: after a reload or the watcher,
/// the graph under test would otherwise also decide what rg is held to.
fn in_scope(graph: &SearchEngine, q: &Query, mut hits: Hits) -> Result<Hits> {
    let Some(scope) = q.scope(graph)? else {
        return Ok(hits);
    };
    let mut allowed = std::collections::HashSet::new();
    for id in 0..graph.file_store.len() as u32 {
        if scope.allows(id) {
            if let Some(f) = graph.file_store.get(id) {
                allowed.insert(graph.make_display_path(&f.path));
            }
        }
    }
    hits.retain(|file, _| allowed.contains(file));
    Ok(hits)
}

fn main() -> Result<()> {
    let args = Args::parse();
    let set: QuerySet = toml::from_str(
        &std::fs::read_to_string(&args.set)
            .with_context(|| format!("reading {}", args.set.display()))?,
    )
    .with_context(|| format!("parsing {}", args.set.display()))?;
    let roots: Vec<PathBuf> = args
        .paths
        .iter()
        .map(|p| {
            p.canonicalize()
                .with_context(|| format!("{} does not exist", p.display()))
        })
        .collect::<Result<_>>()?;
    let started = std::time::Instant::now();
    let corpus = Corpus::build_with(
        &fast_code_search::config::IndexerConfig {
            paths: roots
                .iter()
                .map(|r| r.to_string_lossy().into_owned())
                .collect(),
            ..Default::default()
        },
        args.history,
        args.seed,
    )?;
    eprintln!(
        "indexed {} files from {} trees ({:?}) in {:.1} s",
        corpus.indexed.len(),
        roots.len(),
        args.history,
        started.elapsed().as_secs_f64()
    );
    // A broken index answers less without any error; check it first.
    let invariants = corpus.engine.check_invariants();
    anyhow::ensure!(invariants.is_clean(), "{invariants}");

    // The graph that decides a `deps:`/`rdeps:` query's scope for rg: an
    // index built in one go, also when the index under test was reloaded
    // or filled by the watcher.
    let scoped = |q: &Query| {
        !q.deps.is_empty()
            || !q.rdeps.is_empty()
            || (q.mode == "text" && !q.parsed().graph.is_empty())
    };
    let fresh = if !matches!(args.history, History::Build) && set.query.iter().any(scoped) {
        Some(Corpus::build_with(
            &fast_code_search::config::IndexerConfig {
                paths: roots
                    .iter()
                    .map(|r| r.to_string_lossy().into_owned())
                    .collect(),
                ..Default::default()
            },
            History::Build,
            args.seed,
        )?)
    } else {
        None
    };
    let graph = &fresh.as_ref().unwrap_or(&corpus).engine;

    let mut queries = set.query.clone();
    if args.generate > 0 {
        let made: Vec<Query> = generate(&corpus, args.generate, args.seed)
            .into_iter()
            .map(|t| Query {
                q: t.q,
                mode: default_mode(),
                globs: Vec::new(),
                known: None,
                why: t.why,
                case: t.case,
                word: t.word,
                deps: Vec::new(),
                rdeps: Vec::new(),
                rg_text: None,
                rg_case: false,
                rg_word: false,
                generated: true,
            })
            .collect();
        eprintln!("generated {} queries (seed {})", made.len(), args.seed);
        queries.extend(made);
    }
    if args.generate_regex > 0 {
        let made: Vec<Query> = generate_regex(&corpus, args.generate_regex, args.seed)
            .into_iter()
            .map(|q| Query {
                q,
                mode: "regex".into(),
                globs: Vec::new(),
                known: None,
                why: format!("generated regex (seed {})", args.seed),
                case: None,
                word: None,
                deps: Vec::new(),
                rdeps: Vec::new(),
                rg_text: None,
                rg_case: false,
                rg_word: false,
                generated: true,
            })
            .collect();
        eprintln!("generated {} regexes (seed {})", made.len(), args.seed);
        queries.extend(made);
    }
    let mut rows = Vec::new();
    let mut cache = HashMap::new();
    let mut shrunk = Vec::new();
    for q in &queries {
        if !q.generated
            && args
                .only
                .as_ref()
                .is_some_and(|o| !q.q.contains(o.as_str()))
        {
            continue;
        }
        let (fcs, filename_hits) = fcs_hits(&corpus.engine, q)?;
        let mut out = match q.mode.as_str() {
            "regex" => compare_regex(&corpus, graph, &args.rg, q, &fcs)?,
            _ => compare_text(&corpus, graph, &args.rg, q, &fcs)?,
        };
        if q.generated {
            // A generated query may land on a line where fcs and rg differ
            // for a documented reason that hand-written rows already cover.
            out.missing.retain(|h| !known_divergent_file(&h.0));
            out.extra.retain(|h| !known_divergent_file(&h.0));
        }
        // Generated queries check the line sets only.
        let paging = if q.generated {
            None
        } else {
            match repeat_problem(&corpus.engine, q)? {
                Some(p) => Some(p),
                None => match file_hits_problem(&corpus.engine, q)? {
                    Some(p) => Some(p),
                    None if args.check_paging => paging_problem(&corpus.engine, q)?,
                    None => None,
                },
            }
        };
        let paging = match paging {
            Some(p) => Some(p),
            None if args.check_defaults && !q.generated => {
                let mut found = None;
                for rank in [RankMode::Auto, RankMode::Fast] {
                    found = defaults_problem(&corpus.engine, q, rank, args.defaults_max_hits)?;
                    if found.is_some() {
                        break;
                    }
                }
                found
            }
            None => None,
        };
        let differs = !out.missing.is_empty() || !out.extra.is_empty() || paging.is_some();
        if differs && q.generated && q.mode != "regex" {
            let t = TextQuery {
                q: q.q.clone(),
                case: q.case,
                word: q.word,
                why: q.why.clone(),
            };
            shrunk.push(shrink(&corpus, &args.rg, &t)?);
        }
        let status = match (differs, q.known.is_some()) {
            (false, false) => "pass",
            // The entry says what the difference is, so one that is gone is
            // news: either the entry is out of date, or fcs stopped finding
            // the lines rg cannot (which passed unnoticed once).
            (false, true) => "STALE (known no longer differs)",
            (true, true) => "known",
            (true, false) => "DIFF",
        };
        let sample = |s: &BTreeSet<(String, usize)>, cache: &mut HashMap<_, _>| -> Vec<String> {
            s.iter()
                .take(args.samples)
                .map(|(f, l)| line_text(&corpus, cache, f, *l))
                .collect()
        };
        rows.push(Row {
            q: q.q.clone(),
            mode: q.mode.clone(),
            status,
            fcs_lines: count(&fcs),
            rg_lines: count(&out.expected),
            missing: sample(&out.missing, &mut cache),
            extra: sample(&out.extra, &mut cache),
            missing_count: out.missing.len(),
            extra_count: out.extra.len(),
            filename_hits,
            known: q.known.clone(),
            note: [
                paging.as_deref().unwrap_or(""),
                &q.flags(),
                &q.why,
                &out.note,
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("; "),
        });
    }

    let failed = rows
        .iter()
        .filter(|r| r.status == "DIFF" || r.status.starts_with("STALE"))
        .count();
    let known = rows.iter().filter(|r| r.status == "known").count();
    let mut md = String::new();
    writeln!(md, "## ripgrep backtest")?;
    writeln!(md)?;
    writeln!(
        md,
        "{} · {} files · {} queries: **{} differ**, {} known, {} match ripgrep exactly",
        if set.description.is_empty() {
            "corpus"
        } else {
            &set.description
        },
        corpus.indexed.len(),
        rows.len(),
        failed,
        known,
        rows.len() - failed - known
    )?;
    writeln!(md)?;
    writeln!(
        md,
        "| Status | Mode | Query | rg lines | fcs lines | Missing | Extra |"
    )?;
    writeln!(md, "|---|---|---|---:|---:|---:|---:|")?;
    for r in &rows {
        writeln!(
            md,
            "| {} | {} | `{}` | {} | {} | {} | {} |",
            r.status,
            r.mode,
            r.q.replace('|', "\\|").replace('`', "'"),
            r.rg_lines,
            r.fcs_lines,
            r.missing_count,
            r.extra_count
        )?;
    }
    for r in rows.iter().filter(|r| {
        r.missing_count + r.extra_count > 0
            || r.note.starts_with("paging:")
            || r.note.starts_with("repeat:")
            || r.note.starts_with("defaults")
    }) {
        writeln!(md)?;
        writeln!(
            md,
            "### `{}` ({}, {})",
            r.q.replace('`', "'"),
            r.mode,
            r.status
        )?;
        if let Some(k) = &r.known {
            writeln!(md, "Known: {k}")?;
        }
        if !r.note.is_empty() {
            writeln!(md, "Note: {}", r.note)?;
        }
        for (label, n, lines) in [
            (
                "Missing (rg finds, fcs does not)",
                r.missing_count,
                &r.missing,
            ),
            ("Extra (fcs finds, rg does not)", r.extra_count, &r.extra),
        ] {
            if n > 0 {
                writeln!(md, "\n{label}: {n}\n\n```")?;
                for l in lines {
                    writeln!(md, "{l}")?;
                }
                writeln!(md, "```")?;
            }
        }
    }
    if !shrunk.is_empty() {
        writeln!(md)?;
        writeln!(
            md,
            "### Generated queries that differ, shrunk\n\nAdd these to the query set once fixed:\n\n```toml"
        )?;
        for q in &shrunk {
            writeln!(md, "{}", q.toml())?;
        }
        writeln!(md, "```")?;
    }
    eprint!("{md}");
    if let Some(p) = &args.markdown {
        std::fs::write(p, &md)?;
    }
    if let Some(p) = &args.json {
        std::fs::write(
            p,
            serde_json::to_string_pretty(&serde_json::json!({
                "files": corpus.indexed.len(),
                "queries": rows.len(),
                "differ": failed,
                "known": known,
                "rows": rows,
            }))?,
        )?;
    }
    if failed > 0 {
        eprintln!("\n{failed} queries differ from ripgrep");
        std::process::exit(1);
    }
    Ok(())
}
