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
//!   page by page to its end, `/api/symbols`, `/api/file`), the import
//!   graph (`/api/dependencies`, `/api/dependents`,
//!   `/api/graph/neighborhood`, MCP `file_dependencies` and
//!   `dependency_overview`), gRPC (`Search` as text, regex and symbols, on
//!   the web port: the server runs with `single_port`), branch folders
//!   (`branch:` searches through REST and MCP, `/api/branches`, MCP
//!   `list_branches`) and MCP (`search_code` in every mode, `read_file`,
//!   `index_status`). Every call is timed per API; any answer other than
//!   200 is an error (429 "busy", gRPC `RESOURCE_EXHAUSTED`, is counted
//!   apart). A page walk must list no hit twice and end where
//!   `total_matches` says.
//! - **Branch folders** (`--branches N`, default 3): the tree is the base
//!   of a branch layout whose branch root, `branches/`, holds N fixed
//!   branches (`static-1`...: copies of a few base files, each with a new
//!   first line, so lines move) and branches the editor adds, edits,
//!   renames and removes (`dyn-...`). The branch root is not watched; the
//!   server rescans it every `--branch-rescan-secs`.
//! - **An editor** changes `--edits-per-sec` files: appends a canary
//!   comment to an existing `.rs` or `.py` file (in one append, or a whole
//!   copy renamed over it), creates a file under `_soak/` that defines its
//!   canary as a function, renames or deletes one of those, or renames or
//!   deletes a whole `_soak/` folder. Every `--burst-every` seconds it adds
//!   `--burst-files` files in one new folder at once. One change in ten (with
//!   branches) is to a `dyn-` branch folder: a new one holding canary copies
//!   of three base files, a canary appended to a branch file, the folder
//!   renamed or removed. It never changes a line that was there at the
//!   start, nor a `static-` branch.
//! - **A canary checker** waits until every API agrees on each change: REST
//!   text search finds the canary in exactly the file it is in now (after
//!   a rename, only at the new path; after a delete, nowhere), and for a
//!   function, REST and MCP symbol search say the same. A branch canary is
//!   searched with `changed:*`, so it must be in exactly its branch file
//!   (after a rename, under the new branch name; after a removal, nowhere).
//!   One not agreed on within `--max-canary-secs` is late.
//! - **A steady checker** asks searches whose answer cannot change (seven
//!   words and five regexes compared with `rg` over the tree before the
//!   first change; `branch:static-N` searches compared with `rg` over the
//!   files the branches guide says that view covers; seven symbol and five
//!   reference searches compared with the server's own first answer),
//!   through REST, MCP and gRPC in turn, and the dependencies and
//!   dependents of a few files through REST (compared with the first
//!   answer), the whole time files change. Any other answer is a
//!   difference.
//! - **A sampler** records the server's own memory (`RssAnon`), its pending
//!   changes and each minute's latencies.
//!
//! Halfway between settle points, `GET /api/check?all=true` runs while
//! files change. Every `--settle-every` minutes, and at the end, the editor
//! pauses while the clients keep going. Once nothing is pending, a set of
//! searches is walked to its last hit and compared line for line with
//! `rg -F -i` over the same tree, and `GET /api/check?all=true` must find
//! nothing. Around every check, REST text search p95 is compared with the
//! p95 just before it: a check must not slow searches.
//!
//! The run fails (exit 1) on any error, a late canary, a steady or `rg`
//! difference, a check problem, searches slowed by a check, or a crash.
//! `--markdown` and `--json` write the report (the JSON has the time
//! series). `docs/book/src/benchmarks/soak.md` describes the profiles: a
//! short one in CI, long ones by hand.

#[path = "support/server.rs"]
mod server;

use anyhow::{bail, Context, Result};
use clap::Parser;
use fast_code_search::server::search_proto::{
    code_search_client::CodeSearchClient, SearchRequest as GrpcRequest,
};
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
    /// Seconds between bursts: `--burst-files` new files in one new folder
    /// at once (0 = none).
    #[arg(long, default_value_t = 60.0)]
    burst_every: f64,
    #[arg(long, default_value_t = 100)]
    burst_files: usize,
    /// A canary not seen in this many seconds is late.
    #[arg(long, default_value_t = 30)]
    max_canary_secs: u64,
    /// Fixed branch folders in a branch layout over the tree (0: no branch
    /// layout, and no branch traffic).
    #[arg(long, default_value_t = 3)]
    branches: usize,
    /// How often the server rescans the branch folders.
    #[arg(long, default_value_t = 2)]
    branch_rescan_secs: u64,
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
    ("grpc_text", 6),
    ("grpc_regex", 3),
    ("grpc_symbols", 3),
    ("rest_dependencies", 3),
    ("rest_dependents", 3),
    ("rest_neighborhood", 2),
    ("mcp_file_dependencies", 2),
    ("mcp_dependency_overview", 1),
    ("rest_branch_search", 4),
    ("mcp_branch_search", 2),
    ("rest_branches", 2),
    ("mcp_list_branches", 1),
];

/// gRPC: the generated client, on a runtime of the calling thread's own.
struct Grpc {
    rt: tokio::runtime::Runtime,
    base: String,
    client: Option<CodeSearchClient<tonic::transport::Channel>>,
}

impl Grpc {
    fn new(base: &str) -> Self {
        Grpc {
            rt: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a tokio runtime"),
            base: base.to_string(),
            client: None,
        }
    }

    /// One `Search` call: its lines (file-name matches left out) and how
    /// many results it streamed. `Err(Ok(code))` is a refusal with a gRPC
    /// status code, `Err(Err(text))` any other failure.
    fn search(
        &mut self,
        q: &str,
        mode: &str,
        max: usize,
    ) -> Result<(BTreeSet<Hit>, usize), Result<tonic::Code, String>> {
        if self.client.is_none() {
            let c = self
                .rt
                .block_on(CodeSearchClient::connect(self.base.clone()))
                .map_err(|e| Err(e.to_string()))?;
            self.client = Some(c.max_decoding_message_size(64 << 20));
        }
        let client = self.client.as_mut().unwrap();
        let req = GrpcRequest {
            query: q.to_string(),
            max_results: max as i32,
            is_regex: mode == "regex",
            symbols_only: mode == "symbols",
            references: mode == "references",
            ..Default::default()
        };
        self.rt.block_on(async {
            let mut stream = client
                .search(req)
                .await
                .map_err(|s| Ok(s.code()))?
                .into_inner();
            let mut hits = BTreeSet::new();
            let mut n = 0;
            while let Some(r) = stream.message().await.map_err(|s| Ok(s.code()))? {
                n += 1;
                if r.line_number > 0 {
                    hits.insert((r.file_path, r.line_number as usize));
                }
            }
            Ok((hits, n))
        })
    }

    /// A gRPC search for the clients' mix: 200, 429 when busy, or an error.
    fn call(&mut self, q: &str, mode: &str) -> Result<u16, String> {
        match self.search(q, mode, 50) {
            Ok(_) => Ok(200),
            Err(Ok(tonic::Code::ResourceExhausted)) => Ok(429),
            Err(Ok(code)) => {
                // A failed call can leave the channel broken: reconnect.
                self.client = None;
                Err(format!("gRPC {code:?}"))
            }
            Err(Err(e)) => {
                self.client = None;
                Err(e)
            }
        }
    }
}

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
    /// When each REST text search (`rest_text`) answered, and how long it
    /// took: to compare latency during a check with just before it.
    text: Vec<(Instant, Duration)>,
}

