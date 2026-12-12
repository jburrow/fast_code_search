//! Soak: the server binary under a steady load from every API while its
//! corpus keeps changing, for minutes or hours, with answers checked as it
//! goes.
//!
//!     cargo build --release --bins --example soak
//!     target/release/examples/soak --dir /tmp/soak --minutes 30 \
//!         bench-corpus/tokio bench-corpus/django
//!
//! The corpus folders are copied into `--dir` once (the copy is what
//! changes). Then, at the same time:
//!
//! - **Clients** (`--clients` threads) call a weighted mix of REST
//!   (`/api/search` as text, regex, symbols and references, a search walked
//!   page by page to its end, `/api/symbols`, `/api/file`) and MCP
//!   (`search_code` in every mode, `read_file`, `index_status`). Every call
//!   is timed per API; any answer other than 200 is an error (429 "busy" is
//!   counted apart). A page walk must list no hit twice and end where
//!   `total_matches` says.
//! - **An editor** changes `--edits-per-sec` files: appends a line to an
//!   existing `.rs` or `.py` file, creates a new file, deletes or renames
//!   one it created. Every change carries a unique **canary** word.
//! - **A canary checker** searches for each canary until it is found (or,
//!   after a delete, gone) and records how long that took. A canary not
//!   seen within `--max-canary-secs` is late.
//! - **A sampler** records the server's own memory (`RssAnon`), its pending
//!   changes and each minute's latencies.
//!
//! Every `--settle-every` minutes, and at the end, the editor pauses while
//! the clients keep going. Once nothing is pending, a set of searches is
//! walked to its last hit and compared line for line with `rg -F -i` over
//! the same tree, and `GET /api/check?all=true` must find nothing.
//!
//! The run fails (exit 1) on any error, a late canary, an `rg` difference,
//! a check problem or a crash. `--markdown` and `--json` write the report
//! (the JSON has the time series). `docs/book/src/benchmarks/soak.md`
//! describes the profiles: a short one in CI, long ones by hand.

#[path = "support/server.rs"]
mod server;

use anyhow::{bail, Context, Result};
use clap::Parser;
use serde::Serialize;
use serde_json::{json, Value};
use server::{client, free_port, Server};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Parser, Debug)]
struct Args {
    /// Folders to copy in and index (each becomes `tree/<name>`).
    #[arg(required = true)]
    corpus: Vec<PathBuf>,
    /// Where the copy, the index and the run's files live.
    #[arg(long)]
    dir: PathBuf,
    /// How long the load runs.
    #[arg(long, default_value_t = 10.0)]
    minutes: f64,
    /// Client threads calling the APIs back to back.
    #[arg(long, default_value_t = 8)]
    clients: usize,
    /// Files the editor changes per second.
    #[arg(long, default_value_t = 5.0)]
    edits_per_sec: f64,
    /// Minutes between settle points (rg comparison and /api/check).
    #[arg(long, default_value_t = 5.0)]
    settle_every: f64,
    /// A canary not seen in this many seconds is late.
    #[arg(long, default_value_t = 30)]
    max_canary_secs: u64,
    /// The server saves its index after this many applied changes.
    #[arg(long, default_value_t = 2000)]
    save_after_updates: u64,
    /// The server binary (default: next to this example's folder).
    #[arg(long)]
    server: Option<PathBuf>,
    #[arg(long, default_value = "rg")]
    rg: String,
    /// Seed for the editor's and clients' choices.
    #[arg(long, default_value_t = 1)]
    seed: u64,
    #[arg(long)]
    markdown: Option<PathBuf>,
    #[arg(long)]
    json: Option<PathBuf>,
}

/// Text searches compared with rg at each settle point (walked to their
/// last hit, so none has so many hits that it meets the match budget), and
/// part of the clients' mix.
const TEXT: &[&str] = &[
    "spawn_blocking",
    "JoinHandle",
    "select_related",
    "get_or_create",
    "Semaphore",
    "async",
    "import",
];
/// Common words for the clients only: they meet the match budget, which
/// is what a broad search does.
const COMMON: &[&str] = &["self", "return", "test", "the"];
const REGEX: &[&str] = &[
    r"fn\s+\w+_blocking",
    r"class \w+Error\(",
    r"def test_\w+\(self\):",
    r"^use tokio::",
    r"raise \w+\(",
];
const SYMBOLS: &[&str] = &[
    "Runtime",
    "QuerySet",
    "spawn",
    "Model",
    "Mutex",
    "HttpResponse",
    "Builder",
];
const REFS: &[&str] = &[
    "spawn_blocking",
    "QuerySet",
    "JoinHandle",
    "Mutex",
    "reverse",
];

/// (API, weight) for the clients' mix.
const MIX: &[(&str, u32)] = &[
    ("rest_text", 12),
    ("rest_common", 4),
    ("rest_regex", 8),
    ("rest_symbols", 8),
    ("rest_references", 6),
    ("rest_walk", 4),
    ("rest_symbols_api", 6),
    ("rest_file", 4),
    ("mcp_text", 8),
    ("mcp_regex", 4),
    ("mcp_symbols", 4),
    ("mcp_references", 3),
    ("mcp_read_file", 3),
    ("mcp_index_status", 2),
];

/// A small deterministic generator (no extra dependency).
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

#[derive(Default)]
struct ApiStats {
    calls: u64,
    errors: u64,
    busy: u64,
    latencies: Vec<Duration>,
    /// The first few errors, for the report.
    samples: Vec<String>,
}

#[derive(Default)]
struct Shared {
    apis: BTreeMap<&'static str, ApiStats>,
    /// Latencies of the current minute, every API together.
    minute: Vec<Duration>,
    /// Page walks during which the index changed and that listed a hit
    /// twice or ended off `total_matches`: offset paging is only stable
    /// while the index stands still (a documented limitation).
    walks_moved: u64,
    walks_moved_samples: Vec<String>,
}

/// A change the canary checker waits for: `present` after a write, gone
/// after a delete.
struct Canary {
    word: String,
    present: bool,
    at: Instant,
}

#[derive(Default)]
struct Canaries {
    pending: VecDeque<Canary>,
    seen: Vec<Duration>,
    late: Vec<String>,
}

#[derive(Serialize, Clone)]
struct Sample {
    secs: f64,
    rss_anon_mb: Option<f64>,
    pending: Option<u64>,
    p50_ms: f64,
    p99_ms: f64,
    calls: usize,
}

#[derive(Serialize)]
struct Settle {
    at_secs: f64,
    settle_secs: f64,
    queries: usize,
    rg_differences: Vec<String>,
    check_secs: f64,
    check_problems: Vec<String>,
    /// Client latency p99 while the check ran.
    p99_during_check_ms: f64,
}

#[derive(Serialize)]
struct ApiReport {
    api: String,
    calls: u64,
    errors: u64,
    busy: u64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
    error_samples: Vec<String>,
}

#[derive(Serialize)]
struct Report {
    files_copied: usize,
    minutes: f64,
    edits: u64,
    apis: Vec<ApiReport>,
    canaries_seen: usize,
    canary_p50_secs: f64,
    canary_p99_secs: f64,
    canary_max_secs: f64,
    canaries_late: Vec<String>,
    /// Page walks that moved because the index changed between pages.
    walks_moved: u64,
    walks_moved_samples: Vec<String>,
    settles: Vec<Settle>,
    rss_anon_start_mb: Option<f64>,
    rss_anon_end_mb: Option<f64>,
    rss_anon_max_mb: Option<f64>,
    /// Least-squares slope of RssAnon over the second half of the run, MB
    /// per hour. Reported, not judged: a short run's slope is mostly noise.
    rss_anon_slope_mb_per_hour: Option<f64>,
    crashed: bool,
    samples: Vec<Sample>,
}

fn pct(v: &[Duration], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mut s: Vec<f64> = v.iter().map(|d| d.as_secs_f64() * 1000.0).collect();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let i = ((p / 100.0) * s.len() as f64).ceil() as usize;
    s[i.clamp(1, s.len()) - 1]
}

fn rss_anon_mb(pid: u32) -> Option<f64> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = s.lines().find(|l| l.starts_with("RssAnon:"))?;
    let kb: f64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024.0)
}

fn copy_tree(from: &Path, to: &Path) -> Result<usize> {
    let mut n = 0;
    for e in walkdir::WalkDir::new(from)
        .into_iter()
        .filter_entry(|e| e.file_name() != ".git")
        .flatten()
    {
        let rel = e.path().strip_prefix(from)?;
        let target = to.join(rel);
        if e.file_type().is_dir() {
            std::fs::create_dir_all(&target)?;
        } else if e.file_type().is_file() {
            std::fs::copy(e.path(), &target)?;
            n += 1;
        }
    }
    Ok(n)
}

/// The run's shared handles.
struct Run {
    base: String,
    tree: PathBuf,
    /// Display paths of a few files every client may read.
    readable: Vec<String>,
    shared: Mutex<Shared>,
    stop: AtomicBool,
}

impl Run {
    fn record(&self, api: &'static str, took: Duration, outcome: Result<u16, String>) {
        let mut s = self.shared.lock().unwrap();
        s.minute.push(took);
        let a = s.apis.entry(api).or_default();
        a.calls += 1;
        match outcome {
            Ok(200) => a.latencies.push(took),
            Ok(429) => a.busy += 1,
            Ok(code) => {
                a.errors += 1;
                if a.samples.len() < 5 {
                    a.samples.push(format!("HTTP {code}"));
                }
            }
            Err(e) => {
                a.errors += 1;
                if a.samples.len() < 5 {
                    a.samples.push(e);
                }
            }
        }
    }
}