/// A change the canary checker waits for: the word in exactly one file,
/// `want`, or (after a delete) in none. A `def` canary is also a function
/// name, so symbol search must agree.
struct Canary {
    word: String,
    want: Option<String>,
    def: bool,
    /// Appended to the search: ` changed:*` for a canary in a branch
    /// folder (a search without a branch filter covers the base only).
    scope: &'static str,
    at: Instant,
}

/// A late canary, still watched: what the APIs said at the deadline,
/// and when (if ever) they agreed after it.
struct Late {
    canary: Canary,
    at_deadline: String,
    agreed_after: Option<Duration>,
    /// A later change to the same word (a rename, a delete) came before
    /// the APIs agreed: this one can no longer be watched.
    replaced_after: Option<Duration>,
}

impl Late {
    fn describe(&self) -> String {
        let c = &self.canary;
        let then = match (self.agreed_after, self.replaced_after) {
            (Some(d), _) => format!("agreed {:.1} s after the change", d.as_secs_f64()),
            (None, Some(d)) => format!(
                "not agreed when a later change replaced it {:.1} s after the change",
                d.as_secs_f64()
            ),
            (None, None) => "never agreed before the run ended".to_string(),
        };
        format!(
            "{} (want {:?}{}{}): at the deadline {}; {then}",
            c.word,
            c.want,
            if c.def { ", a function" } else { "" },
            c.scope,
            self.at_deadline,
        )
    }
}

#[derive(Default)]
struct Canaries {
    pending: VecDeque<Canary>,
    seen: Vec<Duration>,
    late: Vec<Late>,
    /// Canaries replaced by a later change to the same word before every
    /// API agreed on them (a file renamed twice in quick succession).
    superseded: u64,
}

#[derive(Serialize, Clone)]
struct Sample {
    secs: f64,
    rss_anon_mb: Option<f64>,
    pending: Option<u64>,
    /// Files in the index (`/api/status` `num_files`), to tell a server
    /// that grows from a tree that grows.
    files: Option<u64>,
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
    /// Searches whose first page was compared with a fresh build of the
    /// same disk, and those that came out in another order.
    ranked: usize,
    rank_differences: Vec<String>,
    check_secs: f64,
    check_problems: Vec<String>,
    /// Client latency p99 while the check ran.
    p99_during_check_ms: f64,
    /// REST text search p95 just before the check and while it ran.
    text_p95_before_check_ms: f64,
    text_searches_during_check: usize,
    text_p95_during_check_ms: f64,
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
    canaries_superseded: u64,
    /// Steady searches compared while files changed, through REST and MCP,
    /// and those whose answer was not the one from the start.
    steady_searches: usize,
    steady_rest: u64,
    steady_mcp: u64,
    steady_grpc: u64,
    steady_differences: u64,
    steady_samples: Vec<String>,
    checks_under_change: Vec<CheckUnderChange>,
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
    /// Display paths of files with imports or importers, for graph calls.
    graph_files: Vec<String>,
    /// The fixed branch folders' names (empty: no branch layout).
    static_branches: Vec<String>,
    shared: Mutex<Shared>,
    stop: AtomicBool,
}