fn search_params(q: &str, mode: &str, max: usize, offset: usize) -> Vec<(String, String)> {
    let mut p = vec![
        ("q".to_string(), q.to_string()),
        ("max".to_string(), max.to_string()),
        ("offset".to_string(), offset.to_string()),
    ];
    if mode != "text" {
        p.push((mode.to_string(), "true".to_string()));
    }
    p
}

/// A hit: display path and line number.
type Hit = (String, usize);

/// Every hit of a REST search, page by page: (display path, line), and a
/// problem if a hit repeats or the walk does not end at `total_matches`.
fn walk(
    http: &reqwest::blocking::Client,
    base: &str,
    q: &str,
    mode: &str,
    page: usize,
) -> Result<(Vec<Hit>, Option<String>)> {
    let mut all = Vec::new();
    let mut seen = BTreeSet::new();
    let mut total = None;
    loop {
        let v: Value = http
            .get(format!("{base}/api/search"))
            .query(&search_params(q, mode, page, all.len()))
            .send()?
            .error_for_status()?
            .json()?;
        let results = v["results"].as_array().cloned().unwrap_or_default();
        total = v["total_matches"].as_u64().or(total);
        for r in &results {
            let hit = (
                r["file_path"].as_str().unwrap_or_default().to_string(),
                r["line_number"].as_u64().unwrap_or(0) as usize,
            );
            if !seen.insert(hit.clone()) {
                return Ok((
                    all,
                    Some(format!("{q:?}: {}:{} listed twice", hit.0, hit.1)),
                ));
            }
            all.push(hit);
        }
        if results.is_empty() || !v["has_more"].as_bool().unwrap_or(false) {
            break;
        }
        if all.len() > 2_000_000 {
            bail!("{q:?}: the walk does not end");
        }
    }
    let problem = match total {
        Some(t) if t as usize != all.len() => Some(format!(
            "{q:?}: total_matches {t}, the walk listed {}",
            all.len()
        )),
        _ => None,
    };
    Ok((all, problem))
}

fn mcp(
    http: &reqwest::blocking::Client,
    base: &str,
    tool: &str,
    args: Value,
) -> Result<u16, String> {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": tool, "arguments": args}});
    let r = http
        .post(format!("{base}/mcp"))
        .json(&body)
        .send()
        .map_err(|e| e.to_string())?;
    let status = r.status().as_u16();
    if status != 200 {
        return Ok(status);
    }
    let v: Value = r.json().map_err(|e| e.to_string())?;
    if v.get("error").is_some() || v["result"]["isError"].as_bool() == Some(true) {
        return Err(format!(
            "{tool}: {}",
            v.to_string().chars().take(200).collect::<String>()
        ));
    }
    Ok(200)
}

fn client_loop(run: Arc<Run>, seed: u64) {
    let http = client(Duration::from_secs(120));
    let mut rng = Rng(seed);
    let total: u32 = MIX.iter().map(|m| m.1).sum();
    let pick = |rng: &mut Rng, v: &[&'static str]| v[rng.below(v.len())];
    while !run.stop.load(Ordering::Relaxed) {
        let mut roll = (rng.next() % total as u64) as u32;
        let api = MIX
            .iter()
            .find(|(_, w)| {
                if roll < *w {
                    true
                } else {
                    roll -= w;
                    false
                }
            })
            .unwrap()
            .0;
        let base = &run.base;
        let t0 = Instant::now();
        let get = |path: &str, params: Vec<(String, String)>| -> Result<u16, String> {
            http.get(format!("{base}{path}"))
                .query(&params)
                .send()
                .map(|r| r.status().as_u16())
                .map_err(|e| e.to_string())
        };
        let outcome = match api {
            "rest_text" => get(
                "/api/search",
                search_params(pick(&mut rng, TEXT), "text", 50, 0),
            ),
            "rest_common" => get(
                "/api/search",
                search_params(pick(&mut rng, COMMON), "text", 50, 0),
            ),
            "rest_regex" => get(
                "/api/search",
                search_params(pick(&mut rng, REGEX), "regex", 50, 0),
            ),
            "rest_symbols" => get(
                "/api/search",
                search_params(pick(&mut rng, SYMBOLS), "symbols", 50, 0),
            ),
            "rest_references" => get(
                "/api/search",
                search_params(pick(&mut rng, REFS), "references", 50, 0),
            ),
            "rest_walk" => {
                let q = pick(&mut rng, &TEXT[..5]);
                let before = index_updated_at(&http, base);
                match walk(&http, base, q, "text", 200) {
                    Ok((_, None)) => Ok(200),
                    // The index changed between pages: report apart.
                    Ok((_, Some(p))) if index_updated_at(&http, base) != before => {
                        let mut s = run.shared.lock().unwrap();
                        s.walks_moved += 1;
                        if s.walks_moved_samples.len() < 5 {
                            s.walks_moved_samples.push(p);
                        }
                        Ok(200)
                    }
                    Ok((_, Some(p))) => Err(p),
                    Err(e) => Err(e.to_string()),
                }
            }
            "rest_symbols_api" => get(
                "/api/symbols",
                vec![("q".into(), pick(&mut rng, SYMBOLS).into())],
            ),
            "rest_file" => match run.readable.get(rng.below(run.readable.len())) {
                Some(f) => get("/api/file", vec![("file".into(), f.clone())]),
                None => Ok(200),
            },
            "mcp_text" => mcp(
                &http,
                base,
                "search_code",
                json!({"query": pick(&mut rng, TEXT), "mode": "text"}),
            ),
            "mcp_regex" => mcp(
                &http,
                base,
                "search_code",
                json!({"query": pick(&mut rng, REGEX), "mode": "regex"}),
            ),
            "mcp_symbols" => mcp(
                &http,
                base,
                "search_code",
                json!({"query": pick(&mut rng, SYMBOLS), "mode": "symbols"}),
            ),
            "mcp_references" => mcp(
                &http,
                base,
                "search_code",
                json!({"query": pick(&mut rng, REFS), "mode": "references"}),
            ),
            "mcp_read_file" => match run.readable.get(rng.below(run.readable.len())) {
                Some(f) => mcp(&http, base, "read_file", json!({"path": f})),
                None => Ok(200),
            },
            "mcp_index_status" => mcp(&http, base, "index_status", json!({})),
            _ => unreachable!(),
        };
        run.record(api, t0.elapsed(), outcome);
    }
}

/// Changes files at `rate` a second while not paused, each with a canary.
struct Editor {
    tree: PathBuf,
    /// Existing `.rs` and `.py` files it may append to.
    files: Vec<PathBuf>,
    /// Files it created and may delete or rename.
    created: Vec<PathBuf>,
    rng: Rng,
    next: u64,
}

impl Editor {
    fn word(&mut self) -> String {
        self.next += 1;
        format!("soakcanary{}x{}", self.next, self.rng.next() % 1000)
    }

    /// One change; the canaries it creates.
    fn step(&mut self) -> Result<Vec<Canary>> {
        let now = Instant::now();
        let roll = self.rng.below(100);
        let mut out = Vec::new();
        if roll < 55 && !self.files.is_empty() {
            let f = self.files[self.rng.below(self.files.len())].clone();
            let w = self.word();
            let comment = if f.extension().is_some_and(|e| e == "py") {
                "#"
            } else {
                "//"
            };
            let mut text = std::fs::read_to_string(&f).unwrap_or_default();
            if !text.ends_with('\n') && !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&format!("{comment} {w}\n"));
            std::fs::write(&f, text)?;
            out.push(Canary {
                word: w,
                present: true,
                at: now,
            });
        } else if roll < 80 || self.created.is_empty() {
            let w = self.word();
            let dir = self.tree.join("_soak").join(format!("d{}", self.next % 20));
            std::fs::create_dir_all(&dir)?;
            let f = dir.join(format!("f{}.rs", self.next));
            std::fs::write(&f, format!("pub fn {w}() -> u32 {{ {} }}\n", self.next))?;
            self.created.push(f);
            out.push(Canary {
                word: w,
                present: true,
                at: now,
            });
        } else if roll < 92 {
            let i = self.rng.below(self.created.len());
            let f = self.created.swap_remove(i);
            let text = std::fs::read_to_string(&f).unwrap_or_default();
            std::fs::remove_file(&f)?;
            if let Some(w) = text
                .split_whitespace()
                .find(|t| t.starts_with("soakcanary"))
            {
                let w = w.trim_end_matches("()").to_string();
                out.push(Canary {
                    word: w,
                    present: false,
                    at: now,
                });
            }
        } else {
            let i = self.rng.below(self.created.len());
            let from = self.created[i].clone();
            // A fresh number: two renames in a row must not pick the same
            // name, or the second overwrites the first's file.
            self.next += 1;
            let to = from.with_file_name(format!("r{}.rs", self.next));
            std::fs::rename(&from, &to)?;
            self.created[i] = to;
        }
        Ok(out)
    }
}

/// When the watcher last changed the index (`/api/status`), to tell
/// whether the index changed during a page walk.
fn index_updated_at(http: &reqwest::blocking::Client, base: &str) -> Option<u64> {
    http.get(format!("{base}/api/status"))
        .send()
        .and_then(|r| r.json::<Value>())
        .ok()
        .and_then(|v| v["index"]["updated_at_ms"].as_u64())
}