impl Run {
    fn record(&self, api: &'static str, took: Duration, outcome: Result<u16, String>) {
        let mut s = self.shared.lock().unwrap();
        s.minute.push(took);
        let a = s.apis.entry(api).or_default();
        a.calls += 1;
        let text = api == "rest_text" && matches!(outcome, Ok(200));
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
        if text {
            s.text.push((Instant::now(), took));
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
    let mut grpc = Grpc::new(&run.base);
    let mut rng = Rng(seed);
    // Without a branch layout (or files in the graph), no such calls.
    let mix: Vec<(&'static str, u32)> = MIX
        .iter()
        .copied()
        .filter(|(api, _)| {
            !(run.static_branches.is_empty() && api.contains("branch"))
                && !(run.graph_files.is_empty()
                    && matches!(
                        *api,
                        "rest_dependencies"
                            | "rest_dependents"
                            | "rest_neighborhood"
                            | "mcp_file_dependencies"
                    ))
        })
        .collect();
    let total: u32 = mix.iter().map(|m| m.1).sum();
    let pick = |rng: &mut Rng, v: &[&'static str]| v[rng.below(v.len())];
    while !run.stop.load(Ordering::Relaxed) {
        let mut roll = (rng.next() % total as u64) as u32;
        let api = mix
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
                    // A walk with no reading on either side cannot tell, so
                    // it counts as moved too (reported, not failed).
                    Ok((_, Some(p)))
                        if before.is_none() || index_updated_at(&http, base) != before =>
                    {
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
            "grpc_text" => grpc.call(pick(&mut rng, TEXT), "text"),
            "grpc_regex" => grpc.call(pick(&mut rng, REGEX), "regex"),
            "grpc_symbols" => grpc.call(pick(&mut rng, SYMBOLS), "symbols"),
            "rest_dependencies" | "rest_dependents" | "rest_neighborhood" => {
                let f = run.graph_files[rng.below(run.graph_files.len())].clone();
                let path = match api {
                    "rest_dependencies" => "/api/dependencies",
                    "rest_dependents" => "/api/dependents",
                    _ => "/api/graph/neighborhood",
                };
                get(path, vec![("file".into(), f)])
            }
            "mcp_file_dependencies" => {
                let f = &run.graph_files[rng.below(run.graph_files.len())];
                mcp(&http, base, "file_dependencies", json!({"path": f}))
            }
            "mcp_dependency_overview" => mcp(&http, base, "dependency_overview", json!({})),
            "rest_branch_search" | "mcp_branch_search" => {
                let b = &run.static_branches[rng.below(run.static_branches.len())];
                let q = format!("{} branch:{b}", pick(&mut rng, TEXT));
                if api == "rest_branch_search" {
                    get("/api/search", search_params(&q, "text", 50, 0))
                } else {
                    mcp(
                        &http,
                        base,
                        "search_code",
                        json!({"query": q, "mode": "text"}),
                    )
                }
            }
            "rest_branches" => get("/api/branches", Vec::new()),
            "mcp_list_branches" => mcp(&http, base, "list_branches", json!({})),
            _ => unreachable!(),
        };
        run.record(api, t0.elapsed(), outcome);
    }
}

/// Branch folders the editor keeps at most, so the tree stays about the
/// same size however long the soak runs.
const MAX_DYN_BRANCHES: usize = 24;

/// Changes files at `rate` a second while not paused, each with a canary.
///
/// It never changes a line that was there at the start: it appends canary
/// comments to existing files (in one `O_APPEND` write, or a whole new copy
/// renamed over the file, so a reader never sees it half written) and
/// creates, renames and deletes files and folders of its own under
/// `_soak/`. So every search over the original text has one right answer
/// for the whole run, which the steady checker holds the server to.
struct Editor {
    tree: PathBuf,
    /// Where whole new copies are written before the rename (outside the
    /// tree, same file system).
    scratch: PathBuf,
    /// Existing `.rs` and `.py` files it may append to.
    files: Vec<PathBuf>,
    /// Files it created and may delete or rename, with each one's canary.
    created: Vec<(PathBuf, String)>,
    /// The branch root, with a branch layout.
    branch_root: Option<PathBuf>,
    /// Branch folders it made: name -> path inside the branch -> the
    /// canaries the file holds.
    dyn_branches: BTreeMap<String, BTreeMap<String, Vec<String>>>,
    rng: Rng,
    next: u64,
}

impl Editor {
    fn word(&mut self) -> String {
        self.next += 1;
        format!("soakcanary{}x{}", self.next, self.rng.next() % 1000)
    }

    fn display(&self, p: &Path) -> String {
        let root = self.tree.file_name().unwrap_or_default().to_string_lossy();
        let rel = p.strip_prefix(&self.tree).unwrap_or(p);
        format!("{root}/{}", rel.to_string_lossy().replace('\\', "/"))
    }

    fn canary(&self, word: String, at: Option<&Path>, def: bool) -> Canary {
        Canary {
            word,
            want: at.map(|p| self.display(p)),
            def,
            scope: "",
            at: Instant::now(),
        }
    }

    /// A new file under `dir` that defines its canary as a function.
    fn create_in(&mut self, dir: &Path) -> Result<Canary> {
        let w = self.word();
        std::fs::create_dir_all(dir)?;
        let f = dir.join(format!("f{}.rs", self.next));
        // Every new file calls `soak_shared`, so a references search for it
        // lists the editor's files (see `compare_ranking`).
        std::fs::write(
            &f,
            format!("pub fn {w}() -> u32 {{ soak_shared({}) }}\n", self.next),
        )?;
        self.created.push((f.clone(), w.clone()));
        Ok(self.canary(w, Some(&f), true))
    }

    /// `files` new files in one new folder, written back to back: what a
    /// checkout or an unpacked archive does.
    fn burst(&mut self, files: usize) -> Result<Vec<Canary>> {
        self.next += 1;
        let dir = self.tree.join("_soak").join(format!("burst{}", self.next));
        (0..files).map(|_| self.create_in(&dir)).collect()
    }

    /// A canary in branch `b`'s copy of `rel` (or, with `None`, gone).
    fn branch_canary(&self, word: String, at: Option<(&str, &str)>) -> Canary {
        Canary {
            word,
            want: at.map(|(b, rel)| format!("branches/{b}/{rel}")),
            def: false,
            scope: " changed:*",
            at: Instant::now(),
        }
    }

    /// A comment line holding `w`, for a file with this path.
    fn comment(rel: &str, w: &str) -> String {
        if rel.ends_with(".py") {
            format!("# {w}\n")
        } else {
            format!("// {w}\n")
        }
    }

    /// One change to the branch folders: a new branch holding canary copies
    /// of three base files, a canary appended to a branch file, a branch
    /// renamed, or a branch removed.
    fn branch_step(&mut self, root: &Path) -> Result<Vec<Canary>> {
        let mut roll = self.rng.below(100);
        // At the cap, a new branch folder is a removal instead: creates
        // outnumber removals, and without a cap the tree grew by about 2,000
        // files over 3 hours, which looked like the server slowing down and
        // growing (laptop soak, 2026-12-14).
        if roll < 35 && self.dyn_branches.len() >= MAX_DYN_BRANCHES {
            roll = 99;
        }
        let mut out = Vec::new();
        if self.dyn_branches.is_empty() || roll < 35 {
            self.next += 1;
            let b = format!("dyn-{}", self.next);
            let mut files = BTreeMap::new();
            for _ in 0..3 {
                let f = self.files[self.rng.below(self.files.len())].clone();
                let rel = f
                    .strip_prefix(&self.tree)?
                    .to_string_lossy()
                    .replace('\\', "/");
                if files.contains_key(&rel) {
                    continue;
                }
                let w = self.word();
                let mut text = std::fs::read(&f)?;
                if !text.is_empty() && !text.ends_with(b"\n") {
                    text.push(b'\n');
                }
                text.extend_from_slice(Self::comment(&rel, &w).as_bytes());
                let to = root.join(&b).join(&rel);
                std::fs::create_dir_all(to.parent().unwrap())?;
                std::fs::write(&to, text)?;
                out.push(self.branch_canary(w.clone(), Some((&b, &rel))));
                files.insert(rel, vec![w]);
            }
            self.dyn_branches.insert(b, files);
        } else if roll < 60 {
            let names: Vec<String> = self.dyn_branches.keys().cloned().collect();
            let b = names[self.rng.below(names.len())].clone();
            let rels: Vec<String> = self.dyn_branches[&b].keys().cloned().collect();
            if rels.is_empty() {
                return Ok(out);
            }
            let rel = rels[self.rng.below(rels.len())].clone();
            let w = self.word();
            use std::io::Write;
            std::fs::OpenOptions::new()
                .append(true)
                .open(root.join(&b).join(&rel))?
                .write_all(Self::comment(&rel, &w).as_bytes())?;
            out.push(self.branch_canary(w.clone(), Some((&b, &rel))));
            self.dyn_branches
                .get_mut(&b)
                .unwrap()
                .get_mut(&rel)
                .unwrap()
                .push(w);
        } else {
            let names: Vec<String> = self.dyn_branches.keys().cloned().collect();
            let b = names[self.rng.below(names.len())].clone();
            let files = self.dyn_branches.remove(&b).unwrap();
            if roll < 80 {
                self.next += 1;
                let to = format!("dyn-{}", self.next);
                std::fs::rename(root.join(&b), root.join(&to))?;
                for (rel, words) in &files {
                    for w in words {
                        out.push(self.branch_canary(w.clone(), Some((&to, rel))));
                    }
                }
                self.dyn_branches.insert(to, files);
            } else {
                std::fs::remove_dir_all(root.join(&b))?;
                for words in files.values() {
                    for w in words {
                        out.push(self.branch_canary(w.clone(), None));
                    }
                }
            }
        }
        Ok(out)
    }

    /// One change; the canaries it creates.
    fn step(&mut self) -> Result<Vec<Canary>> {
        if let Some(root) = self.branch_root.clone() {
            if self.rng.below(10) == 0 && !self.files.is_empty() {
                return self.branch_step(&root);
            }
        }
        let roll = self.rng.below(100);
        let mut out = Vec::new();
        if roll < 50 && !self.files.is_empty() {
            let f = self.files[self.rng.below(self.files.len())].clone();
            let w = self.word();
            let comment = if f.extension().is_some_and(|e| e == "py") {
                "#"
            } else {
                "//"
            };
            let text = std::fs::read(&f).unwrap_or_default();
            let lead = if text.is_empty() || text.ends_with(b"\n") {
                ""
            } else {
                "\n"
            };
            let line = format!("{lead}{comment} {w}\n");
            if self.next.is_multiple_of(2) {
                use std::io::Write;
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&f)?
                    .write_all(line.as_bytes())?;
            } else {
                let tmp = self.scratch.join(format!("w{}", self.next));
                let mut whole = text;
                whole.extend_from_slice(line.as_bytes());
                std::fs::write(&tmp, whole)?;
                std::fs::rename(&tmp, &f)?;
            }
            out.push(self.canary(w, Some(&f), false));
        } else if roll < 72 || self.created.is_empty() {
            // Some under `src/` and some under `tests/`: ranking boosts the
            // one and demotes the other, so a new file whose ranking
            // metadata the server never computed shows in the order of a
            // first page (see `compare_ranking`).
            let kind = ["src", "tests", "misc"][(self.next % 3) as usize];
            let dir = self
                .tree
                .join("_soak")
                .join(kind)
                .join(format!("d{}", self.next % 20));
            out.push(self.create_in(&dir)?);
        } else if roll < 84 {
            let i = self.rng.below(self.created.len());
            let (f, w) = self.created.swap_remove(i);
            std::fs::remove_file(&f)?;
            out.push(self.canary(w, None, true));
        } else if roll < 94 {
            let i = self.rng.below(self.created.len());
            let from = self.created[i].0.clone();
            // A fresh number: two renames in a row must not pick the same
            // name, or the second overwrites the first's file.
            self.next += 1;
            let to = from.with_file_name(format!("r{}.rs", self.next));
            std::fs::rename(&from, &to)?;
            self.created[i].0 = to.clone();
            let w = self.created[i].1.clone();
            out.push(self.canary(w, Some(&to), true));
        } else {
            // A whole folder of its own: renamed (its files must move in
            // every answer) or deleted (they must all go).
            let i = self.rng.below(self.created.len());
            let Some(dir) = self.created[i].0.parent().map(Path::to_path_buf) else {
                return Ok(out);
            };
            let rename = roll < 97;
            self.next += 1;
            let to = dir.with_file_name(format!("m{}", self.next));
            if rename {
                std::fs::rename(&dir, &to)?;
            } else {
                std::fs::remove_dir_all(&dir)?;
            }
            let mut kept = Vec::with_capacity(self.created.len());
            for (f, w) in std::mem::take(&mut self.created) {
                if f.parent() != Some(dir.as_path()) {
                    kept.push((f, w));
                } else if rename {
                    let moved = to.join(f.file_name().unwrap_or_default());
                    out.push(self.canary(w.clone(), Some(&moved), true));
                    kept.push((moved, w));
                } else {
                    out.push(self.canary(w, None, true));
                }
            }
            self.created = kept;
        }
        Ok(out)
    }
}

/// When the watcher last changed the index (`/api/status`), to tell
/// whether the index changed during a page walk.
///
/// `/api/status` leaves `index` out when the watcher holds the write lock
/// at that moment (it never waits for the lock), so a missing value says
/// nothing: ask again. Two missing readings once compared equal and made a
/// walk the index had changed under count as a failure (nightly scoreboard
/// of 2026-12-13, run 49058265501, second attempt).
fn index_updated_at(http: &reqwest::blocking::Client, base: &str) -> Option<u64> {
    for _ in 0..200 {
        let at = http
            .get(format!("{base}/api/status"))
            .send()
            .and_then(|r| r.json::<Value>())
            .ok()
            .and_then(|v| v["index"]["updated_at_ms"].as_u64());
        if at.is_some() {
            return at;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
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

/// The lines one REST search page lists (file-name matches left out), and
/// whether the server says more exist.
fn rest_hits(
    http: &reqwest::blocking::Client,
    base: &str,
    q: &str,
    mode: &str,
    max: usize,
) -> Result<(BTreeSet<Hit>, bool)> {
    let v: Value = http
        .get(format!("{base}/api/search"))
        .query(&search_params(q, mode, max, 0))
        .send()?
        .error_for_status()?
        .json()?;
    let hits = v["results"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|r| {
                    (
                        r["file_path"].as_str().unwrap_or_default().to_string(),
                        r["line_number"].as_u64().unwrap_or(0) as usize,
                    )
                })
                .filter(|h| h.1 > 0)
                .collect()
        })
        .unwrap_or_default();
    Ok((hits, v["has_more"].as_bool().unwrap_or(false)))
}

/// The lines one MCP `search_code` call lists, read back from its text
/// (`path:line:column: text`), and whether it says more exist.
fn mcp_hits(
    http: &reqwest::blocking::Client,
    base: &str,
    q: &str,
    mode: &str,
    limit: usize,
) -> Result<(BTreeSet<Hit>, bool)> {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": "search_code",
                                 "arguments": {"query": q, "mode": mode, "limit": limit}}});
    let v: Value = http
        .post(format!("{base}/mcp"))
        .json(&body)
        .send()?
        .error_for_status()?
        .json()?;
    if v.get("error").is_some() || v["result"]["isError"].as_bool() == Some(true) {
        bail!(
            "search_code {q:?}: {}",
            v.to_string().chars().take(200).collect::<String>()
        );
    }
    let text = v["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    let mut hits = BTreeSet::new();
    for line in text.lines() {
        let mut parts = line.splitn(4, ':');
        let (Some(path), Some(n), Some(col), Some(rest)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if let (Ok(n), Ok(_)) = (n.parse::<usize>(), col.parse::<usize>()) {
            if n > 0 && rest.starts_with(' ') {
                hits.insert((path.to_string(), n));
            }
        }
    }
    Ok((hits, text.contains("more exist")))
}

/// Whether every API agrees on a canary: REST text search finds the word
/// in exactly the file it should be in (or nowhere), and for a function
/// name REST and MCP symbol search say the same.
fn canary_agreed(
    http: &reqwest::blocking::Client,
    base: &str,
    word: &str,
    want: &Option<String>,
    def: bool,
    scope: &str,
) -> bool {
    let want: BTreeSet<&str> = want.iter().map(String::as_str).collect();
    let paths =
        |hits: &BTreeSet<Hit>| -> BTreeSet<String> { hits.iter().map(|h| h.0.clone()).collect() };
    let same = |r: Result<(BTreeSet<Hit>, bool)>| {
        r.is_ok_and(|(h, _)| {
            paths(&h)
                .iter()
                .map(String::as_str)
                .eq(want.iter().copied())
        })
    };
    same(rest_hits(http, base, &format!("{word}{scope}"), "text", 10))
        && (!def
            || (same(rest_hits(http, base, word, "symbols", 10))
                && same(mcp_hits(http, base, word, "symbols", 10))))
}

/// What each API a canary is checked with lists for its word, for the
/// report of a late canary.
fn canary_answers(
    http: &reqwest::blocking::Client,
    base: &str,
    word: &str,
    def: bool,
    scope: &str,
) -> String {
    let show = |r: Result<(BTreeSet<Hit>, bool)>| match r {
        Ok((h, _)) => format!("{:?}", h.iter().map(|h| &h.0).collect::<BTreeSet<_>>()),
        Err(e) => format!("error {e}"),
    };
    let mut s = format!(
        "REST text {}",
        show(rest_hits(http, base, &format!("{word}{scope}"), "text", 10))
    );
    if def {
        s.push_str(&format!(
            ", REST symbols {}, MCP symbols {}",
            show(rest_hits(http, base, word, "symbols", 10)),
            show(mcp_hits(http, base, word, "symbols", 10))
        ));
    }
    s
}

/// Checks the oldest pending canaries until every API agrees on each.
fn canary_loop(run: Arc<Run>, canaries: Arc<Mutex<Canaries>>, max: Duration) {
    let http = client(Duration::from_secs(60));
    while !run.stop.load(Ordering::Relaxed) {
        type Pending = (String, Option<String>, bool, &'static str, Instant);
        let batch: Vec<Pending> = {
            let c = canaries.lock().unwrap();
            c.pending
                .iter()
                .take(16)
                .map(|c| (c.word.clone(), c.want.clone(), c.def, c.scope, c.at))
                .collect()
        };
        let mut done = Vec::new();
        for (word, want, def, scope, at) in batch {
            if canary_agreed(&http, &run.base, &word, &want, def, scope) {
                done.push((word, at, Ok(at.elapsed())));
            } else if at.elapsed() > max {
                let answers = canary_answers(&http, &run.base, &word, def, scope);
                done.push((word, at, Err(answers)));
            }
        }
        // Late canaries stay watched, to tell a slow answer from one that
        // never comes (a change the index missed).
        let watched: Vec<Pending> = {
            let c = canaries.lock().unwrap();
            c.late
                .iter()
                .filter(|l| l.agreed_after.is_none() && l.replaced_after.is_none())
                .map(|l| {
                    let c = &l.canary;
                    (c.word.clone(), c.want.clone(), c.def, c.scope, c.at)
                })
                .collect()
        };
        let mut agreed_late = Vec::new();
        for (word, want, def, scope, at) in watched {
            if canary_agreed(&http, &run.base, &word, &want, def, scope) {
                agreed_late.push((word, at, at.elapsed()));
            }
        }
        {
            let mut c = canaries.lock().unwrap();
            for (word, at, took) in done {
                // A later change to the same word (a rename) replaced this
                // canary while it was checked: that one is still pending.
                let Some(i) = c.pending.iter().position(|p| p.word == word && p.at == at) else {
                    continue;
                };
                let canary = c.pending.remove(i).unwrap();
                match took {
                    Ok(d) => c.seen.push(d),
                    Err(at_deadline) => c.late.push(Late {
                        canary,
                        at_deadline,
                        agreed_after: None,
                        replaced_after: None,
                    }),
                }
            }
            for (word, at, d) in agreed_late {
                if let Some(l) = c
                    .late
                    .iter_mut()
                    .find(|l| l.canary.word == word && l.canary.at == at)
                {
                    l.agreed_after = Some(d);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Queues new canaries; one for a word already pending (a file renamed
/// again before the first rename showed) replaces the older one.
fn queue(canaries: &Mutex<Canaries>, new: Vec<Canary>) {
    let mut c = canaries.lock().unwrap();
    for n in new {
        for l in c.late.iter_mut().filter(|l| l.canary.word == n.word) {
            if l.agreed_after.is_none() && l.replaced_after.is_none() {
                l.replaced_after = Some(l.canary.at.elapsed());
            }
        }
        if let Some(i) = c.pending.iter().position(|p| p.word == n.word) {
            c.pending.remove(i);
            c.superseded += 1;
        }
        c.pending.push_back(n);
    }
}

/// A search whose answer cannot change during the run: the editor never
/// touches a line that was there at the start, and the queries match
/// nothing it writes. Text and regex answers come from `rg` over the tree
/// before the first change; symbol and reference answers from the server
/// itself at that moment (no outside oracle), so for those the check is
/// that they do not change.
struct Steady {
    q: String,
    /// A search mode, or `dependencies` / `dependents` (REST only, `q` is
    /// a file; the hits are files, with line 0).
    mode: &'static str,
    want: BTreeSet<Hit>,
}

#[derive(Default)]
struct SteadyStats {
    /// Answers compared, by API.
    rest: u64,
    mcp: u64,
    grpc: u64,
    differences: u64,
    samples: Vec<String>,
}

/// Which API asks a steady search.
#[derive(Clone, Copy, PartialEq)]
enum Via {
    Rest,
    Mcp,
    Grpc,
}

/// A file's dependencies or dependents through REST, as hits on line 0.
fn graph_answer(
    http: &reqwest::blocking::Client,
    base: &str,
    file: &str,
    side: &str,
) -> Result<BTreeSet<Hit>> {
    let v: Value = http
        .get(format!("{base}/api/{side}"))
        .query(&[("file", file)])
        .send()?
        .error_for_status()?
        .json()?;
    Ok(v["files"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|f| (f.to_string(), 0))
                .collect()
        })
        .unwrap_or_default())
}

/// One answer of a steady search, through REST or MCP, as a single page
/// (the soak's server allows pages big enough for every one), with the
/// editor's own files left out.
fn steady_answer(
    http: &reqwest::blocking::Client,
    grpc: &mut Grpc,
    base: &str,
    s: &Steady,
    via: Via,
) -> Result<BTreeSet<Hit>> {
    let page = s.want.len() + 1000;
    let (hits, more) = match (s.mode, via) {
        ("dependencies" | "dependents", _) => (graph_answer(http, base, &s.q, s.mode)?, false),
        (_, Via::Mcp) => mcp_hits(http, base, &s.q, s.mode, page)?,
        (_, Via::Rest) => rest_hits(http, base, &s.q, s.mode, page)?,
        (_, Via::Grpc) => {
            let (hits, n) = grpc.search(&s.q, s.mode, page).map_err(|e| {
                grpc.client = None;
                anyhow::anyhow!("gRPC: {e:?}")
            })?;
            (hits, n >= page)
        }
    };
    if more {
        bail!("{:?} ({}): more than one page", s.q, s.mode);
    }
    Ok(hits
        .into_iter()
        .filter(|h| !h.0.contains("/_soak/"))
        .collect())
}

/// Asks the steady searches in turn, through REST and MCP alternately,
/// the whole time files change (and while the editor is paused). Any
/// answer other than the one from the start is a difference.
fn steady_loop(run: Arc<Run>, steady: Arc<Vec<Steady>>, stats: Arc<Mutex<SteadyStats>>) {
    let http = client(Duration::from_secs(120));
    let mut grpc = Grpc::new(&run.base);
    let mut i = 0usize;
    while !run.stop.load(Ordering::Relaxed) && !steady.is_empty() {
        let s = &steady[i % steady.len()];
        let via = match (i / steady.len()) % 3 {
            _ if matches!(s.mode, "dependencies" | "dependents") => Via::Rest,
            0 => Via::Rest,
            1 => Via::Mcp,
            _ => Via::Grpc,
        };
        i += 1;
        let got = steady_answer(&http, &mut grpc, &run.base, s, via);
        let mut st = stats.lock().unwrap();
        match via {
            Via::Rest => st.rest += 1,
            Via::Mcp => st.mcp += 1,
            Via::Grpc => st.grpc += 1,
        }
        let problem = match got {
            Ok(h) if h == s.want => None,
            Ok(h) => {
                let missing: Vec<_> = s.want.difference(&h).take(3).collect();
                let extra: Vec<_> = h.difference(&s.want).take(3).collect();
                Some(format!(
                    "{:?} ({}, {}): want {} lines, got {}; missing {missing:?} extra {extra:?}",
                    s.q,
                    s.mode,
                    match via {
                        Via::Rest => "REST",
                        Via::Mcp => "MCP",
                        Via::Grpc => "gRPC",
                    },
                    s.want.len(),
                    h.len()
                ))
            }
            Err(e) => Some(format!("{:?} ({}): {e}", s.q, s.mode)),
        };
        if let Some(p) = problem {
            st.differences += 1;
            if st.samples.len() < 10 {
                st.samples.push(p);
            }
        }
        drop(st);
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// `/api/check?all=true` while files change and the clients search, with
/// the latency of REST text searches in the check and in as long a
/// time just before it.
#[derive(Serialize)]
struct CheckUnderChange {
    at_secs: f64,
    check_secs: f64,
    problems: Vec<String>,
    searches_before: usize,
    p95_before_ms: f64,
    searches_during: usize,
    p95_during_ms: f64,
}

fn check_problems(
    report: Result<fast_code_search::search::integrity::IntegrityReport>,
) -> Vec<String> {
    match report {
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
    }
}

/// REST text search latency while a check ran (`c0..c1`) and in as long a
/// time (at least 30 s) just before it: (searches, p95 ms) for each.
fn around_check(run: &Run, c0: Instant, c1: Instant) -> ((usize, f64), (usize, f64)) {
    let window = (c1 - c0).max(Duration::from_secs(30));
    let s = run.shared.lock().unwrap();
    let before: Vec<Duration> = s
        .text
        .iter()
        .filter(|(at, _)| *at + window >= c0 && *at < c0)
        .map(|r| r.1)
        .collect();
    let during: Vec<Duration> = s
        .text
        .iter()
        .filter(|(at, _)| *at >= c0 && *at <= c1)
        .map(|r| r.1)
        .collect();
    (
        (before.len(), pct(&before, 95.0)),
        (during.len(), pct(&during, 95.0)),
    )
}

/// Whether searches slowed during a check: text p95 during it more than
/// 3x the p95 just before it, plus 25 ms (with at least 20 searches in
/// it). Measured 2026-12-12, 4 cores, tokio + Django: 28-31 ms before and
/// during; with the check back on the search threads (as in 0.25.0) the
/// settle checks made client p99 go from about 52 ms to 650 ms.
fn slowed(before_p95: f64, during: (usize, f64)) -> bool {
    during.0 >= 20 && during.1 > 3.0 * before_p95 + 25.0
}

fn check_under_change(run: &Run, server: &Server, t0: Instant) -> CheckUnderChange {
    let c0 = Instant::now();
    let problems = check_problems(server.check());
    let c1 = Instant::now();
    let (before, during) = around_check(run, c0, c1);
    CheckUnderChange {
        at_secs: (c0 - t0).as_secs_f64(),
        check_secs: (c1 - c0).as_secs_f64(),
        problems,
        searches_before: before.0,
        p95_before_ms: before.1,
        searches_during: during.0,
        p95_during_ms: during.1,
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

/// Hits on a ranked first page.
const RANK_PAGE: usize = 20;

/// The first page of a REST search, in order.
fn first_page(
    http: &reqwest::blocking::Client,
    base: &str,
    q: &str,
    mode: &str,
) -> Result<Vec<Hit>> {
    let v: Value = http
        .get(format!("{base}/api/search"))
        .query(&search_params(q, mode, RANK_PAGE, 0))
        .send()?
        .error_for_status()?
        .json()?;
    Ok(v["results"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            (
                r["file_path"].as_str().unwrap_or_default().to_string(),
                r["line_number"].as_u64().unwrap_or(0) as usize,
            )
        })
        .collect())
}

/// Ranking under change: the live server's first page of every search in
/// the mix (text, common words, regex, symbols, references), in order,
/// against a fresh in-process build of the same disk. The server's index
/// got where it is through hours of watcher changes; the order must be the
/// one a restart would give. The editor is paused; a first page that moves
/// while the fresh index is built is asked again, not judged.
fn compare_ranking(run: &Run, http: &reqwest::blocking::Client) -> Result<(usize, Vec<String>)> {
    use fast_code_search::check::Corpus;
    use fast_code_search::config::IndexerConfig;
    use fast_code_search::search::{SearchMode, SearchRequest, SearchSettings};
    let queries: Vec<(&str, &str, SearchMode)> = TEXT
        .iter()
        .chain(COMMON)
        .map(|q| (*q, "text", SearchMode::Text))
        .chain(REGEX.iter().map(|q| (*q, "regex", SearchMode::Regex)))
        .chain(SYMBOLS.iter().map(|q| (*q, "symbols", SearchMode::Symbols)))
        .chain(
            REFS.iter()
                .map(|q| (*q, "references", SearchMode::References)),
        )
        // The editor's own files: new, renamed and moved files, and lines
        // appended to old ones, all hold canaries; the canary definitions
        // in `_soak/src/` rank above those in `_soak/tests/`. References
        // rank by the file's precomputed score, so `soak_shared` (which
        // every new file calls) shows a new file the server gave no score.
        .chain([
            ("soakcanary", "text", SearchMode::Text),
            ("u32", "text", SearchMode::Text),
            ("soakcanary", "symbols", SearchMode::Symbols),
            ("soak_shared", "references", SearchMode::References),
        ])
        .collect();
    let live: Vec<Vec<Hit>> = queries
        .iter()
        .map(|(q, mode, _)| first_page(http, &run.base, q, mode))
        .collect::<Result<_>>()?;
    let tree = run.tree.canonicalize()?;
    let fresh = Corpus::build(&IndexerConfig {
        paths: vec![tree.to_string_lossy().into_owned()],
        ..Default::default()
    })?;
    let settings = SearchSettings::default();
    let mut differences = Vec::new();
    for ((q, mode, m), live) in queries.iter().zip(live) {
        let req = SearchRequest {
            query: q.to_string(),
            mode: *m,
            max_results: RANK_PAGE,
            ..Default::default()
        };
        let limits = req.limits(&settings, None).map_err(anyhow::Error::msg)?;
        let want: Vec<Hit> = fresh
            .engine
            .run(&req, limits)
            .map_err(anyhow::Error::msg)?
            .matches
            .iter()
            .map(|h| (h.file_path.replace('\\', "/"), h.line_number))
            .collect();
        if live == want {
            continue;
        }
        // Moved since it was asked? Ask once more before judging.
        let again = first_page(http, &run.base, q, mode)?;
        if again == want {
            continue;
        }
        let at = again
            .iter()
            .zip(&want)
            .position(|(a, b)| a != b)
            .unwrap_or(again.len().min(want.len()));
        differences.push(format!(
            "{mode} {q:?}: first page differs from a fresh build at hit {}: live {:?}, fresh {:?}",
            at + 1,
            again.get(at),
            want.get(at)
        ));
    }
    Ok((queries.len(), differences))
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
    let (ranked, rank_differences) = compare_ranking(run, &http)?;
    // The check, while the clients keep searching.
    let before = run.shared.lock().unwrap().minute.len();
    let c0 = Instant::now();
    let report = server.check();
    let check_secs = c0.elapsed().as_secs_f64();
    let (text_before, text_during) = around_check(run, c0, Instant::now());
    let during: Vec<Duration> = run
        .shared
        .lock()
        .unwrap()
        .minute
        .get(before..)
        .map(<[Duration]>::to_vec)
        .unwrap_or_default();
    let check_problems = check_problems(report);
    paused.store(false, Ordering::Relaxed);
    Ok(Settle {
        at_secs: t0.elapsed().as_secs_f64(),
        settle_secs,
        queries,
        rg_differences: differences,
        ranked,
        rank_differences,
        check_secs,
        check_problems,
        p99_during_check_ms: pct(&during, 99.0),
        text_p95_before_check_ms: text_before.1,
        text_searches_during_check: text_during.0,
        text_p95_during_check_ms: text_during.1,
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

    // The `.rs` and `.py` files, in a fixed order (the editor's and the
    // fixed branches' choices depend on it).
    let mut code_files: Vec<PathBuf> = walkdir::WalkDir::new(&tree)
        .into_iter()
        .flatten()
        .filter(|e| {
            e.file_type().is_file()
                && matches!(
                    e.path().extension().and_then(|x| x.to_str()),
                    Some("rs" | "py")
                )
        })
        .map(|e| e.path().to_path_buf())
        .collect();
    code_files.sort();

    // The fixed branches: each a copy of a few base files with a new first
    // line, so every line after it moves down one.
    let branch_root = args.dir.join("branches");
    let mut static_branches: Vec<(String, Vec<String>)> = Vec::new();
    if args.branches > 0 {
        std::fs::create_dir_all(&branch_root)?;
        let mut rng = Rng(args.seed ^ 0xb7a4c);
        for k in 1..=args.branches {
            let name = format!("static-{k}");
            let mut rels = BTreeSet::new();
            for _ in 0..12 {
                if code_files.is_empty() {
                    break;
                }
                let f = &code_files[rng.below(code_files.len())];
                let rel = f.strip_prefix(&tree)?.to_string_lossy().replace('\\', "/");
                if !rels.insert(rel.clone()) {
                    continue;
                }
                let mut text =
                    Editor::comment(&rel, &format!("{name} JoinHandle Semaphore import"))
                        .into_bytes();
                text.extend(std::fs::read(f)?);
                let to = branch_root.join(&name).join(&rel);
                std::fs::create_dir_all(to.parent().unwrap())?;
                std::fs::write(to, text)?;
            }
            static_branches.push((name, rels.into_iter().collect()));
        }
    }
    let branch_root = (args.branches > 0)
        .then(|| branch_root.canonicalize())
        .transpose()?;

    let port = free_port()?;
    let index = args.dir.join("index.bin");
    let branches_config = match &branch_root {
        Some(root) => format!(
            "\n[indexer.branches]\nroot = {root:?}\nbase = {tree:?}\nrescan_secs = {secs}\n",
            root = root.to_string_lossy(),
            tree = tree.to_string_lossy(),
            secs = args.branch_rescan_secs,
        ),
        None => String::new(),
    };
    let config = format!(
        "[server]\nenable_grpc = true\nsingle_port = true\nweb_address = \"127.0.0.1:{port}\"\n\n\
         [indexer]\npaths = [{tree:?}]\nindex_path = {index:?}\nwatch = true\n\
         save_after_updates = {save}\n{branches_config}\n\
         [search]\nmax_page_size = 50000\n\n[mcp]\nmax_limit = 50000\n",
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
    let mut readable = Vec::new();
    for (i, f) in code_files.iter().enumerate() {
        if readable.len() < 50 && i % 97 == 0 {
            let rel = f.strip_prefix(&tree)?.to_string_lossy().replace('\\', "/");
            readable.push(format!("{root_name}/{rel}"));
        }
    }
    let editable = code_files;

    // The steady searches' answers, before the first change.
    let http = client(Duration::from_secs(600));
    let cwd = tree.parent().context("tree parent")?;
    let mut steady = Vec::new();
    for (q, mode) in TEXT
        .iter()
        .map(|q| (*q, "text"))
        .chain(REGEX.iter().map(|q| (*q, "regex")))
    {
        let want = rg_lines(&args.rg, cwd, &root_name, q, mode == "regex")?;
        steady.push(Steady {
            q: q.to_string(),
            mode,
            want,
        });
    }
    // `branch:static-N`: the branch's own files, and the base's at every
    // path it does not hold (the branches guide), both from rg.
    if let Some(root) = &branch_root {
        let cwd = root.parent().context("branch root parent")?;
        let base_hits: BTreeMap<&str, BTreeSet<Hit>> = TEXT[..5]
            .iter()
            .map(|q| {
                Ok((
                    *q,
                    rg_lines(&args.rg, tree.parent().unwrap(), &root_name, q, false)?,
                ))
            })
            .collect::<Result<_>>()?;
        for (name, rels) in &static_branches {
            let held: BTreeSet<String> = rels.iter().map(|r| format!("{root_name}/{r}")).collect();
            for q in &TEXT[..5] {
                let mut want: BTreeSet<Hit> = base_hits[q]
                    .iter()
                    .filter(|h| !held.contains(&h.0))
                    .cloned()
                    .collect();
                want.extend(rg_lines(
                    &args.rg,
                    cwd,
                    &format!("branches/{name}"),
                    q,
                    false,
                )?);
                steady.push(Steady {
                    q: format!("{q} branch:{name}"),
                    mode: "text",
                    want,
                });
            }
        }
    }
    for (q, mode) in SYMBOLS
        .iter()
        .map(|q| (*q, "symbols"))
        .chain(REFS.iter().map(|q| (*q, "references")))
    {
        let (want, more) = rest_hits(&http, &server.base, q, mode, 50_000)?;
        if more || want.is_empty() {
            bail!(
                "{q:?} ({mode}): {} hits at the start, more: {more}",
                want.len()
            );
        }
        steady.push(Steady {
            q: q.to_string(),
            mode,
            want,
        });
    }
    // Files with imports or importers: graph calls, and their answers as
    // steady searches (the editor never changes an import).
    let mut graph_files = Vec::new();
    for f in &readable {
        for side in ["dependencies", "dependents"] {
            let want = graph_answer(&http, &server.base, f, side)?;
            if !want.is_empty() && graph_files.len() < 12 {
                if !graph_files.contains(f) {
                    graph_files.push(f.clone());
                }
                steady.push(Steady {
                    q: f.clone(),
                    mode: side,
                    want,
                });
            }
        }
    }
    if graph_files.is_empty() {
        bail!("no file among {} has imports or importers", readable.len());
    }
    let steady = Arc::new(steady);
    let steady_stats = Arc::new(Mutex::new(SteadyStats::default()));
    let scratch = args.dir.join("scratch");
    std::fs::create_dir_all(&scratch)?;

    let run = Arc::new(Run {
        base: server.base.clone(),
        tree: tree.clone(),
        readable,
        graph_files,
        static_branches: static_branches.iter().map(|b| b.0.clone()).collect(),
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
        let (run, steady, stats) = (run.clone(), steady.clone(), steady_stats.clone());
        threads.push(std::thread::spawn(move || steady_loop(run, steady, stats)));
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
            scratch,
            files: editable,
            created: Vec::new(),
            branch_root: branch_root.clone(),
            dyn_branches: BTreeMap::new(),
            rng: Rng(args.seed ^ 0x5eed),
            next: 0,
        };
        let gap = Duration::from_secs_f64(1.0 / args.edits_per_sec.max(0.01));
        let (burst_every, burst_files) = (args.burst_every, args.burst_files);
        threads.push(std::thread::spawn(move || {
            let mut last_burst = Instant::now();
            while !run.stop.load(Ordering::Relaxed) {
                if !paused.load(Ordering::Relaxed)
                    && burst_every > 0.0
                    && last_burst.elapsed().as_secs_f64() >= burst_every
                {
                    last_burst = Instant::now();
                    match editor.burst(burst_files) {
                        Ok(new) => {
                            edits.fetch_add(new.len() as u64, Ordering::Relaxed);
                            queue(&c, new);
                        }
                        Err(e) => eprintln!("editor: {e}"),
                    }
                }
                if !paused.load(Ordering::Relaxed) {
                    match editor.step() {
                        Ok(new) => {
                            edits.fetch_add(1, Ordering::Relaxed);
                            queue(&c, new);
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
                let status = http
                    .get(format!("{}/api/status", run.base))
                    .send()
                    .and_then(|r| r.json::<Value>())
                    .ok();
                let pending = status.as_ref().and_then(pending_changes);
                let files = status
                    .as_ref()
                    .and_then(|v| v.get("num_files"))
                    .and_then(Value::as_u64);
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
                    files,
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
    // Halfway between settles, a check while files change.
    let mut next_check = t0 + every / 2;
    let mut checks = Vec::new();
    let mut settles = Vec::new();
    let mut crashed = false;
    while Instant::now() < end {
        std::thread::sleep(Duration::from_secs(1));
        if server.crashed() {
            crashed = true;
            break;
        }
        if Instant::now() >= next_check && next_check + every / 4 < end {
            let c = check_under_change(&run, &server, t0);
            eprintln!(
                "check under change at {:.0} s: {:.1} s, {} problems, text p95 {:.0} ms before, {:.0} ms during",
                c.at_secs,
                c.check_secs,
                c.problems.len(),
                c.p95_before_ms,
                c.p95_during_ms
            );
            checks.push(c);
            next_check = next_settle + every / 2;
        }
        if Instant::now() >= next_settle && next_settle + every / 2 < end {
            let s = settle(&run, &server, &args, &paused, t0)?;
            eprintln!(
                "settle at {:.0} s: {} rg differences, {} first pages ranked differently, {} check problems",
                s.at_secs,
                s.rg_differences.len(),
                s.rank_differences.len(),
                s.check_problems.len()
            );
            settles.push(s);
            next_settle = Instant::now() + every;
            next_check = Instant::now() + every / 2;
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
    let mut late: Vec<String> = c.late.iter().map(Late::describe).collect();
    late.extend(
        c.pending
            .iter()
            .map(|p| format!("{} (want {:?}): still pending at the end", p.word, p.want)),
    );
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
    let st = std::mem::take(&mut *steady_stats.lock().unwrap());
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
        canaries_superseded: c.superseded,
        steady_searches: steady.len(),
        steady_rest: st.rest,
        steady_mcp: st.mcp,
        steady_grpc: st.grpc,
        steady_differences: st.differences,
        steady_samples: st.samples.clone(),
        checks_under_change: checks,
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
    let rank_diffs: usize = report
        .settles
        .iter()
        .map(|s| s.rank_differences.len())
        .sum();
    if rank_diffs > 0 {
        failures.push(format!(
            "{rank_diffs} first pages ranked differently from a fresh build"
        ));
    }
    if report.steady_differences > 0 {
        failures.push(format!(
            "{} steady searches answered differently while files changed",
            report.steady_differences
        ));
    }
    let problems: usize = report
        .settles
        .iter()
        .map(|s| s.check_problems.len())
        .sum::<usize>()
        + report
            .checks_under_change
            .iter()
            .map(|c| c.problems.len())
            .sum::<usize>();
    if problems > 0 {
        failures.push(format!("{problems} check problems"));
    }
    // A check must not slow searches: it reads files on threads of its own.
    for (at, before, during) in report
        .checks_under_change
        .iter()
        .map(|c| {
            (
                c.at_secs,
                c.p95_before_ms,
                (c.searches_during, c.p95_during_ms),
            )
        })
        .chain(report.settles.iter().map(|s| {
            (
                s.at_secs,
                s.text_p95_before_check_ms,
                (s.text_searches_during_check, s.text_p95_during_check_ms),
            )
        }))
    {
        if slowed(before, during) {
            failures.push(format!(
                "searches slowed during the check at {at:.0} s: text p95 {before:.0} ms before, {:.0} ms during",
                during.1
            ));
        }
    }
    if report.crashed {
        failures.push("the server crashed".into());
    }
    // The verdict goes in the report too: CI shows the report's lines as
    // an annotation, which is readable where the job log is not.
    let mut md = markdown(&report);
    let checks: Vec<String> = report
        .checks_under_change
        .iter()
        .map(|c| (c.at_secs, c.p95_before_ms, c.p95_during_ms))
        .chain(report.settles.iter().map(|s| {
            (
                s.at_secs,
                s.text_p95_before_check_ms,
                s.text_p95_during_check_ms,
            )
        }))
        .map(|(at, b, d)| format!("{at:.0} s {b:.0}/{d:.0} ms"))
        .collect();
    md.push_str(&format!(
        "\nChecks (text p95 before/during): {}.\nResult: {}.\n",
        checks.join(", "),
        if failures.is_empty() {
            "passed".to_string()
        } else {
            format!("FAILED: {}", failures.join(", "))
        }
    ));
    eprintln!("{md}");
    if let Some(p) = &args.markdown {
        std::fs::write(p, &md)?;
    }
    if let Some(p) = &args.json {
        std::fs::write(p, serde_json::to_vec_pretty(&report)?)?;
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
    s.push_str(&format!(
        "Canaries replaced by a later change to the same file before they showed: {}.\n",
        r.canaries_superseded
    ));
    s.push_str(&format!(
        "Steady searches while files changed ({} searches whose answer cannot change, compared with the answer at the start; text, regex and branch views from `rg`): {} through REST, {} through MCP, {} through gRPC, {} differences.\n",
        r.steady_searches, r.steady_rest, r.steady_mcp, r.steady_grpc, r.steady_differences
    ));
    for d in &r.steady_samples {
        s.push_str(&format!("  - {d}\n"));
    }
    if !r.checks_under_change.is_empty() {
        s.push_str("\n| Check while files change, at | Took | Problems | Text searches before | p95 before | During | p95 during |\n|---|---|---|---|---|---|---|\n");
        for c in &r.checks_under_change {
            s.push_str(&format!(
                "| {:.0} s | {:.1} s | {} | {} | {:.1} ms | {} | {:.1} ms |\n",
                c.at_secs,
                c.check_secs,
                c.problems.len(),
                c.searches_before,
                c.p95_before_ms,
                c.searches_during,
                c.p95_during_ms
            ));
        }
        for c in &r.checks_under_change {
            for p in c.problems.iter().take(10) {
                s.push_str(&format!("\n- check while files change: {p}"));
            }
        }
        s.push('\n');
    }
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
    let indexed: Vec<u64> = r.samples.iter().filter_map(|x| x.files).collect();
    if let (Some(first), Some(last)) = (indexed.first(), indexed.last()) {
        s.push_str(&format!(
            "Files in the index: start {first}, end {last} (memory and latency trends move with this).\n"
        ));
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
    s.push_str("| Settle at | Settled in | Searches vs rg | Differences | First pages vs fresh build | Check | Problems | p99 during check | Text p95 before / during check |\n|---|---|---|---|---|---|---|---|---|\n");
    for st in &r.settles {
        s.push_str(&format!(
            "| {:.0} s | {:.1} s | {} | {} | {} ({} differ) | {:.1} s | {} | {:.0} ms | {:.0} / {:.0} ms |\n",
            st.at_secs,
            st.settle_secs,
            st.queries,
            st.rg_differences.len(),
            st.ranked,
            st.rank_differences.len(),
            st.check_secs,
            st.check_problems.len(),
            st.p99_during_check_ms,
            st.text_p95_before_check_ms,
            st.text_p95_during_check_ms
        ));
    }
    for st in &r.settles {
        for d in st
            .rg_differences
            .iter()
            .chain(&st.rank_differences)
            .chain(&st.check_problems)
            .take(10)
        {
            s.push_str(&format!("\n- {d}"));
        }
    }
    for a in &r.apis {
        for e in &a.error_samples {
            s.push_str(&format!("\n- {}: {e}", a.api));
        }
    }
    for l in r.canaries_late.iter().take(10) {
        s.push_str(&format!("\n- late canary: {l}"));
    }
    s.push('\n');
    s
}