/// `/api/status`'s count of watcher changes not applied yet. The field is
/// left out when zero, so a present `index` object without it means 0.
fn pending_changes(status: &Value) -> Option<u64> {
    let index = status.get("index")?.as_object()?;
    Some(
        index
            .get("pending_changes")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    )
}

/// Searches for the oldest pending canaries until each is seen (or gone).
fn canary_loop(run: Arc<Run>, canaries: Arc<Mutex<Canaries>>, max: Duration) {
    let http = client(Duration::from_secs(60));
    while !run.stop.load(Ordering::Relaxed) {
        let batch: Vec<(String, bool, Instant)> = {
            let c = canaries.lock().unwrap();
            c.pending
                .iter()
                .take(16)
                .map(|c| (c.word.clone(), c.present, c.at))
                .collect()
        };
        let mut done = Vec::new();
        for (word, present, at) in batch {
            let found = http
                .get(format!("{}/api/search", run.base))
                .query(&[("q", word.as_str()), ("max", "5")])
                .send()
                .and_then(|r| r.json::<Value>())
                .ok()
                .and_then(|v| {
                    v["results"]
                        .as_array()
                        .map(|a| a.iter().any(|r| r["line_number"].as_u64().unwrap_or(0) > 0))
                });
            match found {
                Some(f) if f == present => done.push((word, Some(at.elapsed()))),
                _ if at.elapsed() > max => done.push((word, None)),
                _ => {}
            }
        }
        {
            let mut c = canaries.lock().unwrap();
            for (word, took) in done {
                c.pending.retain(|p| p.word != word);
                match took {
                    Some(d) => c.seen.push(d),
                    None => c.late.push(word),
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// rg's lines for a text query: (display path, line), from `cwd`.
fn rg_lines(
    rg: &str,
    cwd: &Path,
    root: &str,
    q: &str,
    regex: bool,
) -> Result<BTreeSet<(String, usize)>> {
    let mut cmd = std::process::Command::new(rg);
    cmd.current_dir(cwd)
        .args(["--json", "--no-config", "-uu", "--crlf", "--no-messages"]);
    if !regex {
        cmd.args(["-F", "-i"]);
    }
    cmd.args(["-e", q, "--", root]);
    let out = cmd.output().with_context(|| format!("running {rg}"))?;
    let mut set = BTreeSet::new();
    for line in out.stdout.split(|b| *b == b'\n') {
        let Ok(v) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if v["type"] == "match" {
            if let (Some(p), Some(n)) = (
                v["data"]["path"]["text"].as_str(),
                v["data"]["line_number"].as_u64(),
            ) {
                set.insert((p.to_string(), n as usize));
            }
        }
    }
    Ok(set)
}

fn settle(
    run: &Run,
    server: &Server,
    args: &Args,
    paused: &AtomicBool,
    t0: Instant,
) -> Result<Settle> {
    paused.store(true, Ordering::Relaxed);
    let started = Instant::now();
    let http = client(Duration::from_secs(600));
    // Nothing pending, twice in a row.
    let mut quiet = 0;
    while quiet < 2 {
        std::thread::sleep(Duration::from_millis(500));
        let pending = http
            .get(format!("{}/api/status", run.base))
            .send()
            .and_then(|r| r.json::<Value>())
            .ok()
            .and_then(|v| pending_changes(&v));
        quiet = if pending == Some(0) { quiet + 1 } else { 0 };
        if started.elapsed() > Duration::from_secs(600) {
            bail!("changes still pending after 10 minutes");
        }
    }
    let settle_secs = started.elapsed().as_secs_f64();
    let cwd = run.tree.parent().unwrap();
    let root = run.tree.file_name().unwrap().to_string_lossy().into_owned();
    let mut differences = Vec::new();
    let mut queries = 0;
    for (q, regex) in TEXT
        .iter()
        .map(|q| (*q, false))
        .chain(REGEX.iter().map(|q| (*q, true)))
    {
        queries += 1;
        let (hits, problem) = walk(
            &http,
            &run.base,
            q,
            if regex { "regex" } else { "text" },
            1000,
        )?;
        differences.extend(problem);
        let fcs: BTreeSet<(String, usize)> = hits.into_iter().filter(|h| h.1 > 0).collect();
        let rg = rg_lines(&args.rg, cwd, &root, q, regex)?;
        if fcs != rg {
            let missing: Vec<_> = rg.difference(&fcs).take(3).collect();
            let extra: Vec<_> = fcs.difference(&rg).take(3).collect();
            differences.push(format!(
                "{q:?}: rg {} lines, fcs {}; missing {missing:?} extra {extra:?}",
                rg.len(),
                fcs.len()
            ));
        }
    }
    // The check, while the clients keep searching.
    let before = run.shared.lock().unwrap().minute.len();
    let c0 = Instant::now();
    let report = server.check();
    let check_secs = c0.elapsed().as_secs_f64();
    let during: Vec<Duration> = run.shared.lock().unwrap().minute[before..].to_vec();
    let check_problems = match report {
        Ok(r) if r.problems() == 0 => Vec::new(),
        Ok(r) => r
            .invariants
            .iter()
            .map(|(k, n)| format!("invariants.{k}: {n}"))
            .chain(r.content.iter().map(|(k, n)| format!("content.{k}: {n}")))
            .chain(
                r.discovery
                    .iter()
                    .map(|(k, n)| format!("discovery.{k}: {n}")),
            )
            .filter(|l| !l.ends_with(": 0"))
            .collect(),
        Err(e) => vec![format!("the check failed: {e}")],
    };
    paused.store(false, Ordering::Relaxed);
    Ok(Settle {
        at_secs: t0.elapsed().as_secs_f64(),
        settle_secs,
        queries,
        rg_differences: differences,
        check_secs,
        check_problems,
        p99_during_check_ms: pct(&during, 99.0),
    })
}

fn main() -> Result<()> {
    let args = Args::parse();
    let server_bin = match &args.server {
        Some(p) => p.clone(),
        None => {
            let exe = std::env::current_exe()?;
            let bin_dir = exe.parent().and_then(Path::parent).context("exe path")?;
            bin_dir.join(format!(
                "fast_code_search_server{}",
                std::env::consts::EXE_SUFFIX
            ))
        }
    };
    if !server_bin.exists() {
        bail!(
            "no server binary at {} (cargo build --release --bins)",
            server_bin.display()
        );
    }
    let tree = args.dir.join("tree");
    let _ = std::fs::remove_dir_all(&args.dir);
    std::fs::create_dir_all(&tree)?;
    let mut copied = 0;
    for c in &args.corpus {
        let name = c.file_name().context("corpus folder name")?;
        copied += copy_tree(c, &tree.join(name))?;
    }
    let tree = tree.canonicalize()?;
    eprintln!("copied {copied} files into {}", tree.display());

    let port = free_port()?;
    let index = args.dir.join("index.bin");
    let config = format!(
        "[server]\nenable_grpc = false\nweb_address = \"127.0.0.1:{port}\"\n\n\
         [indexer]\npaths = [{tree:?}]\nindex_path = {index:?}\nwatch = true\n\
         save_after_updates = {save}\n",
        tree = tree.to_string_lossy(),
        index = index.to_string_lossy(),
        save = args.save_after_updates,
    );
    let server = Server::spawn(
        &server_bin,
        &args.dir,
        port,
        &config,
        &args.dir.join("server.log"),
    )?;
    server.wait_settled(Duration::from_secs(3600))?;
    eprintln!("indexed in {:.1} s", server.started.elapsed().as_secs_f64());

    let root_name = tree.file_name().unwrap().to_string_lossy().into_owned();
    let mut editable = Vec::new();
    let mut readable = Vec::new();
    for e in walkdir::WalkDir::new(&tree).into_iter().flatten() {
        let ext = e.path().extension().and_then(|x| x.to_str()).unwrap_or("");
        if e.file_type().is_file() && matches!(ext, "rs" | "py") {
            if readable.len() < 50 && editable.len() % 97 == 0 {
                let rel = e
                    .path()
                    .strip_prefix(&tree)?
                    .to_string_lossy()
                    .replace('\\', "/");
                readable.push(format!("{root_name}/{rel}"));
            }
            editable.push(e.path().to_path_buf());
        }
    }

    let run = Arc::new(Run {
        base: server.base.clone(),
        tree: tree.clone(),
        readable,
        shared: Mutex::new(Shared::default()),
        stop: AtomicBool::new(false),
    });
    let paused = Arc::new(AtomicBool::new(false));
    let canaries = Arc::new(Mutex::new(Canaries::default()));
    let edits = Arc::new(AtomicU64::new(0));
    let samples = Arc::new(Mutex::new(Vec::<Sample>::new()));
    let t0 = Instant::now();

    let mut threads = Vec::new();
    for i in 0..args.clients {
        let run = run.clone();
        let seed = args.seed.wrapping_mul(1000) + i as u64;
        threads.push(std::thread::spawn(move || client_loop(run, seed)));
    }
    {
        let (run, c) = (run.clone(), canaries.clone());
        let max = Duration::from_secs(args.max_canary_secs);
        threads.push(std::thread::spawn(move || canary_loop(run, c, max)));
    }
    {
        let (run, paused, c, edits) =
            (run.clone(), paused.clone(), canaries.clone(), edits.clone());
        let mut editor = Editor {
            tree: tree.clone(),
            files: editable,
            created: Vec::new(),
            rng: Rng(args.seed ^ 0x5eed),
            next: 0,
        };
        let gap = Duration::from_secs_f64(1.0 / args.edits_per_sec.max(0.01));
        threads.push(std::thread::spawn(move || {
            while !run.stop.load(Ordering::Relaxed) {
                if !paused.load(Ordering::Relaxed) {
                    match editor.step() {
                        Ok(new) => {
                            edits.fetch_add(1, Ordering::Relaxed);
                            c.lock().unwrap().pending.extend(new);
                        }
                        Err(e) => eprintln!("editor: {e}"),
                    }
                }
                std::thread::sleep(gap);
            }
        }));
    }
    {
        let (run, samples) = (run.clone(), samples.clone());
        let pid = server.pid;
        threads.push(std::thread::spawn(move || {
            let http = client(Duration::from_secs(30));
            let mut last = Instant::now();
            while !run.stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(5));
                let pending = http
                    .get(format!("{}/api/status", run.base))
                    .send()
                    .and_then(|r| r.json::<Value>())
                    .ok()
                    .and_then(|v| pending_changes(&v));
                let lat = if last.elapsed() >= Duration::from_secs(60) {
                    last = Instant::now();
                    std::mem::take(&mut run.shared.lock().unwrap().minute)
                } else {
                    run.shared.lock().unwrap().minute.clone()
                };
                samples.lock().unwrap().push(Sample {
                    secs: t0.elapsed().as_secs_f64(),
                    rss_anon_mb: rss_anon_mb(pid),
                    pending,
                    p50_ms: pct(&lat, 50.0),
                    p99_ms: pct(&lat, 99.0),
                    calls: lat.len(),
                });
            }
        }));
    }

    let end = t0 + Duration::from_secs_f64(args.minutes * 60.0);
    let every = Duration::from_secs_f64(args.settle_every * 60.0);
    let mut next_settle = t0 + every;
    let mut settles = Vec::new();
    let mut crashed = false;
    while Instant::now() < end {
        std::thread::sleep(Duration::from_secs(1));
        if server.crashed() {
            crashed = true;
            break;
        }
        if Instant::now() >= next_settle && next_settle + every / 2 < end {
            let s = settle(&run, &server, &args, &paused, t0)?;
            eprintln!(
                "settle at {:.0} s: {} rg differences, {} check problems",
                s.at_secs,
                s.rg_differences.len(),
                s.check_problems.len()
            );
            settles.push(s);
            next_settle = Instant::now() + every;
        }
    }
    if !crashed {
        settles.push(settle(&run, &server, &args, &paused, t0)?);
        paused.store(true, Ordering::Relaxed);
        // The last canaries.
        let wait = Instant::now();
        while !canaries.lock().unwrap().pending.is_empty()
            && wait.elapsed() < Duration::from_secs(args.max_canary_secs + 5)
        {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    run.stop.store(true, Ordering::Relaxed);
    for t in threads {
        let _ = t.join();
    }
    crashed |= server.crashed();
    let _ = server.stop();

    let shared = run.shared.lock().unwrap();
    let apis: Vec<ApiReport> = shared
        .apis
        .iter()
        .map(|(k, a)| ApiReport {
            api: k.to_string(),
            calls: a.calls,
            errors: a.errors,
            busy: a.busy,
            p50_ms: pct(&a.latencies, 50.0),
            p95_ms: pct(&a.latencies, 95.0),
            p99_ms: pct(&a.latencies, 99.0),
            max_ms: pct(&a.latencies, 100.0),
            error_samples: a.samples.clone(),
        })
        .collect();
    let c = canaries.lock().unwrap();
    let mut late = c.late.clone();
    late.extend(c.pending.iter().map(|p| p.word.clone()));
    let samples = samples.lock().unwrap().clone();
    // The slope leaves out the first half: memory climbs while caches and
    // allocator arenas warm up, and that is not a leak.
    let half = samples.last().map_or(0.0, |s| s.secs) / 2.0;
    let rss: Vec<(f64, f64)> = samples
        .iter()
        .filter(|s| s.secs >= half)
        .filter_map(|s| s.rss_anon_mb.map(|m| (s.secs, m)))
        .collect();
    let slope = (rss.len() >= 3).then(|| {
        let n = rss.len() as f64;
        let (sx, sy) = rss.iter().fold((0.0, 0.0), |a, p| (a.0 + p.0, a.1 + p.1));
        let (mx, my) = (sx / n, sy / n);
        let (num, den) = rss.iter().fold((0.0, 0.0), |a, p| {
            (a.0 + (p.0 - mx) * (p.1 - my), a.1 + (p.0 - mx).powi(2))
        });
        if den == 0.0 {
            0.0
        } else {
            num / den * 3600.0
        }
    });
    let report = Report {
        files_copied: copied,
        minutes: t0.elapsed().as_secs_f64() / 60.0,
        edits: edits.load(Ordering::Relaxed),
        apis,
        canaries_seen: c.seen.len(),
        canary_p50_secs: pct(&c.seen, 50.0) / 1000.0,
        canary_p99_secs: pct(&c.seen, 99.0) / 1000.0,
        canary_max_secs: pct(&c.seen, 100.0) / 1000.0,
        canaries_late: late,
        walks_moved: shared.walks_moved,
        walks_moved_samples: shared.walks_moved_samples.clone(),
        settles,
        rss_anon_start_mb: rss.first().map(|p| p.1),
        rss_anon_end_mb: rss.last().map(|p| p.1),
        rss_anon_max_mb: rss.iter().map(|p| p.1).reduce(f64::max),
        rss_anon_slope_mb_per_hour: slope,
        crashed,
        samples,
    };
    drop(c);
    drop(shared);

    let md = markdown(&report);
    eprintln!("{md}");
    if let Some(p) = &args.markdown {
        std::fs::write(p, &md)?;
    }
    if let Some(p) = &args.json {
        std::fs::write(p, serde_json::to_vec_pretty(&report)?)?;
    }
    let mut failures = Vec::new();
    let errors: u64 = report.apis.iter().map(|a| a.errors).sum();
    if errors > 0 {
        failures.push(format!("{errors} calls failed"));
    }
    if !report.canaries_late.is_empty() {
        failures.push(format!("{} canaries late", report.canaries_late.len()));
    }
    let diffs: usize = report.settles.iter().map(|s| s.rg_differences.len()).sum();
    if diffs > 0 {
        failures.push(format!("{diffs} differences from rg"));
    }
    let problems: usize = report.settles.iter().map(|s| s.check_problems.len()).sum();
    if problems > 0 {
        failures.push(format!("{problems} check problems"));
    }
    if report.crashed {
        failures.push("the server crashed".into());
    }
    if !failures.is_empty() {
        bail!("soak failed: {}", failures.join(", "));
    }
    Ok(())
}

fn markdown(r: &Report) -> String {
    let mut s = format!(
        "## Soak: {:.1} minutes, {} files, {} edits\n\n\
         | API | Calls | Errors | Busy | p50 | p95 | p99 | Max |\n|---|---|---|---|---|---|---|---|\n",
        r.minutes, r.files_copied, r.edits
    );
    for a in &r.apis {
        s.push_str(&format!(
            "| {} | {} | {} | {} | {:.1} ms | {:.1} ms | {:.1} ms | {:.1} ms |\n",
            a.api, a.calls, a.errors, a.busy, a.p50_ms, a.p95_ms, a.p99_ms, a.max_ms
        ));
    }
    s.push_str(&format!(
        "\nCanaries: {} seen, p50 {:.2} s, p99 {:.2} s, max {:.2} s, {} late.\n",
        r.canaries_seen,
        r.canary_p50_secs,
        r.canary_p99_secs,
        r.canary_max_secs,
        r.canaries_late.len()
    ));
    let walks = r
        .apis
        .iter()
        .find(|a| a.api == "rest_walk")
        .map_or(0, |a| a.calls);
    s.push_str(&format!(
        "Page walks the index changed under: {} of {walks} listed a hit twice or ended off the total (offset paging is stable only while the index stands still; not counted as errors).\n",
        r.walks_moved
    ));
    for w in &r.walks_moved_samples {
        s.push_str(&format!("  - {w}\n"));
    }
    let mb = |v: Option<f64>| v.map_or("–".into(), |m| format!("{m:.0} MB"));
    s.push_str(&format!(
        "Server memory (RssAnon): start {}, end {}, max {}, slope over the second half {}.\n\n",
        mb(r.rss_anon_start_mb),
        mb(r.rss_anon_end_mb),
        mb(r.rss_anon_max_mb),
        r.rss_anon_slope_mb_per_hour
            .map_or("–".into(), |v| format!("{v:+.0} MB/hour"))
    ));
    s.push_str("| Settle at | Settled in | Searches vs rg | Differences | Check | Problems | p99 during check |\n|---|---|---|---|---|---|---|\n");
    for st in &r.settles {
        s.push_str(&format!(
            "| {:.0} s | {:.1} s | {} | {} | {:.1} s | {} | {:.0} ms |\n",
            st.at_secs,
            st.settle_secs,
            st.queries,
            st.rg_differences.len(),
            st.check_secs,
            st.check_problems.len(),
            st.p99_during_check_ms
        ));
    }
    for st in &r.settles {
        for d in st.rg_differences.iter().chain(&st.check_problems).take(10) {
            s.push_str(&format!("\n- {d}"));
        }
    }
    for a in &r.apis {
        for e in &a.error_samples {
            s.push_str(&format!("\n- {}: {e}", a.api));
        }
    }
    if !r.canaries_late.is_empty() {
        s.push_str(&format!(
            "\n- late canaries: {:?}",
            &r.canaries_late[..r.canaries_late.len().min(10)]
        ));
    }
    s.push('\n');
    s
}
